#![allow(non_snake_case)]
//! Sampler parameter routing, SFZ loader errors, unanswered notes and instrument profiles.

use muz_kernels::*;
use muz_rt::AudioKernel;
use muz_types::{devices::param, *};
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

fn instance(type_id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(9),
        path: "w.dev".into(),
        spec: builtin_device_spec(type_id).unwrap(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn with_asset(type_id: &str, asset: &Path, params: &[(usize, f32)]) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        asset_path: Some(asset.to_str().unwrap().into()),
        param_values: params
            .iter()
            .map(|&(i, v)| (ParamIdx(i as u16), v))
            .collect(),
        ..instance(type_id)
    }
}

/// A two-second sine at `hz` with harmonics, so filters have something to remove.
fn write_tone(dir: &Path, name: &str, hz: f32) -> PathBuf {
    let n = RATE as usize * 2;
    let x: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let w = std::f32::consts::TAU * hz * t;
            0.3 * (w.sin() + 0.5 * (3. * w).sin() + 0.4 * (9. * w).sin())
        })
        .collect();
    let path = dir.join(name);
    write_wav_stereo(&path, RATE, &x, &x).unwrap();
    path
}

fn program(dir: &Path, text: &str) -> PathBuf {
    write_tone(dir, "tone.wav", 261.63);
    let path = dir.join("p.sfz");
    std::fs::write(&path, text).unwrap();
    path
}

fn on(at: u32, slot: u16, pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(u64::from(slot) + 1),
            tone_id: DefId(u64::from(slot) + 100),
            pitch_midi: pitch,
            velocity: 0.8,
        },
    }
}

fn off(at: u32, slot: u16) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind: GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(u64::from(slot) + 100),
            release_velocity: 0.,
        },
    }
}

fn at(at: u32, kind: GestureKind) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind,
    }
}

fn set(at_frame: u32, index: usize, value: f32) -> GestureEvent {
    at(
        at_frame,
        GestureKind::ParamSet {
            param: ParamIdx(index as u16),
            value,
        },
    )
}

/// Renders `frames` frames in 256-frame blocks; event offsets are absolute frames.
fn play(k: &mut dyn AudioKernel, events: &[GestureEvent], frames: usize) -> [Vec<f32>; 2] {
    k.reset(RATE);
    let mut out = [Vec::new(), Vec::new()];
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
        k.process(
            TransportSlice {
                start_frame: (b * BLOCK) as u64,
                frames: BLOCK as u32,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
            },
            &ev,
            &mut muz_rt::AudioBlock {
                inputs: &[],
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: BLOCK,
                sample_rate: RATE,
            },
        );
        out[0].extend(l);
        out[1].extend(r);
    }
    out
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

/// Energy of the first difference: a crude high-frequency measure.
fn edge(x: &[f32]) -> f32 {
    x.windows(2).map(|w| (w[1] - w[0]).powi(2)).sum()
}

#[test]
fn W_kernels_sfz_device_pan_follows_the_zone_sampler_law() {
    let dir = tempfile::tempdir().unwrap();
    let sfz = program(dir.path(), "<region> sample=tone.wav pitch_keycenter=60\n");
    let pan = param::sampler_sfz::PAN;
    let run = |params: &[(usize, f32)], events: &[GestureEvent]| {
        let mut k = instantiate_kernel(&with_asset("sampler.sfz", &sfz, params), RATE).unwrap();
        let mut all = vec![on(0, 0, 60.)];
        all.extend_from_slice(events);
        play(&mut *k, &all, 9_600)
    };
    let centre = run(&[], &[]);
    assert!(energy(&centre[0]) > 1.);
    // Hard left: the right channel is silent and the left is sqrt(2) louder.
    let left = run(&[(pan, -1.)], &[]);
    assert_eq!(energy(&left[1]), 0.);
    let ratio = (energy(&left[0]) / energy(&centre[0])).sqrt();
    assert!((ratio - 2f32.sqrt()).abs() < 1e-3, "{ratio}");
    // Half right: sqrt(1 - pan), sqrt(1 + pan).
    let half = run(&[(pan, 0.5)], &[]);
    let l = (energy(&half[0]) / energy(&centre[0])).sqrt();
    let r = (energy(&half[1]) / energy(&centre[1])).sqrt();
    assert!((l - 0.5f32.sqrt()).abs() < 1e-3 && (r - 1.5f32.sqrt()).abs() < 1e-3);
    // Pan is automatable: a ParamSet mid-note moves it.
    let moved = run(&[], &[set(4_800, pan, 1.)]);
    assert!(energy(&moved[0][..4_800]) > 0.5);
    assert_eq!(energy(&moved[0][4_800..]), 0.);
    // Gain still acts alongside pan.
    let quiet = run(&[(param::sampler_sfz::GAIN_DB, -20.)], &[]);
    let ratio = (energy(&quiet[0]) / energy(&centre[0])).sqrt();
    assert!((ratio - 0.1).abs() < 1e-3, "{ratio}");
}

