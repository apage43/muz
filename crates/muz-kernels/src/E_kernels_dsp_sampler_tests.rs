//! Synthetic sampler tests: transposition aliasing, expression lanes, keyswitches, legato joins.
use super::E_kernels_dsp_tests::{RATE, device, render, sine, tone_level};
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

fn parse_error(err: std::io::Error) -> SfzParseError {
    err.get_ref()
        .and_then(|e| e.downcast_ref::<SfzParseError>())
        .cloned()
        .unwrap_or_else(|| panic!("untyped error: {err}"))
}

#[test]
fn E_kernels_dsp_sfz_region_value_errors_name_file_line_and_opcode() {
    use SfzParseErrorKind::*;
    let dir = tempfile::tempdir().unwrap();
    write_sine(dir.path(), "a.wav", 440., 0.1);
    let load = |articulation: &str| {
        std::fs::write(dir.path().join("art.sfz"), articulation).unwrap();
        std::fs::write(
            dir.path().join("master.sfz"),
            "<global> sw_last=c2\n#include \"art.sfz\"\n\n<global> sw_last=d2\n<region> sample=a.wav\n",
        )
        .unwrap();
        let err = SfzKernel::from_path(NodeId(1), RATE, &dir.path().join("master.sfz"))
            .err()
            .expect("load must fail");
        parse_error(err)
    };
    let in_articulation = |e: &SfzParseError| e.path.as_ref().unwrap().ends_with("art.sfz");
    // A region opcode value the sampler cannot play, in an included file.
    let e = load("<group>\nampeg_release=0.1\n<region>\nsample=a.wav loop_mode=forever\n");
    assert_eq!(
        (e.kind, e.line, e.text.as_str()),
        (BadValue, 3, "loop_mode=forever")
    );
    assert!(in_articulation(&e), "{e}");
    // Inherited from the group header: the region that uses it is named.
    let e = load("<group> trigger=bogus\n\n<region> sample=a.wav\n");
    assert_eq!(
        (e.kind, e.line, e.text.as_str()),
        (BadValue, 3, "trigger=bogus")
    );
    assert!(in_articulation(&e), "{e}");
    for (opcode, text) in [
        ("lokey=x9", "lokey=x9"),
        ("seq_length=0", "seq_length=0"),
        ("locc1=loud", "locc1=loud"),
        ("lokey=70 hikey=60", "lokey=70 hikey=60"),
    ] {
        let e = load(&format!("<region> sample=a.wav {opcode}\n"));
        assert_eq!((e.kind, e.line, e.text.as_str()), (BadValue, 1, text));
        assert!(in_articulation(&e), "{e}");
    }
    // A missing sample opcode in the included file's last region is reported in that file even
    // though the master's next header is what closes the region.
    let e = load("<group>\n\n<region> lokey=60\n");
    assert_eq!((e.kind, e.line), (MissingSample, 3));
    assert!(in_articulation(&e), "{e}");
    // Curve errors name the curve header.
    let e = load("<curve>\ncurve_index=7\nv064=loud\n<region> sample=a.wav\n");
    assert_eq!(
        (e.kind, e.line, e.text.as_str()),
        (BadValue, 1, "v064=loud")
    );
    assert!(in_articulation(&e), "{e}");

    // A program without regions, and a directory without root-named samples, are typed.
    let err = SfzKernel::from_text(NodeId(1), RATE, "<control> set_cc1=10", dir.path())
        .err()
        .unwrap();
    assert_eq!(parse_error(err).kind, NoRegions);
    let empty = tempfile::tempdir().unwrap();
    let err = SfzKernel::from_path(NodeId(1), RATE, empty.path())
        .err()
        .unwrap();
    let e = parse_error(err);
    assert_eq!((e.kind, e.path.as_deref()), (NoRegions, Some(empty.path())));
}

fn lane(offset: u32, slot: u16, lane: u16, value: f32) -> GestureEvent {
    GestureEvent {
        sample_offset: offset,
        kind: GestureKind::VoiceExpression {
            voice_slot: slot,
            param: ParamIdx(lane),
            value,
        },
    }
}

