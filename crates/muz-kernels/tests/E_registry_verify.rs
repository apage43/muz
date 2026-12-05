#![allow(non_snake_case)]
//! Variations on the no-substitute-device rule: every way an asset or zone
//! can be absent, empty, unreadable or nested still comes back as a typed
//! `KernelError` naming the device, and valid assets still render.

use muz_kernels::*;
use muz_types::*;
use std::{io::ErrorKind, path::Path};

const RATE: u32 = 48_000;

fn instance(type_id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(3),
        path: "v.dev".into(),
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

fn with_asset(type_id: &str, asset: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        asset_path: Some(asset.into()),
        ..instance(type_id)
    }
}

fn zone(path: &str) -> SampleZoneSpec {
    SampleZoneSpec {
        path: path.into(),
        ..SampleZoneSpec::default()
    }
}

fn tone(frames: usize) -> Vec<f32> {
    (0..frames).map(|n| (n as f32 * 0.05).sin() * 0.5).collect()
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn kit(voices: Vec<KitVoiceSource>) -> DeviceInstanceSpec {
    let mut d = instance("synth.kit");
    d.extra = Some(Box::new(DeviceExtraSpec {
        kit: Some(KitSpec {
            voices: voices
                .into_iter()
                .enumerate()
                .map(|(i, source)| KitVoiceSpec {
                    name: format!("pad{i}"),
                    midi_note: 36 + i as u8,
                    source,
                    gain_db: 0.,
                    pan_bias: 0.,
                    choke_group: None,
                })
                .collect(),
        }),
        ..Default::default()
    }));
    d
}

#[test]
fn missing_sample_directory_is_a_missing_asset_load() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("not_installed");
    let err = instantiate_kernel(&with_asset("sampler.dir", s(&missing)), RATE)
        .err()
        .unwrap();
    assert_eq!(
        err,
        KernelError::AssetLoad {
            path: "v.dev".into(),
            type_id: "sampler.dir".into(),
            asset: missing,
            kind: ErrorKind::NotFound,
        }
    );
    assert!(err.is_missing_external_asset());
}

#[test]
fn corrupt_impulse_response_is_an_asset_error_not_a_unity_impulse() {
    let dir = tempfile::tempdir().unwrap();
    let corrupt = dir.path().join("hall.wav");
    std::fs::write(&corrupt, b"definitely not RIFF audio").unwrap();
    let err = instantiate_kernel(&with_asset("fx.convolution", s(&corrupt)), RATE)
        .err()
        .unwrap();
    assert!(
        matches!(&err, KernelError::AssetLoad { asset, .. } if asset == &corrupt),
        "{err:?}"
    );
    assert!(
        !err.is_missing_external_asset(),
        "a corrupt file is not a missing pack"
    );
}

#[test]
fn sfz_program_with_one_missing_region_sample_fails_whole() {
    let dir = tempfile::tempdir().unwrap();
    write_wav_stereo(&dir.path().join("a.wav"), RATE, &tone(480), &tone(480)).unwrap();
    let sfz = dir.path().join("partial.sfz");
    std::fs::write(
        &sfz,
        "<region> sample=a.wav key=60\n<region> sample=b_not_installed.wav key=62\n",
    )
    .unwrap();
    let err = instantiate_kernel(&with_asset("sampler.sfz", s(&sfz)), RATE)
        .err()
        .unwrap();
    let KernelError::SfzLoad { program, error, .. } = &err else {
        panic!("{err:?}");
    };
    let SfzLoadError::Sample(sample) = &**error else {
        panic!("{err:?}");
    };
    assert_eq!(program, &sfz);
    // The missing region sample is named, with the region that uses it.
    assert_eq!(sample.sample, dir.path().join("b_not_installed.wav"));
    assert_eq!(sample.kind, ErrorKind::NotFound);
    assert_eq!(sample.region_file.as_deref(), Some(sfz.as_path()));
    assert_eq!(sample.region_line, 2);
    assert!(err.is_missing_external_asset(), "{err:?}");
    assert!(err.to_string().contains("b_not_installed.wav"), "{err}");
}

#[test]
fn empty_asset_path_is_missing_asset_not_the_packs_root() {
    for type_id in [
        "sampler.sfz",
        "sampler.dir",
        "sampler.clean_strat",
        "fx.convolution",
    ] {
        for empty in ["", "  "] {
            let err = instantiate_kernel(&with_asset(type_id, empty), RATE)
                .err()
                .unwrap_or_else(|| panic!("{type_id} with asset {empty:?} instantiated"));
            assert_eq!(
                err,
                KernelError::MissingAsset {
                    path: "v.dev".into(),
                    type_id: type_id.into()
                },
                "{type_id} {empty:?}"
            );
        }
    }
}