#[test]
fn W_kernels_clean_strat_program_follows_every_voicing_parameter() {
    use param::sampler_clean_strat::*;
    let dir = tempfile::tempdir().unwrap();
    let sfz = program(
        dir.path(),
        "<region> sample=tone.wav pitch_keycenter=60 ampeg_release=4\n",
    );
    let run = |params: &[(usize, f32)]| {
        // Held for 0.5 s, then 0.5 s of release.
        let mut all: Vec<(usize, f32)> = vec![(SUSTAIN, 1.), (CUTOFF_HZ, 18_000.), (RELEASE_S, 1.)];
        all.extend_from_slice(params);
        let d = with_asset("sampler.clean_strat", &sfz, &all);
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        play(&mut *k, &[on(0, 0, 60.), off(24_000, 0)], 48_000)
    };
    let open = run(&[]);
    let held = |y: &[Vec<f32>; 2]| energy(&y[0][12_000..24_000]);
    let tail = |y: &[Vec<f32>; 2]| energy(&y[0][36_000..48_000]);
    assert!(held(&open) > 1.);
    // Cutoff: a 400 Hz low-pass removes the upper harmonics.
    let dark = run(&[(CUTOFF_HZ, 400.)]);
    assert!(edge(&dark[0][12_000..24_000]) < edge(&open[0][12_000..24_000]) * 0.2);
    // Filter mode: a high-pass at the same cutoff keeps them instead.
    let thin = run(&[(CUTOFF_HZ, 400.), (FILTER_MODE, 1.)]);
    assert!(edge(&thin[0][12_000..24_000]) > edge(&dark[0][12_000..24_000]) * 5.);
    // Resonance: a peak at the cutoff changes the held level.
    let peaked = run(&[(CUTOFF_HZ, 800.), (RESONANCE, 12.)]);
    let flat = run(&[(CUTOFF_HZ, 800.)]);
    assert!((held(&peaked) / held(&flat) - 1.).abs() > 0.1);
    // Sustain: the held level settles at the sustain value.
    let low = run(&[(SUSTAIN, 0.1)]);
    let ratio = (held(&low) / held(&open)).sqrt();
    assert!((0.05..0.2).contains(&ratio), "{ratio}");
    // Attack: a 0.4 s attack is still quiet over the first 20 ms.
    let slow = run(&[(ATTACK_S, 0.4)]);
    assert!(energy(&slow[0][..960]) < energy(&open[0][..960]) * 0.05);
    // Decay: with sustain 0.1, a 2 s decay is still loud at 0.25 s; the default is not.
    let long_decay = run(&[(SUSTAIN, 0.1), (DECAY_S, 2.)]);
    assert!(held(&long_decay) > held(&low) * 10.);
    // Release: the device envelope ends the voice long before the program's 4 s release.
    let short = run(&[(RELEASE_S, 0.01)]);
    assert!(tail(&open) > 1e-3);
    assert_eq!(tail(&short), 0.);
    // Drive saturates harder.
    let hot = run(&[(DRIVE, 20.)]);
    let peak = |y: &[Vec<f32>; 2]| y[0].iter().fold(0f32, |m, v| m.max(v.abs()));
    assert!(peak(&hot) <= 1.0 + 1e-6 && held(&hot) > held(&open) * 2.);
    // Vibrato moves the pitch: the waveform drifts from the steady one.
    let wobble = run(&[(VIBRATO_HZ, 6.), (VIBRATO_SEMITONES, 1.)]);
    let diff: f32 = wobble[0][12_000..24_000]
        .iter()
        .zip(&open[0][12_000..24_000])
        .map(|(a, b)| (a - b).powi(2))
        .sum();
    assert!(diff > held(&open) * 0.1);
    // Gain.
    let quiet = run(&[(GAIN_DB, -32.)]);
    let ratio = (held(&quiet) / held(&open)).sqrt();
    assert!((ratio - 10f32.powf(-20. / 20.)).abs() < 1e-3, "{ratio}");
}