/// A distinctive in-range value for each lane.
const LANE_VALUES: [f32; 8] = [0.3, -0.8, 0.4, 1., 0.3, 0.9, 0.9, 0.9];

/// Renders a held note with and without one lane set at its onset.
fn lane_effect(
    make: &dyn Fn() -> Box<dyn AudioKernel>,
    which: u16,
) -> ([Vec<f32>; 2], [Vec<f32>; 2]) {
    let silent = vec![0.; 4_800];
    let base = [note_on(0, 0, 69.)];
    let with = [
        note_on(0, 0, 69.),
        lane(0, 0, which, LANE_VALUES[which as usize]),
    ];
    let a = render(&mut *make(), &base, &silent, &silent);
    let b = render(&mut *make(), &with, &silent, &silent);
    (a, b)
}

/// `consumed_expression_lanes` must match behaviour: a listed lane changes the output, an
/// unlisted one leaves it bit-identical.
fn assert_lane_data_matches(type_id: &str, make: &dyn Fn() -> Box<dyn AudioKernel>) {
    assert_lanes_match(type_id, consumed_expression_lanes(type_id).unwrap(), make);
}

fn assert_lanes_match(type_id: &str, consumed: &[u16], make: &dyn Fn() -> Box<dyn AudioKernel>) {
    for which in 0..EXPRESSION_LANES.len() as u16 {
        let (a, b) = lane_effect(make, which);
        assert!(a[0].iter().any(|v| v.abs() > 1e-3), "{type_id} is silent");
        let name = EXPRESSION_LANES[which as usize];
        assert_eq!(consumed.contains(&which), a != b, "{type_id} lane {name}");
    }
}

fn lane_program(dir: &Path) -> String {
    write_sine(dir, "tone.wav", 440., 1.);
    // Brightness only acts when the program maps controller 74.
    "<region> sample=tone.wav pitch_keycenter=69 fil_type=lpf_2p cutoff=300 \
     cutoff_cc74=4800"
        .into()
}

#[test]
fn E_kernels_dsp_sampler_volume_level_and_pan_lanes_scale_voices() {
    let dir = tempfile::tempdir().unwrap();
    let text = lane_program(dir.path());
    let zone = SampleZoneSpec {
        path: dir.path().join("tone.wav").to_string_lossy().into_owned(),
        root_midi: 69.,
        ..Default::default()
    };
    type Maker<'a> = Box<dyn Fn() -> Box<dyn AudioKernel> + 'a>;
    let makers: [(&str, Maker); 2] = [
        (
            "sampler.sfz",
            Box::new(|| {
                Box::new(SfzKernel::from_text(NodeId(1), RATE, &text, dir.path()).unwrap())
            }),
        ),
        (
            "sampler.zones",
            Box::new(|| {
                Box::new(SampleZoneKernel::new(NodeId(1), RATE, vec![zone.clone()]).unwrap())
            }),
        ),
    ];
    let ratio = |a: &[f32], b: &[f32]| {
        let energy = |x: &[f32]| x[2_400..].iter().map(|v| v * v).sum::<f32>();
        (energy(b) / energy(a)).sqrt()
    };
    for (type_id, make) in &makers {
        if *type_id == "sampler.sfz" {
            // This program routes controller 74, so brightness counts.
            let lanes = SfzKernel::from_text(NodeId(1), RATE, &text, dir.path())
                .unwrap()
                .consumed_expression_lanes()
                .to_vec();
            assert_eq!(lanes, [0, 1, 2, 3, 4, 6]);
            assert_lanes_match(type_id, &lanes, make.as_ref());
        } else {
            assert_lane_data_matches(type_id, make.as_ref());
        }
        // Volume and level are linear gains, applied together.
        let (a, b) = lane_effect(make.as_ref(), 0);
        assert!((ratio(&a[0], &b[0]) - 0.3).abs() < 1e-3, "{type_id} volume");
        let (a, b) = lane_effect(make.as_ref(), 4);
        assert!((ratio(&a[0], &b[0]) - 0.3).abs() < 1e-3, "{type_id} level");
        // Pan uses the patch-voice law: sqrt(1 - pan), sqrt(1 + pan).
        let (a, b) = lane_effect(make.as_ref(), 1);
        assert!(
            (ratio(&a[0], &b[0]) - 1.8f32.sqrt()).abs() < 1e-3,
            "{type_id} pan left"
        );
        assert!(
            (ratio(&a[1], &b[1]) - 0.2f32.sqrt()).abs() < 1e-3,
            "{type_id} pan right"
        );
    }
}