#[test]
fn zone_without_a_path_is_its_own_error_naming_the_zone() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    write_wav_stereo(&good, RATE, &tone(480), &tone(480)).unwrap();

    let mut d = instance("sampler.zones");
    d.extra = Some(Box::new(DeviceExtraSpec {
        zones: vec![zone(s(&good)), zone(s(&good)), zone("")],
        ..Default::default()
    }));
    let err = instantiate_kernel(&d, RATE).err().unwrap();
    assert_eq!(
        err,
        KernelError::ZoneWithoutPath {
            path: "v.dev".into(),
            type_id: "sampler.zones".into(),
            pad: None,
            zone: 2,
        }
    );
    assert!(
        !err.is_missing_external_asset(),
        "an empty path is a piece error"
    );
    assert_eq!(err.device_path(), "v.dev");

    let mut patch = instance("patch.sampled");
    patch.patch = Some(PatchProgram {
        ops: vec![PatchOp::Const(0.)],
        sample_zones: vec![zone(" ")],
        ..PatchProgram::default()
    });
    assert!(matches!(
        instantiate_kernel(&patch, RATE),
        Err(KernelError::ZoneWithoutPath {
            pad: None,
            zone: 0,
            ..
        })
    ));

    let d = kit(vec![
        KitVoiceSource::Sample(Box::new(zone(s(&good)))),
        KitVoiceSource::Sample(Box::new(zone(""))),
    ]);
    assert!(matches!(
        instantiate_kernel(&d, RATE),
        Err(KernelError::ZoneWithoutPath {
            pad: Some(1),
            zone: 0,
            ..
        })
    ));
}

#[test]
fn malformed_patch_programs_are_invalid_patch_with_their_pad() {
    let bad = PatchProgram {
        // Register 0 reads itself: not a valid program.
        ops: vec![PatchOp::Add(0, 0)],
        ..PatchProgram::default()
    };
    let mut d = instance("patch.broken");
    d.patch = Some(bad.clone());
    assert!(matches!(
        instantiate_kernel(&d, RATE),
        Err(KernelError::InvalidPatch {
            pad: None,
            error: PatchError::InvalidProgram { op: Some(0) },
            ..
        })
    ));

    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    write_wav_stereo(&good, RATE, &tone(480), &tone(480)).unwrap();
    let d = kit(vec![
        KitVoiceSource::Sample(Box::new(zone(s(&good)))),
        KitVoiceSource::Sample(Box::new(zone(s(&good)))),
        KitVoiceSource::Patch(Box::new(bad)),
    ]);
    let err = instantiate_kernel(&d, RATE).err().unwrap();
    assert!(
        matches!(&err, KernelError::InvalidPatch { pad: Some(2), path, type_id, .. } if path == "v.dev" && type_id == "synth.kit"),
        "{err:?}"
    );
}

#[test]
fn nested_rack_errors_name_the_innermost_device() {
    let rack = |devices: Vec<DeviceInstanceSpec>, path: &str| DeviceInstanceSpec {
        path: path.into(),
        extra: Some(Box::new(DeviceExtraSpec {
            rack: Some(RackSpec {
                branches: vec![RackBranchSpec {
                    devices,
                    ..Default::default()
                }],
                modulations: vec![],
            }),
            ..Default::default()
        })),
        ..instance("fx.rack")
    };
    let inner_missing = DeviceInstanceSpec {
        path: "v.dev.b0.r.b0.conv".into(),
        ..with_asset("fx.convolution", "/nonexistent/ir/not_installed.wav")
    };
    let outer = rack(
        vec![instance("fx.gain"), rack(vec![inner_missing], "v.dev.b0.r")],
        "v.dev",
    );
    let err = instantiate_kernel(&outer, RATE).err().unwrap();
    assert_eq!(err.device_path(), "v.dev.b0.r.b0.conv");
    assert!(err.is_missing_external_asset(), "{err:?}");
}

#[test]
fn clean_strat_with_a_readable_asset_plays_the_program() {
    let dir = tempfile::tempdir().unwrap();
    write_wav_stereo(&dir.path().join("c4.wav"), RATE, &tone(9600), &tone(9600)).unwrap();
    let sfz = dir.path().join("strat.sfz");
    std::fs::write(&sfz, "<region> sample=c4.wav pitch_keycenter=60\n").unwrap();
    let mut k = instantiate_kernel(&with_asset("sampler.clean_strat", s(&sfz)), RATE).unwrap();
    k.reset(RATE);
    let mut l = vec![0.; 256];
    let mut r = vec![0.; 256];
    let silent = vec![0.; 256];
    k.process(
        TransportSlice {
            start_frame: 0,
            frames: 256,
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
        },
        &[GestureEvent {
            sample_offset: 0,
            kind: GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                pitch_midi: 60.,
                velocity: 1.,
            },
        }],
        &mut muz_rt::AudioBlock {
            inputs: &[&silent, &silent],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames: 256,
            sample_rate: RATE,
        },
    );
    assert!(
        l.iter().any(|v| v.abs() > 1e-4),
        "the SFZ program did not sound"
    );
}