#[test]
fn W_kernels_clean_strat_program_rejects_a_waveform() {
    let dir = tempfile::tempdir().unwrap();
    let sfz = program(dir.path(), "<region> sample=tone.wav\n");
    let waveform = param::sampler_clean_strat::WAVEFORM;
    let err = instantiate_kernel(
        &with_asset("sampler.clean_strat", &sfz, &[(waveform, 1.)]),
        RATE,
    )
    .err()
    .unwrap();
    assert_eq!(
        err,
        KernelError::ParamWithoutEffect {
            path: "w.dev".into(),
            type_id: "sampler.clean_strat".into(),
            param: "waveform".into(),
        }
    );
    // The catalogue default is accepted, and without an asset any waveform is the synth's.
    instantiate_kernel(&with_asset("sampler.clean_strat", &sfz, &[]), RATE).unwrap();
    let synth = DeviceInstanceSpec {
        param_values: vec![(ParamIdx(waveform as u16), 1.)],
        ..instance("sampler.clean_strat")
    };
    instantiate_kernel(&synth, RATE).unwrap();
}

#[test]
fn W_kernels_sfz_errors_name_the_missing_sample_and_the_malformed_include() {
    let dir = tempfile::tempdir().unwrap();
    write_tone(dir.path(), "a.wav", 261.63);
    std::fs::create_dir(dir.path().join("arts")).unwrap();
    std::fs::write(
        dir.path().join("arts/sustain.sfz"),
        "<control>\nset_cc1=96\n<group>\nampeg_release=0.5\n<region> sample=../a.wav key=60\n",
    )
    .unwrap();
    // A typo in an articulation file of a keyswitch program, as found in a public pack.
    std::fs::write(
        dir.path().join("arts/tremolo.sfz"),
        "<group>\n<region>\nsample=../a.wav\nkey=60\nvolume-1\n",
    )
    .unwrap();
    let ks = dir.path().join("ks.sfz");
    std::fs::write(
        &ks,
        "<global> sw_default=c2 sw_lokey=c2 sw_hikey=d2 sw_last=c2\n#include \"arts/sustain.sfz\"\n\
         <global> sw_default=c2 sw_lokey=c2 sw_hikey=d2 sw_last=d2\n#include \"arts/tremolo.sfz\"\n",
    )
    .unwrap();
    let err = instantiate_kernel(&with_asset("sampler.sfz", &ks, &[]), RATE)
        .err()
        .unwrap();
    let KernelError::SfzLoad { program, error, .. } = &err else {
        panic!("{err:?}");
    };
    let SfzLoadError::Parse(parse) = &**error else {
        panic!("{err:?}");
    };
    assert_eq!(program, &ks);
    assert_eq!(parse.kind, SfzParseErrorKind::MalformedLine);
    assert!(parse.path.as_ref().unwrap().ends_with("arts/tremolo.sfz"));
    assert_eq!((parse.line, parse.text.as_str()), (5, "volume-1"));
    assert!(!err.is_missing_external_asset());
    let message = err.to_string();
    assert!(
        message.contains("tremolo.sfz:5") && message.contains("volume-1"),
        "{message}"
    );

    // A sample directory names the unreadable sample too.
    let samples = dir.path().join("dir");
    std::fs::create_dir(&samples).unwrap();
    std::fs::write(samples.join("piano_c4.wav"), b"not audio").unwrap();
    let err = instantiate_kernel(&with_asset("sampler.dir", &samples, &[]), RATE)
        .err()
        .unwrap();
    assert!(
        matches!(&err, KernelError::SfzLoad { error, .. }
            if matches!(&**error, SfzLoadError::Sample(SfzSampleError { sample, .. })
                if sample.ends_with("piano_c4.wav"))),
        "{err:?}"
    );
    assert!(
        !err.is_missing_external_asset(),
        "a corrupt sample is not a missing pack"
    );
}

