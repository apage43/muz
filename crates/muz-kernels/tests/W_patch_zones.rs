#![allow(non_snake_case)]
//! A patch sample zone that selects no samples is its own typed error, for
//! patch devices and kit pads alike, never a zone that silently plays nothing.

use muz_kernels::*;
use muz_types::*;
use std::path::Path;

const RATE: u32 = 48_000;

fn instance(type_id: &str) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(7),
        path: "t.dev".into(),
        spec: builtin_device_spec(type_id).unwrap_or_else(|| DeviceSpec {
            type_id: type_id.into(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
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

fn zone(path: &Path, offset_s: f64, end_s: Option<f64>) -> SampleZoneSpec {
    SampleZoneSpec {
        path: path.to_str().unwrap().into(),
        offset_s,
        end_s,
        ..SampleZoneSpec::default()
    }
}

fn patch(zones: Vec<SampleZoneSpec>) -> DeviceInstanceSpec {
    let mut d = instance("patch.sampled");
    d.patch = Some(PatchProgram {
        state_f32_slots: 1,
        ops: vec![
            PatchOp::Const(1.),
            PatchOp::ZoneReader {
                state_slot: 0,
                first_zone: 0,
                zone_count: zones.len() as u32,
                channel: 0,
                speed: 0,
            },
        ],
        out_left: 1,
        out_right: 1,
        sample_zones: zones,
        ..PatchProgram::default()
    });
    d
}

#[test]
fn W_patch_empty_sample_zone_ranges_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("good.wav");
    // 480 frames: 10 ms.
    let tone: Vec<f32> = (0..480).map(|n| (n as f32 * 0.05).sin()).collect();
    write_wav_stereo(&good, RATE, &tone, &tone).unwrap();

    assert!(instantiate_kernel(&patch(vec![zone(&good, 0.002, Some(0.008))]), RATE).is_ok());
    for (offset_s, end_s) in [
        // Starts past the end of the file.
        (0.5, None),
        // Ends where it starts, or before.
        (0.004, Some(0.004)),
        (0.006, Some(0.002)),
        (f64::NAN, None),
        (0.0, Some(f64::NAN)),
    ] {
        let d = patch(vec![zone(&good, 0., None), zone(&good, offset_s, end_s)]);
        let err = instantiate_kernel(&d, RATE).err();
        assert!(
            matches!(&err, Some(KernelError::EmptyZone { pad: None, zone: 1, asset, .. }) if asset == &good),
            "{offset_s} {end_s:?}: {err:?}"
        );
        assert!(!err.unwrap().is_missing_external_asset());
    }

    let mut kit = instance("synth.kit");
    let pad = |note: u8, zone: SampleZoneSpec| KitVoiceSpec {
        name: format!("pad{note}"),
        midi_note: note,
        source: KitVoiceSource::Sample(Box::new(zone)),
        gain_db: 0.,
        pan_bias: 0.,
        choke_group: None,
    };
    kit.extra = Some(Box::new(DeviceExtraSpec {
        kit: Some(KitSpec {
            voices: vec![
                pad(36, zone(&good, 0., None)),
                pad(38, zone(&good, 1., None)),
            ],
        }),
        ..Default::default()
    }));
    let err = instantiate_kernel(&kit, RATE).err();
    assert!(
        matches!(
            &err,
            Some(KernelError::EmptyZone {
                pad: Some(1),
                zone: 0,
                ..
            })
        ),
        "{err:?}"
    );
}