#[test]
fn E_kernels_dsp_expression_lane_data_matches_synth_behaviour() {
    for type_id in [
        "synth.studio",
        "synth.waveguide",
        "synth.drums",
        "synth.string_instrument",
        "synth.woodwind",
        "vocal.synth",
        "sampler.clean_strat",
    ] {
        assert_lane_data_matches(type_id, &|| {
            instantiate_kernel(&device(type_id, &[]), RATE).unwrap()
        });
    }
    for spec in builtin_device_specs() {
        assert!(
            consumed_expression_lanes(&spec.type_id).is_some(),
            "{} has no lane data",
            spec.type_id
        );
    }
    assert_eq!(consumed_expression_lanes("plugin.some_synth"), None);
    let program = PatchProgram {
        ops: vec![PatchOp::NoteExpr { slot: 6 }, PatchOp::NoteExpr { slot: 6 }],
        ..PatchProgram::default()
    };
    assert_eq!(patch_expression_lanes(&program), [0, 1, 4, 6]);
}

#[test]
fn E_kernels_dsp_waveguide_lanes_scale_the_note_velocity() {
    // Volume and level multiply the note's velocity; they do not replace it or each other.
    let soft = |events: &[GestureEvent]| {
        let mut on = note_on(0, 0, 57.);
        if let GestureKind::NoteOn { velocity, .. } = &mut on.kind {
            *velocity = 0.5;
        }
        let mut all = vec![on];
        all.extend_from_slice(events);
        let mut k = instantiate_kernel(&device("synth.waveguide", &[]), RATE).unwrap();
        play(&mut *k, 4_800, &all)
    };
    let peak = |y: &[f32]| y.iter().fold(0f32, |m, v| m.max(v.abs()));
    let base = soft(&[]);
    assert!(peak(&base) > 1e-3);
    assert_eq!(soft(&[lane(0, 0, 0, 1.)]), base, "volume 1 is neutral");
    assert_eq!(soft(&[lane(0, 0, 4, 1.)]), base, "level 1 is neutral");
    let both = soft(&[lane(0, 0, 0, 0.5), lane(0, 0, 4, 0.5)]);
    assert!(
        (peak(&both) / peak(&base) - 0.25).abs() < 1e-3,
        "{}",
        peak(&both) / peak(&base)
    );
    // A later note on the same slot starts with neutral lanes again.
    let mut k = instantiate_kernel(&device("synth.waveguide", &[]), RATE).unwrap();
    let mut second = note_on(4_800, 0, 57.);
    if let GestureKind::NoteOn { velocity, .. } = &mut second.kind {
        *velocity = 0.5;
    }
    let y = play(
        &mut *k,
        9_600,
        &[note_on(0, 0, 57.), lane(0, 0, 0, 0.1), second],
    );
    // The same soft note alone at the same onset (its excitation is seeded from the onset).
    let mut k = instantiate_kernel(&device("synth.waveguide", &[]), RATE).unwrap();
    let alone = play(&mut *k, 9_600, &[second]);
    assert_eq!(&y[4_800..], &alone[4_800..]);
}