/// A region in an included articulation file whose sample is not installed: the error names
/// the sample and the included file and line of its region (not the top-level program), it
/// counts as a missing external asset, and `sampler.clean_strat` reports it the same way.
#[test]
fn W_kernels_a_missing_sample_in_an_included_file_names_that_file() {
    let dir = tempfile::tempdir().unwrap();
    write_tone(dir.path(), "a.wav", 261.63);
    std::fs::write(
        dir.path().join("arts.sfz"),
        "// articulation\n<group> ampeg_release=0.2\n<region> sample=a.wav key=60\n\
         <region>\nsample=not_installed.wav\nkey=62\n",
    )
    .unwrap();
    let main = dir.path().join("main.sfz");
    std::fs::write(&main, "<control> set_cc1=90\n#include \"arts.sfz\"\n").unwrap();
    for type_id in ["sampler.sfz", "sampler.clean_strat"] {
        let err = instantiate_kernel(&with_asset(type_id, &main, &[]), RATE)
            .err()
            .unwrap_or_else(|| panic!("{type_id}: loaded with a missing sample"));
        let KernelError::SfzLoad { program, error, .. } = &err else {
            panic!("{type_id}: {err:?}");
        };
        let SfzLoadError::Sample(sample) = &**error else {
            panic!("{type_id}: {err:?}");
        };
        assert_eq!(program, &main);
        assert!(sample.sample.ends_with("not_installed.wav"), "{sample:?}");
        assert!(
            sample
                .region_file
                .as_deref()
                .is_some_and(|f| f.ends_with("arts.sfz")),
            "{sample:?}"
        );
        assert_eq!(sample.region_line, 4);
        assert!(err.is_missing_external_asset(), "{type_id}: {err:?}");
        // The static profile reads the program without decoding: it does not fail.
        let profile = instrument_profile(&with_asset(type_id, &main, &[])).unwrap();
        assert!(profile.coverage.unwrap().answers(62., 0.8));
    }
}

#[test]
fn W_kernels_keyswitch_program_with_included_articulations_plays_each() {
    // Each articulation is its own program file with `<control>` and `<group>` headers, pulled
    // into the keyswitch program under a `<global>` that sets its switch key.
    let dir = tempfile::tempdir().unwrap();
    write_tone(dir.path(), "low.wav", 130.81);
    write_tone(dir.path(), "high.wav", 523.25);
    for (name, sample) in [("sus", "low.wav"), ("pizz", "high.wav")] {
        std::fs::write(
            dir.path().join(format!("{name}.sfz")),
            format!(
                "<control>\nlabel_cc1=Dynamics\nset_cc1=96\n<group>\nampeg_release=0.3\ngain_cc1=29\n\
                 <region>\nsample={sample}\nlokey=48\nhikey=72\npitch_keycenter=60\n"
            ),
        )
        .unwrap();
    }
    let ks = dir.path().join("ks.sfz");
    std::fs::write(
        &ks,
        "<global>\nsw_default=c2\nsw_lokey=c2\nsw_hikey=d2\nsw_last=c2\nsw_label=Sustain\n\n\
         #include \"sus.sfz\"\n\n\
         <global>\nsw_default=c2\nsw_lokey=c2\nsw_hikey=d2\nsw_last=d2\nsw_label=Pizzicato\n\n\
         #include \"pizz.sfz\"\n",
    )
    .unwrap();
    let d = with_asset("sampler.sfz", &ks, &[]);
    let report = instantiate_kernel_with_report(&d, RATE).unwrap();
    let mut k = report.kernel;
    let notes = report.unanswered_notes.unwrap();
    let ks_event = |key| at(0, GestureKind::Keyswitch { key });
    let sustain = play(&mut *k, &[ks_event(36), on(0, 0, 60.)], 4_800);
    let pizz = play(&mut *k, &[ks_event(38), on(0, 0, 60.)], 4_800);
    let default = play(&mut *k, &[on(0, 0, 60.)], 4_800);
    assert!(energy(&sustain[0]) > 1. && energy(&pizz[0]) > 1.);
    assert_ne!(
        sustain[0], pizz[0],
        "the switch selects a different articulation"
    );
    assert_eq!(
        default[0], sustain[0],
        "sw_default selects the first articulation"
    );
    assert_eq!(notes.count(), 0);
    // A switch key inside the declared range that no articulation uses selects nothing: the
    // note is dropped, and counted.
    let none = play(&mut *k, &[ks_event(37), on(0, 0, 60.)], 4_800);
    assert_eq!(energy(&none[0]), 0.);
    assert_eq!((notes.count(), notes.keys()), (1, vec![60]));
}

