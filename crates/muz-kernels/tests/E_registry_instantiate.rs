#![allow(non_snake_case)]
//! Kernel instantiation reads the shared catalogue and never substitutes a
//! different device: failures come back as typed `KernelError`s.

use muz_kernels::*;
use muz_rt::AudioKernel;
use muz_types::*;
use std::{io::ErrorKind, path::Path};

const RATE: u32 = 48_000;

fn instance(type_id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(7),
        path: "t.dev".into(),
        spec: builtin_device_spec(type_id).unwrap_or_else(|| DeviceSpec {
            type_id: type_id.into(),
            category: DeviceCategory::InsertFx,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: vec![],
            supports_exact_checkpoint: true,
        }),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

fn with_asset(type_id: &str, asset: &Path) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        asset_path: Some(asset.to_str().unwrap().into()),
        ..instance(type_id)
    }
}

fn zone(path: &Path) -> SampleZoneSpec {
    SampleZoneSpec {
        path: path.to_str().unwrap().into(),
        ..SampleZoneSpec::default()
    }
}

fn tone(frames: usize) -> Vec<f32> {
    (0..frames).map(|n| (n as f32 * 0.05).sin() * 0.5).collect()
}

fn note_on(at: u32) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind: GestureKind::NoteOn {
            voice_slot: 0,
            voicing_id: DefId(1),
            tone_id: DefId(2),
            pitch_midi: 60.,
            velocity: 0.8,
        },
    }
}

fn note_off(at: u32) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind: GestureKind::NoteOff {
            voice_slot: 0,
            tone_id: DefId(2),
            release_velocity: 0.,
        },
    }
}

/// Renders `blocks` blocks of 256 frames; `events` go to the first block.
fn render(k: &mut dyn AudioKernel, events: &[GestureEvent], blocks: usize) -> Vec<f32> {
    let input: Vec<f32> = (0..256).map(|n| (n as f32 * 0.07).sin() * 0.3).collect();
    let mut out = Vec::new();
    for b in 0..blocks {
        let mut l = vec![0.; 256];
        let mut r = vec![0.; 256];
        let ev: Vec<GestureEvent> = events
            .iter()
            .filter(|e| e.sample_offset as usize / 256 == b)
            .map(|e| GestureEvent {
                sample_offset: e.sample_offset % 256,
                ..*e
            })
            .collect();
        let _ = k.process(
            TransportSlice {
                start_frame: (b * 256) as u64,
                frames: 256,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
            },
            &ev,
            &mut muz_rt::AudioBlock {
                inputs: &[&input, &input],
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: 256,
            },
        );
        out.extend(l.iter().zip(&r).flat_map(|(a, b)| [*a, *b]));
    }
    out
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

#[test]
fn unknown_type_id_is_an_error_not_a_gain_kernel() {
    let err = instantiate_kernel(&instance("fx.nonexistent"), RATE)
        .err()
        .expect("unknown device must not instantiate");
    assert_eq!(
        err,
        KernelError::UnknownDevice {
            path: "t.dev".into(),
            type_id: "fx.nonexistent".into()
        }
    );
    assert_eq!(err.device_path(), "t.dev");
    assert!(!err.is_missing_external_asset());
}

#[test]
fn sampler_without_an_asset_is_missing_asset() {
    for type_id in ["sampler.sfz", "sampler.dir", "fx.convolution"] {
        let err = instantiate_kernel(&instance(type_id), RATE).err().unwrap();
        assert!(
            matches!(&err, KernelError::MissingAsset { type_id: t, .. } if t == type_id),
            "{type_id}: {err:?}"
        );
    }
    // Without an asset, `sampler.clean_strat` is its own studio voicing.
    instantiate_kernel(&instance("sampler.clean_strat"), RATE).unwrap();
}

#[test]
fn unreadable_sfz_dir_or_ir_is_an_asset_error_not_a_studio_synth() {
    let dir = tempfile::tempdir().unwrap();
    for (type_id, file) in [
        ("sampler.sfz", "missing.sfz"),
        ("sampler.clean_strat", "missing.sfz"),
        ("fx.convolution", "missing.wav"),
    ] {
        let missing = dir.path().join(file);
        let err = instantiate_kernel(&with_asset(type_id, &missing), RATE)
            .err()
            .unwrap();
        assert_eq!(
            err,
            KernelError::AssetLoad {
                path: "t.dev".into(),
                type_id: type_id.into(),
                asset: missing.clone(),
                kind: ErrorKind::NotFound,
            }
        );
        assert!(err.is_missing_external_asset());
    }
    let empty_dir = dir.path().join("empty");
    std::fs::create_dir(&empty_dir).unwrap();
    let err = instantiate_kernel(&with_asset("sampler.dir", &empty_dir), RATE)
        .err()
        .unwrap();
    assert!(
        matches!(&err, KernelError::SfzLoad { program, error, .. }
            if program == &empty_dir && matches!(**error,
                SfzLoadError::Parse(SfzParseError { kind: SfzParseErrorKind::NoRegions, .. }))),
        "{err:?}"
    );
    assert!(
        !err.is_missing_external_asset(),
        "an empty directory is not a missing pack"
    );
    let corrupt = dir.path().join("corrupt.sfz");
    std::fs::write(&corrupt, "<region> sample=nothing_here.wav\n").unwrap();
    let err = instantiate_kernel(&with_asset("sampler.sfz", &corrupt), RATE)
        .err()
        .unwrap();
    // The program parses; its region's sample is what is missing, and the error names it.
    assert!(
        matches!(&err, KernelError::SfzLoad { program, error, .. }
            if program == &corrupt && matches!(&**error,
                SfzLoadError::Sample(SfzSampleError { sample, kind: ErrorKind::NotFound, .. })
                    if sample.ends_with("nothing_here.wav"))),
        "{err:?}"
    );
}

#[test]
fn sampler_zone_that_cannot_load_names_its_zone() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    write_wav_stereo(&good, RATE, &tone(480), &tone(480)).unwrap();
    let missing = dir.path().join("missing.wav");
    let mut d = instance("sampler.zones");
    d.extra = Some(Box::new(DeviceExtraSpec {
        zones: vec![zone(&good), zone(&missing)],
        ..Default::default()
    }));
    let err = instantiate_kernel(&d, RATE).err().unwrap();
    assert_eq!(
        err,
        KernelError::ZoneLoad {
            path: "t.dev".into(),
            type_id: "sampler.zones".into(),
            pad: None,
            zone: 1,
            asset: missing.clone(),
            kind: ErrorKind::NotFound,
        }
    );
    assert!(err.is_missing_external_asset());
}