#[test]
fn E_kernels_dsp_sfz_brightness_and_pressure_lanes_follow_the_program() {
    // Brightness and pressure are consumed only where the program routes controllers 74 and
    // 129; the published lanes must say so, program by program, and match the sound.
    let dir = tempfile::tempdir().unwrap();
    write_sine(dir.path(), "tone.wav", 440., 1.);
    let base = "<region> sample=tone.wav pitch_keycenter=69";
    let programs = [
        ("", &[0, 1, 2, 3, 4][..]),
        (
            " fil_type=lpf_2p cutoff=300 cutoff_oncc74=4800",
            &[0, 1, 2, 3, 4, 6],
        ),
        (" volume_oncc129=-12", &[0, 1, 2, 3, 4, 7]),
        (" xfout_locc74=0 xfout_hicc74=127", &[0, 1, 2, 3, 4, 6]),
        // A channel-controller gate does not read the note's brightness.
        (" locc74=0 hicc74=127", &[0, 1, 2, 3, 4]),
    ];
    for (extra, expected) in programs {
        let text = format!("{base}{extra}");
        let make = || -> Box<dyn AudioKernel> {
            Box::new(SfzKernel::from_text(NodeId(1), RATE, &text, dir.path()).unwrap())
        };
        let path = dir.path().join("p.sfz");
        std::fs::write(&path, &text).unwrap();
        let lanes = SfzKernel::program_expression_lanes(&path, None).unwrap();
        assert_eq!(lanes, expected, "{extra}");
        assert_eq!(
            SfzKernel::from_path(NodeId(1), RATE, &path)
                .unwrap()
                .consumed_expression_lanes(),
            expected
        );
        assert_lanes_match(&format!("sfz{extra}"), &lanes, &make);
    }
    assert_eq!(
        consumed_expression_lanes("sampler.sfz"),
        Some(&[0, 1, 2, 3, 4][..])
    );
}

fn voiced_on(offset: u32, slot: u16, voicing: u64, pitch: f64) -> GestureEvent {
    let mut e = note_on(offset, slot, pitch);
    if let GestureKind::NoteOn { voicing_id, .. } = &mut e.kind {
        *voicing_id = DefId(voicing);
    }
    e
}

/// Both samplers playing a looped 440 Hz sine with a slow (200 ms) attack, so any new attack
/// shows as a ramp.
fn legato_samplers(dir: &Path, mode: VoiceMode) -> Vec<(&'static str, Box<dyn AudioKernel>)> {
    write_sine(dir, "tone.wav", 440., 2.);
    let sfz = dir.join("tone.sfz");
    std::fs::write(
        &sfz,
        "<region> sample=tone.wav pitch_keycenter=69 ampeg_attack=0.2 ampeg_release=0.01",
    )
    .unwrap();
    let mut zones = device("sampler.zones", &[(2, 0.01), (4, 200.)]);
    zones.voice_mode = mode.clone();
    zones.extra = Some(Box::new(DeviceExtraSpec {
        zones: vec![SampleZoneSpec {
            path: dir.join("tone.wav").to_string_lossy().into_owned(),
            root_midi: 69.,
            ..Default::default()
        }],
        ..Default::default()
    }));
    vec![
        (
            "sampler.sfz",
            Box::new(
                SfzKernel::from_path_with_voice_mode(NodeId(1), RATE, &sfz, None, mode).unwrap(),
            ),
        ),
        ("sampler.zones", instantiate_kernel(&zones, RATE).unwrap()),
    ]
}

const FIFTH: f64 = 659.255;

#[test]
fn E_kernels_dsp_poly_legato_overlap_joins_without_a_new_attack() {
    let dir = tempfile::tempdir().unwrap();
    // A melody note overlapping the previous one, from another voicing, on another slot.
    let events = [
        voiced_on(0, 0, 1, 69.),
        voiced_on(14_400, 1, 2, 76.),
        note_off(15_000, 0),
        note_off(30_000, 1),
    ];
    for mode in [VoiceMode::PolyLegato, VoiceMode::Poly] {
        for (type_id, mut k) in legato_samplers(dir.path(), mode.clone()) {
            let y = play(&mut *k, 28_800, &events);
            let early = tone_level(&y[16_800..19_200], FIFTH);
            let late = tone_level(&y[26_400..28_800], FIFTH);
            let old = tone_level(&y[19_200..28_800], 440.);
            if mode == VoiceMode::PolyLegato {
                // Already at full level once the 30 ms glide ends, and the first note is gone.
                assert!(early > 0.95 * late, "{type_id}: {early} vs {late}");
                assert!(old < 0.01 * late, "{type_id}: old note {old}");
            } else {
                // Poly retriggers: the second note ramps up through its attack.
                assert!(early < 0.8 * late, "{type_id} poly: {early} vs {late}");
            }
        }
    }
}