#[test]
fn W_kernels_samplers_count_notes_no_zone_answers() {
    let dir = tempfile::tempdir().unwrap();
    // SFZ: keys 60..62 at any velocity, 64 only at high velocity, 70 only on release.
    let sfz = program(
        dir.path(),
        "<region> sample=tone.wav lokey=60 hikey=62\n\
         <region> sample=tone.wav key=64 lovel=120\n\
         <region> sample=tone.wav key=70 trigger=release\n\
         <region> sample=tone.wav key=36 sw_last=36 sw_lokey=36 sw_hikey=36\n",
    );
    let report =
        instantiate_kernel_with_report(&with_asset("sampler.sfz", &sfz, &[]), RATE).unwrap();
    let mut k = report.kernel;
    let notes = report.unanswered_notes.unwrap();
    play(
        &mut *k,
        &[
            on(0, 0, 61.),
            on(10, 1, 64.),
            on(20, 2, 70.),
            on(30, 3, 59.),
            on(40, 4, 36.),
            on(50, 5, 59.),
        ],
        1_024,
    );
    // 64 at velocity 0.8 (102) misses its layer; 59 has no region; 70 sounds on release; 36
    // is a keyswitch.
    assert_eq!(notes.count(), 3);
    assert_eq!(notes.keys(), [59, 64]);
    notes.clear();
    assert_eq!((notes.count(), notes.keys()), (0, vec![]));

    // Zones and kit pads count the same way.
    let tone = dir.path().join("tone.wav");
    let zones = DeviceInstanceSpec {
        extra: Some(Box::new(DeviceExtraSpec {
            zones: vec![SampleZoneSpec {
                path: tone.to_str().unwrap().into(),
                lokey: 60,
                hikey: 64,
                ..SampleZoneSpec::default()
            }],
            ..DeviceExtraSpec::default()
        })),
        ..instance("sampler.zones")
    };
    let report = instantiate_kernel_with_report(&zones, RATE).unwrap();
    let mut k = report.kernel;
    let notes = report.unanswered_notes.unwrap();
    play(
        &mut *k,
        &[on(0, 0, 62.), on(10, 1, 50.), on(20, 2, 80.)],
        512,
    );
    assert_eq!((notes.count(), notes.keys()), (2, vec![50, 80]));

    let kit = DeviceInstanceSpec {
        extra: Some(Box::new(DeviceExtraSpec {
            kit: Some(KitSpec {
                voices: vec![KitVoiceSpec {
                    name: "kick".into(),
                    midi_note: 36,
                    source: KitVoiceSource::Sample(Box::new(SampleZoneSpec {
                        path: tone.to_str().unwrap().into(),
                        ..SampleZoneSpec::default()
                    })),
                    gain_db: 0.,
                    pan_bias: 0.,
                    choke_group: None,
                }],
            }),
            ..DeviceExtraSpec::default()
        })),
        ..instance("synth.kit")
    };
    let report = instantiate_kernel_with_report(&kit, RATE).unwrap();
    let mut k = report.kernel;
    let notes = report.unanswered_notes.unwrap();
    play(&mut *k, &[on(0, 0, 36.), on(10, 1, 38.)], 512);
    assert_eq!((notes.count(), notes.keys()), (1, vec![38]));

    // Synthesisers answer every note and keep no count.
    let synth = instantiate_kernel_with_report(&instance("synth.studio"), RATE).unwrap();
    assert!(synth.unanswered_notes.is_none());
}