#[test]
fn patch_and_kit_sample_zones_that_cannot_load_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    write_wav_stereo(&good, RATE, &tone(480), &tone(480)).unwrap();
    let missing = dir.path().join("missing.wav");

    // A patch whose second zone is missing: the old loader dropped it and
    // shifted later zone indices.
    let mut d = instance("patch.sampled");
    d.patch = Some(PatchProgram {
        ops: vec![PatchOp::Const(0.)],
        sample_zones: vec![zone(&good), zone(&missing)],
        ..PatchProgram::default()
    });
    let err = instantiate_kernel(&d, RATE).err().unwrap();
    assert!(
        matches!(&err, KernelError::ZoneLoad { pad: None, zone: 1, asset, kind: ErrorKind::NotFound, .. } if asset == &missing),
        "{err:?}"
    );

    let mut kit = instance("synth.kit");
    let pad = |name: &str, note: u8, path: &Path| KitVoiceSpec {
        name: name.into(),
        midi_note: note,
        source: KitVoiceSource::Sample(Box::new(zone(path))),
        gain_db: 0.,
        pan_bias: 0.,
        choke_group: None,
    };
    kit.extra = Some(Box::new(DeviceExtraSpec {
        kit: Some(KitSpec {
            voices: vec![pad("kick", 36, &good), pad("snare", 38, &missing)],
        }),
        ..Default::default()
    }));
    let err = instantiate_kernel(&kit, RATE).err().unwrap();
    assert!(
        matches!(&err, KernelError::ZoneLoad { pad: Some(1), zone: 0, asset, .. } if asset == &missing),
        "{err:?}"
    );
}

#[test]
fn rack_branch_errors_propagate() {
    let mut rack = instance("fx.rack");
    rack.extra = Some(Box::new(DeviceExtraSpec {
        rack: Some(RackSpec {
            branches: vec![RackBranchSpec {
                devices: vec![
                    instance("fx.gain"),
                    DeviceInstanceSpec {
                        path: "t.dev.branch".into(),
                        ..instance("fx.revreb")
                    },
                ],
                ..Default::default()
            }],
            modulations: vec![],
        }),
        ..Default::default()
    }));
    let err = instantiate_kernel(&rack, RATE).err().unwrap();
    assert_eq!(
        err,
        KernelError::UnknownDevice {
            path: "t.dev.branch".into(),
            type_id: "fx.revreb".into()
        }
    );
}