#[test]
fn E_kernels_dsp_poly_legato_chord_siblings_do_not_join() {
    let dir = tempfile::tempdir().unwrap();
    let events = [voiced_on(0, 0, 1, 69.), voiced_on(0, 1, 1, 76.)];
    for (type_id, mut k) in legato_samplers(dir.path(), VoiceMode::PolyLegato) {
        let y = play(&mut *k, 14_400, &events);
        let (a, b) = (
            tone_level(&y[9_600..14_400], 440.),
            tone_level(&y[9_600..14_400], FIFTH),
        );
        assert!(a > 0.05 && b > 0.05, "{type_id}: chord tones {a} {b}");
    }
}

#[test]
fn E_kernels_dsp_slurred_glide_continues_the_sampled_voice() {
    // A score slur reaches the sampler as a NoteGlide on the same slot, in every voice mode.
    let dir = tempfile::tempdir().unwrap();
    let glide = GestureEvent {
        sample_offset: 14_400,
        kind: GestureKind::NoteGlide {
            voice_slot: 0,
            voicing_id: DefId(2),
            tone_id: DefId(7),
            predecessor_tone_id: DefId(1),
            target_pitch_midi: 76.,
            glide_frames: 960,
            velocity: 1.,
        },
    };
    for mode in [
        VoiceMode::Poly,
        VoiceMode::MonoLegato,
        VoiceMode::PolyLegato,
    ] {
        for (type_id, mut k) in legato_samplers(dir.path(), mode.clone()) {
            let y = play(&mut *k, 28_800, &[note_on(0, 0, 69.), glide]);
            let early = tone_level(&y[16_800..19_200], FIFTH);
            let late = tone_level(&y[26_400..28_800], FIFTH);
            assert!(early > 0.95 * late, "{type_id} {mode:?}: {early} vs {late}");
        }
    }
}

#[test]
fn E_kernels_dsp_high_rate_recordings_and_reversed_zones_are_band_limited() {
    // A 96 kHz recording at native pitch in a 48 kHz project steps two source frames per output
    // frame: its 30 kHz content would fold to 18 kHz without band-limiting.
    let dir = tempfile::tempdir().unwrap();
    let tone = |hz: f32| -> Vec<f32> {
        (0..96_000)
            .map(|i| 0.5 * (std::f32::consts::TAU * hz * i as f32 / 96_000.).sin())
            .collect()
    };
    let (hi, lo) = (tone(30_000.), tone(5_000.));
    write_wav_stereo(&dir.path().join("hi.wav"), 96_000, &hi, &hi).unwrap();
    write_wav_stereo(&dir.path().join("lo.wav"), 96_000, &lo, &lo).unwrap();
    let sfz = |name: &str| {
        let text = format!("<region> sample={name} pitch_keycenter=60");
        let mut k = SfzKernel::from_text(NodeId(1), RATE, &text, dir.path()).unwrap();
        play(&mut k, 16_384, &[note_on(0, 0, 60.)])
    };
    let passband = tone_level(&sfz("lo.wav")[2_048..], 5_000.);
    assert!(passband > 0.1, "{passband}");
    let alias = 20. * (tone_level(&sfz("hi.wav")[2_048..], 18_000.) / passband).log10();
    assert!(alias < -60., "96 kHz recording alias at {alias:.1} dB");

    // A reversed zone transposed an octave up is filtered like a forward one.
    write_sine(dir.path(), "high.wav", 15_000., 1.);
    write_sine(dir.path(), "low.wav", 5_000., 1.);
    let zone = |name: &str, hz: f64| {
        let spec = SampleZoneSpec {
            path: dir.path().join(name).to_string_lossy().into_owned(),
            root_midi: 60.,
            reverse: true,
            ..Default::default()
        };
        let mut k = SampleZoneKernel::new(NodeId(1), RATE, vec![spec]).unwrap();
        tone_level(&play(&mut k, 16_384, &[note_on(0, 0, 72.)])[2_048..], hz)
    };
    let passband = zone("low.wav", 10_000.);
    assert!(passband > 0.1, "{passband}");
    let alias = 20. * (zone("high.wav", 18_000.) / passband).log10();
    assert!(alias < -60., "reversed zone alias at {alias:.1} dB");
}