#[test]
fn W_kernels_instrument_profile_reads_coverage_and_lanes_without_decoding() {
    let dir = tempfile::tempdir().unwrap();
    // The sample files do not exist: the profile reads only the program text.
    std::fs::write(
        dir.path().join("art.sfz"),
        "<group> lovel=0 hivel=90\n<region> sample=missing.wav lokey=48 hikey=59\n",
    )
    .unwrap();
    let sfz = dir.path().join("ks.sfz");
    std::fs::write(
        &sfz,
        "<global> sw_last=24 sw_lokey=24 sw_hikey=25\n#include \"art.sfz\"\n\
         <region> sample=missing.wav key=72 cutoff_cc74=1200\n\
         <region> sample=missing.wav on_locc64=64 on_hicc64=127\n",
    )
    .unwrap();
    let profile = instrument_profile(&with_asset("sampler.sfz", &sfz, &[])).unwrap();
    let coverage = profile.coverage.as_ref().unwrap();
    assert!(coverage.answers(50., 0.5));
    assert!(!coverage.answers(50., 0.9), "above the layer's hivel");
    // The region after the include keeps the included `<group>` (SFZ header scope).
    assert!(coverage.answers(72., 0.5) && !coverage.answers(72., 1.));
    assert!(
        coverage.answers(24., 1.),
        "the keyswitch is not a lost note"
    );
    assert!(!coverage.answers(60., 0.5));
    assert!(
        !coverage.answers(25., 0.5),
        "a declared switch key no region uses"
    );
    // A `ks` of 25 is inside the declared range but selects no articulation.
    assert_eq!(profile.keyswitches.as_deref(), Some(&[24][..]));
    assert!(profile.keyswitch_selects(24) && !profile.keyswitch_selects(25));
    // Brightness is consumed (controller 74 is routed); vibrato and pressure are not.
    assert_eq!(
        profile.expression_lanes.as_deref(),
        Some(&[0, 1, 2, 3, 4, 6][..])
    );
    assert_eq!(profile.unconsumed_lanes([0, 7, 5, 7]), [5, 7]);

    // A malformed program is the error instantiation would give.
    let broken = dir.path().join("broken.sfz");
    std::fs::write(&broken, "<region> sample=a.wav\nvolume-1\n").unwrap();
    assert!(matches!(
        instrument_profile(&with_asset("sampler.sfz", &broken, &[])),
        Err(KernelError::SfzLoad { error, .. }) if matches!(*error, SfzLoadError::Parse(_))
    ));
    assert!(matches!(
        instrument_profile(&instance("sampler.sfz")),
        Err(KernelError::MissingAsset { .. })
    ));

    // Zone tables and kits from their specs; synthesisers cover every key.
    let zones = DeviceInstanceSpec {
        extra: Some(Box::new(DeviceExtraSpec {
            zones: vec![SampleZoneSpec {
                path: "x.wav".into(),
                lokey: 40,
                hikey: 41,
                ..SampleZoneSpec::default()
            }],
            ..DeviceExtraSpec::default()
        })),
        ..instance("sampler.zones")
    };
    let profile = instrument_profile(&zones).unwrap();
    let coverage = profile.coverage.unwrap();
    assert!(coverage.answers(41., 0.2) && !coverage.answers(42., 0.2));
    assert_eq!(
        profile.expression_lanes.as_deref(),
        Some(&[0, 1, 2, 3, 4][..])
    );
    let kit = instrument_profile(&instance("synth.kit")).unwrap();
    assert_eq!(kit.coverage, Some(KeyCoverage::default()));
    assert_eq!(kit.unconsumed_lanes([0, 2, 4]), [2]);
    // A patch pad that reads a lane adds it.
    let patch_pad = DeviceInstanceSpec {
        extra: Some(Box::new(DeviceExtraSpec {
            kit: Some(KitSpec {
                voices: vec![KitVoiceSpec {
                    name: "fm".into(),
                    midi_note: 50,
                    source: KitVoiceSource::Patch(Box::new(PatchProgram {
                        ops: vec![PatchOp::NoteExpr { slot: 6 }],
                        ..PatchProgram::default()
                    })),
                    gain_db: 0.,
                    pan_bias: 0.,
                    choke_group: None,
                }],
            }),
            ..DeviceExtraSpec::default()
        })),
        ..instance("synth.kit")
    };
    let profile = instrument_profile(&patch_pad).unwrap();
    assert_eq!(profile.expression_lanes.as_deref(), Some(&[0, 1, 4, 6][..]));
    assert!(profile.coverage.unwrap().answers(50., 0.1));
    let synth = instrument_profile(&instance("synth.studio")).unwrap();
    assert_eq!(synth.coverage, None);
}