/// R3: a kernel built through its public constructor (whose defaults used to
/// be restated in each constructor) renders exactly like the same device
/// instantiated with catalogue defaults.
#[test]
fn kernel_constructor_defaults_equal_catalogue_defaults() {
    let id = NodeId(7);
    let events = [note_on(5), note_off(700)];
    let cases: Vec<(&str, Box<dyn AudioKernel>)> = vec![
        ("synth.studio", Box::new(StudioSynthKernel::new(id, RATE))),
        ("synth.drums", Box::new(DrumSynthKernel::new(id, RATE))),
        (
            "fx.lp",
            Box::new(SvfFilterKernel::new(id, RATE, FilterMode::LowPass)),
        ),
        (
            "fx.hp",
            Box::new(SvfFilterKernel::new(id, RATE, FilterMode::HighPass)),
        ),
        (
            "fx.bp",
            Box::new(SvfFilterKernel::new(id, RATE, FilterMode::BandPass)),
        ),
        ("fx.comp", Box::new(CompressorKernel::new(id, RATE))),
        ("fx.amp_crunch", Box::new(AmpCrunchKernel::new(id, RATE))),
        ("bus.stereo", Box::new(StereoBusKernel::new(id, RATE))),
        ("synth.waveguide", Box::new(WaveguideKernel::new(id, RATE))),
        ("synth.woodwind", Box::new(WoodwindKernel::new(id, RATE))),
        ("fx.reverb", Box::new(ReverbKernel::new(id, RATE))),
        ("fx.stage", Box::new(StageKernel::new(id, RATE))),
        (
            "synth.string_instrument",
            Box::new(StringInstrumentKernel::new(id, RATE)),
        ),
    ];
    for (type_id, mut direct) in cases {
        let mut registered = instantiate_kernel(&instance(type_id), RATE).unwrap();
        direct.reset(RATE);
        registered.reset(RATE);
        let a = render(&mut *direct, &events, 8);
        let b = render(&mut *registered, &events, 8);
        assert!(energy(&b) > 0., "{type_id} rendered silence");
        assert!(
            a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()),
            "{type_id}: constructor defaults differ from the catalogue"
        );
    }
}

#[test]
fn every_catalogue_device_instantiates_with_its_assets() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("tone_c4.wav");
    write_wav_stereo(&wav, RATE, &tone(4800), &tone(4800)).unwrap();
    let sfz = dir.path().join("tone.sfz");
    std::fs::write(&sfz, "<region> sample=tone_c4.wav pitch_keycenter=60\n").unwrap();
    for type_id in builtin_device_type_ids() {
        let d = match type_id {
            "sampler.sfz" => with_asset(type_id, &sfz),
            "sampler.dir" => with_asset(type_id, dir.path()),
            "fx.convolution" => with_asset(type_id, &wav),
            _ => instance(type_id),
        };
        instantiate_kernel(&d, RATE).unwrap_or_else(|e| panic!("{type_id}: {e}"));
    }
}

#[test]
fn sampler_sfz_release_and_attack_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("long.wav");
    write_wav_stereo(
        &wav,
        RATE,
        &tone(RATE as usize * 2),
        &tone(RATE as usize * 2),
    )
    .unwrap();
    let sfz = dir.path().join("long.sfz");
    std::fs::write(
        &sfz,
        "<group> ampeg_release=3 ampeg_attack=0.2\n<region> sample=long.wav pitch_keycenter=60\n",
    )
    .unwrap();
    let release = ParamIdx(
        builtin_device("sampler.sfz")
            .unwrap()
            .param("release_s")
            .unwrap()
            .0
            .0,
    );
    let attack = ParamIdx(
        builtin_device("sampler.sfz")
            .unwrap()
            .param("attack_ms")
            .unwrap()
            .0
            .0,
    );
    let run = |values: Vec<(ParamIdx, f32)>| {
        let mut d = with_asset("sampler.sfz", &sfz);
        d.param_values = values;
        let mut k = instantiate_kernel(&d, RATE).unwrap();
        k.reset(RATE);
        // Note on at 0, off after 0.25 s; render 0.75 s.
        render(&mut *k, &[note_on(0), note_off(12_000)], 141)
    };
    let program = run(vec![]);
    let short = run(vec![(release, 0.01), (attack, 1.)]);
    // Interleaved stereo: frame f is at 2 f.
    let window = |x: &[f32], from: usize, to: usize| energy(&x[from * 2..to * 2]);
    // The program's 3 s release is still ringing 0.25 s after note off.
    assert!(window(&program, 24_000, 36_000) > 1.);
    assert!(window(&short, 24_000, 36_000) < 1e-6);
    // The program's 0.2 s attack is still rising over the first 10 ms; a
    // 1 ms override is not.
    assert!(window(&short, 0, 480) > window(&program, 0, 480) * 4.);
    // Negative values keep the program's envelope.
    let kept = run(vec![(release, -1.), (attack, -1.)]);
    assert!(
        kept.iter()
            .zip(&program)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
}
