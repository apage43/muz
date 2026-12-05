//! Built-in device instances with the assets they need, shared by the `W_kernels` tests.
#![allow(dead_code)]

use muz_kernels::*;
use muz_types::*;
use std::path::Path;

pub const RATE: u32 = 48_000;

pub fn instance(type_id: &str, params: &[(usize, f32)]) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(3),
        path: "w.dev".into(),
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
    }
}

/// A one-second tone with harmonics, so filters and envelopes have something to act on.
pub fn write_tone(path: &Path, seconds: f32, decay: f32) {
    let n = (RATE as f32 * seconds) as usize;
    let x: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let w = std::f32::consts::TAU * 261.63 * t;
            0.4 * (-decay * t).exp() * (w.sin() + 0.5 * (3. * w).sin() + 0.3 * (7. * w).sin())
        })
        .collect();
    write_wav_stereo(path, RATE, &x, &x).unwrap();
}

/// Everything a device needs before it makes sound, plus base parameter values that put it in
/// the mode where the parameter under test acts.
pub fn device_instance(dir: &Path, type_id: &str, params: &[(usize, f32)]) -> DeviceInstanceSpec {
    use muz_types::devices::param::*;
    let tone = dir.join("tone_c4.wav");
    if !tone.exists() {
        write_tone(&tone, 1., 1.5);
        let ir = dir.join("ir.wav");
        write_tone(&ir, 0.05, 80.);
        std::fs::create_dir_all(dir.join("samples")).unwrap();
        std::fs::copy(&tone, dir.join("samples").join("tone_c4.wav")).unwrap();
        std::fs::write(
            dir.join("p.sfz"),
            "<region> sample=tone_c4.wav pitch_keycenter=60 ampeg_release=0.05\n",
        )
        .unwrap();
    }
    let asset = |name: &str| Some(dir.join(name).to_str().unwrap().to_string());
    let zone = || SampleZoneSpec {
        path: tone.to_str().unwrap().into(),
        root_midi: 60.,
        ..SampleZoneSpec::default()
    };
    let mut i = instance(type_id, params);
    match type_id {
        sampler_sfz::TYPE_ID => i.asset_path = asset("p.sfz"),
        sampler_dir::TYPE_ID => i.asset_path = asset("samples"),
        fx_convolution::TYPE_ID => i.asset_path = asset("ir.wav"),
        sampler_zones::TYPE_ID => {
            i.extra = Some(Box::new(DeviceExtraSpec {
                zones: vec![zone()],
                ..DeviceExtraSpec::default()
            }))
        }
        synth_kit::TYPE_ID => {
            i.extra = Some(Box::new(DeviceExtraSpec {
                kit: Some(KitSpec {
                    voices: vec![KitVoiceSpec {
                        name: "pad".into(),
                        midi_note: 60,
                        source: KitVoiceSource::Sample(Box::new(zone())),
                        gain_db: 0.,
                        pan_bias: 0.,
                        choke_group: None,
                    }],
                }),
                ..DeviceExtraSpec::default()
            }))
        }
        fx_rack::TYPE_ID => {
            // One branch of a low-pass filter, so the rack's wet path differs from its input.
            i.extra = Some(Box::new(DeviceExtraSpec {
                rack: Some(RackSpec {
                    branches: vec![RackBranchSpec {
                        devices: vec![instance(fx_lp::TYPE_ID, &[(fx_lp::CUTOFF_HZ, 300.)])],
                        gain_db: 0.,
                        pan: 0.,
                    }],
                    modulations: vec![],
                }),
                ..DeviceExtraSpec::default()
            }))
        }
        _ => {}
    }
    i
}