#[test]
fn W_kernels_sfz_layouts_restore_from_a_snapshot_exactly() {
    use param::sampler_clean_strat::*;
    let dir = tempfile::tempdir().unwrap();
    let sfz = program(dir.path(), "<region> sample=tone.wav pitch_keycenter=60\n");
    for d in [
        with_asset("sampler.sfz", &sfz, &[(param::sampler_sfz::PAN, 0.4)]),
        with_asset(
            "sampler.clean_strat",
            &sfz,
            &[(VIBRATO_SEMITONES, 0.5), (RESONANCE, 4.), (SUSTAIN, 0.5)],
        ),
    ] {
        let events = [on(0, 0, 60.), on(300, 1, 64.), off(2_000, 0)];
        let mut whole = instantiate_kernel(&d, RATE).unwrap();
        let reference = play(&mut *whole, &events, 4_096);
        // Render the first 2048 frames, snapshot, and continue in a fresh kernel.
        let mut first = instantiate_kernel(&d, RATE).unwrap();
        let head = play(&mut *first, &events, 2_048);
        let mut blob = vec![0; first.snapshot_byte_len()];
        first.write_snapshot(RATE, &mut blob).unwrap();
        let mut second = instantiate_kernel(&d, RATE).unwrap();
        second.reset(RATE);
        second.read_snapshot(RATE, &blob).unwrap();
        let mut tail = [Vec::new(), Vec::new()];
        for b in 8..16 {
            let mut l = vec![0.; BLOCK];
            let mut r = vec![0.; BLOCK];
            second.process(
                TransportSlice {
                    start_frame: (b * BLOCK) as u64,
                    frames: BLOCK as u32,
                    start_tick: ScoreTick(0),
                    end_tick: ScoreTick(0),
                },
                &[],
                &mut muz_rt::AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut [&mut l, &mut r],
                    frames: BLOCK,
                    sample_rate: RATE,
                },
            );
            tail[0].extend(l);
            tail[1].extend(r);
        }
        assert_eq!(head[0], reference[0][..2_048]);
        assert!(energy(&reference[0][2_048..]) > 1e-3);
        assert_eq!(tail[0], reference[0][2_048..], "{}", d.spec.type_id);
        assert_eq!(tail[1], reference[1][2_048..], "{}", d.spec.type_id);
    }
}

fn kit_with_tone(tone: &Path) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        extra: Some(Box::new(DeviceExtraSpec {
            kit: Some(KitSpec {
                voices: vec![KitVoiceSpec {
                    name: "tom".into(),
                    midi_note: 45,
                    source: KitVoiceSource::Sample(Box::new(SampleZoneSpec {
                        path: tone.to_str().unwrap().into(),
                        ..SampleZoneSpec::default()
                    })),
                    gain_db: 0.,
                    pan_bias: 0.,
                    choke_group: None,
                }],
            }),
            ..DeviceExtraSpec::default()
        })),
        ..instance("synth.kit")
    }
}

#[test]
fn W_kernels_kit_lane_data_matches_its_pads() {
    let dir = tempfile::tempdir().unwrap();
    let tone = write_tone(dir.path(), "tom.wav", 110.);
    let kit = kit_with_tone(&tone);
    let lane = |param: u16, value: f32| {
        at(
            0,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(param),
                value,
            },
        )
    };
    let consumed = consumed_expression_lanes("synth.kit").unwrap();
    let mut k = instantiate_kernel(&kit, RATE).unwrap();
    let base = play(&mut *k, &[on(0, 0, 45.)], 4_800);
    assert!(energy(&base[0]) > 1.);
    for which in 0..EXPRESSION_LANES.len() as u16 {
        let value = if which == 1 { -0.6 } else { 0.3 };
        let moved = play(&mut *k, &[on(0, 0, 45.), lane(which, value)], 4_800);
        assert_eq!(
            consumed.contains(&which),
            moved != base,
            "synth.kit lane {}",
            EXPRESSION_LANES[which as usize]
        );
    }
}
