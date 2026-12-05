#![allow(non_snake_case)]
//! Kernels read their parameters through the catalogue's named index constants, and every
//! catalogue parameter a kernel is given changes what it renders. A kernel that read a slot by
//! position after the catalogue changed would leave some parameter unread (or read past the
//! end of its parameter slice, which panics): both fail here.

use muz_kernels::*;
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{devices::BUILTIN_DEVICES, *};
use std::path::Path;

const RATE: u32 = 48_000;
const BLOCK: usize = 256;
const FRAMES: usize = 19_200;

fn instance(type_id: &str, params: &[(usize, f32)]) -> DeviceInstanceSpec {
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
fn write_tone(path: &Path, seconds: f32, decay: f32) {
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
fn device_instance(dir: &Path, type_id: &str, params: &[(usize, f32)]) -> DeviceInstanceSpec {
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

/// Parameters that act only in a mode another parameter selects: the base values that select it.
fn context(type_id: &str, param: &str) -> Vec<(&'static str, f32)> {
    match (type_id, param) {
        ("fx.comp", "upward_threshold_db" | "upward_ratio" | "max_up_db") => {
            vec![("upward", 1.), ("upward_threshold_db", -10.)]
        }
        ("fx.stutter", p) if p != "active" => vec![("slice_s", 0.05)],
        ("fx.reverb", "early_ms") => vec![("early", 0.5)],
        ("fx.morph_filter", "stereo_offset") => vec![("preset", 0.), ("morph", 0.5)],
        ("fx.stereo", "mono_below_hz") => vec![("width", 2.)],
        ("fx.envelope_filter", "attack_ms" | "release_ms") => vec![("sensitivity", 4.)],
        ("synth.bowed_string", "ensemble_spread" | "ensemble_detune" | "ensemble_timing_ms") => {
            vec![("ensemble_size", 4.)]
        }
        ("synth.bowed_string", "seed") => vec![("ensemble_size", 4.)],
        // A zero-depth vibrato has no rate to hear.
        ("sampler.clean_strat", "vibrato_hz") => vec![("vibrato_semitones", 0.5)],
        // The hall tail is muted by default.
        ("fx.stage", "rt60_s") => vec![("hall_mix", 0.5)],
        // Repeats after the first need a delay shorter than half the render.
        ("fx.delay", "feedback" | "ping_pong" | "damping") => vec![("time_s", 0.05)],
        // A 0 dB bell is transparent whatever its frequency, width or shape.
        ("fx.eq", "frequency_hz" | "q" | "mode") => vec![("gain_db", 9.)],
        // An unshifted signal is passed dry.
        ("fx.pitch_shift", "window_ms" | "mix") => vec![("semitones", 5.)],
        // 0 dB of attack and sustain gain is transparent.
        ("fx.transient", "fast_ms" | "slow_ms" | "mix") => {
            vec![("attack", 12.), ("sustain", -12.)]
        }
        // Hold, release and ratio act once the loud burst gives way to the -6 dB one.
        ("fx.gate", "ratio" | "hold_ms" | "release_ms") => vec![("threshold_db", -3.)],
        _ => vec![],
    }
}

/// Events beyond the note pattern a parameter needs before it is heard.
fn events(type_id: &str, param: &str) -> Vec<GestureEvent> {
    let at = |frame, kind| GestureEvent {
        sample_offset: frame,
        kind,
    };
    match (type_id, param) {
        // A stutter holds the slice before it was switched on, so switch it on mid-render.
        ("fx.stutter", p) if p != "active" => vec![at(
            6_000,
            GestureKind::ParamSet {
                param: ParamIdx(muz_types::devices::param::fx_stutter::ACTIVE as u16),
                value: 1.,
            },
        )],
        // `glide_ms` times a glide that does not give its own length.
        ("synth.bowed_string", "glide_ms") => vec![at(
            3_000,
            GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(100),
                target_pitch_midi: 65.,
                glide_frames: 0,
                velocity: 0.8,
            },
        )],
        _ => vec![],
    }
}

/// A value inside the parameter's range, well away from its default.
fn alternative(type_id: &str, p: &muz_types::devices::BuiltinParam) -> f32 {
    let d = p.default_value;
    match (type_id, p.id) {
        // 2x and 3x share one oversampling stage.
        ("fx.drive", "oversample") => return 4.,
        // The rotor spins up at 7 Hz/s, so a faster target is heard only after the render.
        ("fx.rotary", "speed_hz") => return 1.,
        _ => {}
    }
    match p.scale {
        ParamScale::Linear { min, max } => {
            if d - min < max - d {
                min + 0.7 * (max - min)
            } else {
                min + 0.2 * (max - min)
            }
        }
        ParamScale::LogHz { min_hz, max_hz } => {
            if d * 3. <= max_hz {
                d * 3.
            } else {
                (d / 3.).max(min_hz)
            }
        }
        ParamScale::Decibel { min_db, max_db } => {
            if d + 12. <= max_db {
                d + 12.
            } else {
                (d - 12.).max(min_db)
            }
        }
        ParamScale::Stepped { steps } => ((d.round() as u16 + 1) % steps.max(2)) as f32,
        ParamScale::Boolean => 1. - d.round(),
    }
}

fn input(frame: usize, ch: usize) -> f32 {
    let t = frame as f32 / RATE as f32;
    // Bursts of rising and falling level, different on each side, so dynamics, width and
    // pan have something to act on; the second burst clips a -1 dB ceiling.
    let env = match frame * 4 / FRAMES {
        0 => 0.05,
        1 => 1.2,
        2 => 0.3,
        _ => 0.,
    };
    let w = std::f32::consts::TAU * t;
    env * ((220. * w).sin() + 0.4 * (1750. * w + ch as f32).sin() + 0.2 * (61. * w).sin())
        * if ch == 0 { 1. } else { 0.6 }
}

fn note(at: u32, on: bool, slot: u16, pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: at,
        kind: if on {
            GestureKind::NoteOn {
                voice_slot: slot,
                voicing_id: DefId(u64::from(slot) + 1),
                tone_id: DefId(u64::from(slot) + 100),
                pitch_midi: pitch,
                velocity: 0.8,
            }
        } else {
            GestureKind::NoteOff {
                voice_slot: slot,
                tone_id: DefId(u64::from(slot) + 100),
                release_velocity: 0.,
            }
        },
    }
}

fn render(k: &mut dyn AudioKernel, instrument: bool, extra: &[GestureEvent]) -> Vec<f32> {
    let mut events = if instrument {
        vec![
            note(0, true, 0, 60.),
            note(6_000, true, 1, 64.),
            note(9_600, false, 0, 60.),
            note(12_000, false, 1, 64.),
            note(12_800, true, 2, 67.),
            note(16_000, false, 2, 67.),
        ]
    } else {
        vec![]
    };
    events.extend_from_slice(extra);
    events.sort_by_key(|e| e.sample_offset);
    k.reset(RATE);
    let mut out = Vec::with_capacity(FRAMES * 2);
    for b in 0..FRAMES / BLOCK {
        let x: [Vec<f32>; 2] =
            std::array::from_fn(|ch| (0..BLOCK).map(|i| input(b * BLOCK + i, ch)).collect());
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
        let inputs: [&[f32]; 2] = [&x[0], &x[1]];
        k.process(
            TransportSlice {
                start_frame: (b * BLOCK) as u64,
                frames: BLOCK as u32,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
            },
            &ev,
            &mut AudioBlock {
                inputs: if instrument { &[] } else { &inputs },
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: BLOCK,
                sample_rate: RATE,
            },
        );
        out.extend(l.iter().zip(&r).flat_map(|(&a, &b)| [a, b]));
    }
    out
}

#[test]
fn W_kernels_every_catalogue_parameter_reaches_its_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let mut unread = Vec::new();
    for device in BUILTIN_DEVICES {
        let instrument = device.audio_in_channels() == 0;
        for (index, param) in device.params.iter().enumerate() {
            let slot = |id: &str| device.params.iter().position(|p| p.id == id).unwrap();
            let base: Vec<(usize, f32)> = context(device.type_id, param.id)
                .into_iter()
                .map(|(id, v)| (slot(id), v))
                .collect();
            let mut changed = base.clone();
            changed.retain(|&(i, _)| i != index);
            changed.push((index, alternative(device.type_id, param)));
            let extra = events(device.type_id, param.id);
            let play = |params: &[(usize, f32)]| {
                let spec = device_instance(dir.path(), device.type_id, params);
                let mut k = instantiate_kernel(&spec, RATE)
                    .unwrap_or_else(|e| panic!("{}: {e}", device.type_id));
                render(k.as_mut(), instrument, &extra)
            };
            let a = play(&base);
            let b = play(&changed);
            assert!(
                a.iter().chain(&b).all(|v| v.is_finite()),
                "{}.{}: non-finite output",
                device.type_id,
                param.id
            );
            let diff = a
                .iter()
                .zip(&b)
                .map(|(x, y)| (x - y).abs())
                .fold(0., f32::max);
            if diff <= 1e-6 {
                unread.push(format!(
                    "{}.{} (slot {index}, {} -> {})",
                    device.type_id,
                    param.id,
                    param.default_value,
                    alternative(device.type_id, param)
                ));
            }
        }
    }
    assert!(
        unread.is_empty(),
        "catalogue parameters with no effect on their kernel:\n  {}",
        unread.join("\n  ")
    );
}

/// The kernels read no parameter slot by a literal position.
#[test]
fn W_kernels_kernels_read_parameters_by_catalogue_name() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let positional = |line: &str| {
        let b = line.as_bytes();
        ["p[", "params[", "params.get(", "p.get("]
            .iter()
            .any(|needle| {
                line.match_indices(needle).any(|(at, _)| {
                    let before = at.checked_sub(1).map(|i| b[i]);
                    let word_start =
                        before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == b'_'));
                    let after = b.get(at + needle.len());
                    word_start && after.is_some_and(u8::is_ascii_digit)
                })
            })
    };
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&src).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        // Patch programs index their own register and slot tables, not the catalogue.
        if !name.ends_with(".rs") || name.starts_with("patch_") || name.contains("tests") {
            continue;
        }
        for (n, line) in std::fs::read_to_string(&path).unwrap().lines().enumerate() {
            if positional(line) {
                found.push(format!("{name}:{}: {}", n + 1, line.trim()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "positional parameter reads:\n  {}",
        found.join("\n  ")
    );
}

/// One kernel reads `synth.studio`'s constants for three devices, the filter kernel reads
/// `fx.lp`'s for three, and the SFZ kernel reads `sampler.sfz`'s `gain_db` slot for every
/// layout: those layouts must agree.
#[test]
fn W_kernels_devices_sharing_a_kernel_share_its_parameter_layout() {
    use muz_types::devices::param::*;
    assert_eq!(sampler_clean_strat::IDS, synth_studio::IDS);
    assert_eq!(vocal_synth::IDS, synth_studio::IDS);
    assert_eq!(fx_hp::IDS, fx_lp::IDS);
    assert_eq!(fx_bp::IDS, fx_lp::IDS);
    assert_eq!(sampler_dir::IDS[sampler_dir::GAIN_DB], "gain_db");
    assert_eq!(sampler_sfz::GAIN_DB, sampler_dir::GAIN_DB);
}
