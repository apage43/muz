use crate::{
    fx::{Eq, PolarityGain, StereoDelay, make_unit},
    processor::{Dsp, Processor, db_gain},
    *,
};
use muz_types::*;
use std::{io, path::Path};

const IDS: [&str; 42] = [
    "synth.studio",
    "synth.drums",
    "sampler.clean_strat",
    "vocal.synth",
    "fx.gain",
    "fx.hp",
    "fx.lp",
    "fx.bp",
    "fx.comp",
    "fx.amp_crunch",
    "bus.stereo",
    "sampler.sfz",
    "sampler.dir",
    "synth.waveguide",
    "synth.bowed_string",
    "fx.convolution",
    "fx.reverb",
    "fx.stage",
    "fx.delay",
    "fx.eq",
    "fx.rack",
    "synth.kit",
    "sampler.zones",
    "fx.limiter",
    "fx.chorus",
    "fx.allpass",
    "fx.pitch_shift",
    "fx.sympathetic",
    "fx.granular",
    "fx.stereo",
    "fx.drive",
    "fx.tape",
    "fx.spring",
    "fx.rotary",
    "fx.envelope_filter",
    "fx.bitcrusher",
    "fx.dynamic_eq",
    "fx.transient",
    "fx.morph_filter",
    "fx.freq_shift",
    "fx.stutter",
    "fx.gate",
];
fn linear(min: f32, max: f32) -> ParamScale {
    ParamScale::Linear { min, max }
}
const DB: ParamScale = ParamScale::Decibel {
    min_db: -96.,
    max_db: 24.,
};
const HZ: ParamScale = ParamScale::LogHz {
    min_hz: 20.,
    max_hz: 20000.,
};
const MIX: ParamScale = ParamScale::Linear { min: 0., max: 1. };
const PAN: ParamScale = ParamScale::Linear { min: -1., max: 1. };
const TOGGLE: ParamScale = ParamScale::Boolean;
fn stepped(steps: u16) -> ParamScale {
    ParamScale::Stepped { steps }
}
fn device(id: &str) -> DeviceSpec {
    let category = match id {
        "vocal.synth" => DeviceCategory::VocalSynth,
        "bus.stereo" => DeviceCategory::BusFx,
        "synth.studio"
        | "synth.drums"
        | "sampler.clean_strat"
        | "sampler.sfz"
        | "sampler.dir"
        | "synth.waveguide"
        | "synth.bowed_string"
        | "synth.kit"
        | "sampler.zones" => DeviceCategory::Instrument,
        _ => DeviceCategory::InsertFx,
    };
    let params: Vec<(&str, f32, ParamScale)> = match id {
        "synth.studio" | "sampler.clean_strat" | "vocal.synth" => {
            let mut p = vec![
                ("gain_db", -12., DB),
                ("cutoff_hz", 3200., HZ),
                ("resonance", 0.707, linear(0.1, 30.)),
                ("waveform", 0., ParamScale::Stepped { steps: 5 }),
                ("attack_s", 0.006, linear(0., 10.)),
                ("decay_s", 0.12, linear(0., 10.)),
                ("sustain", 0.65, linear(0., 1.)),
                ("release_s", 0.18, linear(0., 20.)),
                ("drive", 1., linear(0., 32.)),
                ("filter_mode", 0., ParamScale::Stepped { steps: 3 }),
                ("vibrato_hz", 5., linear(0., 30.)),
                ("vibrato_semitones", 0.06, linear(0., 2.)),
            ];
            match id {
                "sampler.clean_strat" => {
                    p[3].1 = 3.;
                    p[4].1 = 0.001;
                    p[5].1 = 0.32;
                    p[6].1 = 0.03;
                    p[11].1 = 0.;
                }
                "vocal.synth" => {
                    p[1].1 = 750.;
                    p[2].1 = 4.;
                    p[3].1 = 4.;
                    p[9].1 = 2.;
                }
                _ => {}
            }
            p
        }
        "synth.drums" => vec![("gain_db", -6.0, DB)],
        "fx.gain" => vec![("gain_db", 0.0, DB), ("invert", 0.0, TOGGLE)],
        "fx.hp" => vec![("cutoff_hz", 1200.0, HZ), ("q", 0.707, linear(0.1, 30.0))],
        "fx.lp" => vec![("cutoff_hz", 1200.0, HZ), ("q", 0.707, linear(0.1, 30.0))],
        "fx.bp" => vec![("cutoff_hz", 1200.0, HZ), ("q", 0.707, linear(0.1, 30.0))],
        "fx.comp" => vec![
            ("threshold_db", -18.0, DB),
            ("ratio", 4.0, linear(1.0, 40.0)),
            ("attack_ms", 5.0, linear(0.01, 500.0)),
            ("release_ms", 80.0, linear(0.01, 5000.0)),
            ("makeup_db", 0.0, DB),
            ("upward", 0.0, TOGGLE),
            ("upward_threshold_db", -36.0, DB),
            ("upward_ratio", 4.0, linear(1.0, 20.0)),
            ("knee_db", 0.0, linear(0.0, 24.0)),
            ("mix", 1.0, MIX),
            ("max_up_db", 18.0, linear(0.0, 36.0)),
        ],
        "fx.amp_crunch" => vec![
            ("drive", 3.0, linear(0.0, 32.0)),
            ("tone_hz", 4500.0, HZ),
            ("output_db", -6.0, DB),
        ],
        "bus.stereo" => vec![("gain_db", 0.0, DB), ("pan", 0.0, PAN)],
        "sampler.sfz" => vec![("gain_db", 0.0, DB), ("pan", 0.0, PAN)],
        "sampler.dir" => vec![("gain_db", 0.0, DB)],
        "synth.waveguide" => vec![
            ("gain_db", -12.0, DB),
            ("feedback", 0.995, MIX),
            ("damping", 0.18, MIX),
            ("excitation", 0.0, stepped(3)),
        ],
        "synth.bowed_string" => vec![
            ("gain_db", 0.0, DB),
            ("family", 0.0, stepped(4)),
            ("articulation", 0.0, stepped(6)),
            ("bow_force", 1.0, linear(0.0, 2.0)),
            ("bow_speed", 1.0, linear(0.0, 2.0)),
            ("bow_pos", 0.125, linear(0.04, 0.28)),
            ("rosin", 0.28, MIX),
            ("brightness", 4800.0, HZ),
            ("vibrato_depth", 0.45, linear(0.0, 1.2)),
            ("vibrato_rate", 5.4, linear(2.0, 9.0)),
            ("mute", 0.0, MIX),
            ("ensemble_size", 1.0, linear(1.0, 16.0)),
            ("ensemble_spread", 0.55, MIX),
            ("ensemble_detune", 6.5, linear(0.0, 30.0)),
            ("ensemble_timing_ms", 12.0, linear(0.0, 50.0)),
            ("body_mix", 0.85, MIX),
            ("seed", 1.0, linear(0.0, 10000.0)),
            ("glide_ms", 55.0, linear(0.0, 500.0)),
        ],
        "fx.convolution" => vec![("mix", 1.0, MIX), ("gain_db", 0.0, DB)],
        "fx.reverb" => vec![
            ("feedback", 0.82, MIX),
            ("damping", 0.35, MIX),
            ("mix", 0.18, MIX),
            ("size", 1.0, linear(0.25, 2.5)),
            ("pre_delay_ms", 0.0, linear(0.0, 500.0)),
            ("early", 0.0, MIX),
            ("early_ms", 40.0, linear(1.0, 100.0)),
        ],
        "fx.stage" => vec![
            ("stage_x", 0.0, PAN),
            ("stage_y", 0.30, MIX),
            ("room_size", 1.0, linear(0.5, 2.0)),
            ("spot_mix", 0.42, MIX),
            ("tree_mix", 0.62, MIX),
            ("outrigger_mix", 0.38, MIX),
            ("early_mix", 0.36, MIX),
            ("hall_mix", 0.0, MIX),
            ("rt60_s", 2.2, linear(0.4, 6.0)),
            ("damping", 0.45, MIX),
            ("width", 1.0, linear(0.0, 1.5)),
            ("gain_db", 0.0, DB),
        ],
        "fx.delay" => vec![
            ("time_s", 0.25, linear(0.0, 2.0)),
            ("feedback", 0.35, PAN),
            ("mix", 0.3, MIX),
            ("ping_pong", 0.0, TOGGLE),
            ("damping", 0.0, MIX),
        ],
        "fx.eq" => vec![
            ("frequency_hz", 1000.0, HZ),
            ("q", 0.707, linear(0.1, 32.0)),
            ("gain_db", 0.0, DB),
            ("mode", 0.0, stepped(4)),
        ],
        "fx.rack" => vec![("mix", 1.0, MIX), ("gain_db", 0.0, DB)],
        "sampler.zones" => vec![
            ("gain_db", 0.0, DB),
            ("pan", 0.0, PAN),
            ("release_s", 0.035, linear(0.0, 20.0)),
            ("velocity_track", 1.0, linear(0.0, 2.0)),
            ("attack_ms", 2.0, linear(0.0, 500.0)),
        ],
        "synth.kit" => vec![("gain_db", 0.0, DB), ("pan", 0.0, PAN)],
        "fx.limiter" => vec![
            ("ceiling_db", -1.0, DB),
            ("release_ms", 60.0, linear(1.0, 2000.0)),
            ("lookahead_ms", 2.0, linear(0.0, 20.0)),
            ("gain_db", 0.0, DB),
        ],
        "fx.chorus" => vec![
            ("rate_hz", 0.4, linear(0.01, 20.0)),
            ("depth_ms", 5.0, linear(0.0, 40.0)),
            ("delay_ms", 18.0, linear(0.0, 60.0)),
            ("feedback", 0.0, linear(-0.95, 0.95)),
            ("voices", 1.0, stepped(8)),
            ("spread", 0.5, MIX),
            ("mix", 0.3, MIX),
        ],
        "fx.allpass" => vec![
            ("frequency_hz", 800.0, HZ),
            ("stages", 4.0, linear(1.0, 32.0)),
            ("feedback", 0.5, linear(-0.98, 0.98)),
            ("mix", 0.5, MIX),
            ("pinch", 0.0, linear(-4.0, 4.0)),
        ],
        "fx.pitch_shift" => vec![
            ("semitones", 0.0, linear(-24.0, 24.0)),
            ("cents", 0.0, linear(-100.0, 100.0)),
            ("window_ms", 40.0, linear(5.0, 200.0)),
            ("mix", 1.0, MIX),
        ],
        "fx.sympathetic" => vec![
            ("decay_s", 1.5, linear(0.05, 12.0)),
            ("damping", 0.35, MIX),
            ("mix", 0.25, MIX),
            ("gain_db", 0.0, DB),
        ],
        "fx.granular" => vec![
            ("grain_ms", 80.0, linear(5.0, 500.0)),
            ("density", 12.0, linear(1.0, 64.0)),
            ("pitch_st", 0.0, linear(-24.0, 24.0)),
            ("spray", 0.25, MIX),
            ("freeze", 0.0, TOGGLE),
            ("mix", 0.5, MIX),
        ],
        "fx.stereo" => vec![
            ("width", 1.0, linear(0.0, 2.0)),
            ("haas_ms", 0.0, linear(0.0, 30.0)),
            ("mono_below_hz", 0.0, linear(0.0, 500.0)),
            ("pan", 0.0, PAN),
        ],
        "fx.drive" => vec![
            ("drive", 3.0, linear(0.0, 36.0)),
            ("mode", 0.0, stepped(4)),
            ("tone_hz", 6000.0, HZ),
            ("asymmetry", 0.0, PAN),
            ("mix", 1.0, MIX),
            ("output_db", 0.0, DB),
            ("oversample", 2.0, linear(1.0, 4.0)),
        ],
        "fx.tape" => vec![
            ("drive", 0.35, MIX),
            ("wow_hz", 0.6, linear(0.05, 4.0)),
            ("wow_depth", 0.15, MIX),
            ("flutter_hz", 6.0, linear(2.0, 20.0)),
            ("flutter_depth", 0.08, MIX),
            ("hiss_db", -60.0, DB),
            ("tone_hz", 12000.0, HZ),
            ("mix", 1.0, MIX),
        ],
        "fx.spring" => vec![
            ("decay", 0.65, MIX),
            ("boing", 0.3, MIX),
            ("damping", 0.4, MIX),
            ("mix", 0.25, MIX),
        ],
        "fx.rotary" => vec![
            ("speed_hz", 6.0, linear(0.1, 15.0)),
            ("horn_depth", 0.7, MIX),
            ("drum_depth", 0.5, MIX),
            ("drive", 0.2, MIX),
            ("mix", 1.0, MIX),
        ],
        "fx.envelope_filter" => vec![
            ("base_hz", 300.0, HZ),
            ("range_hz", 2400.0, linear(0.0, 16000.0)),
            ("q", 2.5, linear(0.2, 20.0)),
            ("attack_ms", 8.0, linear(0.5, 250.0)),
            ("release_ms", 120.0, linear(5.0, 2000.0)),
            ("sensitivity", 0.7, linear(0.0, 4.0)),
            ("mode", 0.0, stepped(3)),
            ("mix", 1.0, MIX),
        ],
        "fx.bitcrusher" => vec![
            ("bits", 12.0, linear(1.0, 24.0)),
            ("downsample", 1.0, linear(1.0, 64.0)),
            ("mix", 1.0, MIX),
        ],
        "fx.dynamic_eq" => vec![
            ("frequency_hz", 1000.0, HZ),
            ("q", 1.5, linear(0.1, 24.0)),
            ("threshold_db", -18.0, DB),
            ("ratio", 3.0, linear(1.0, 20.0)),
            ("max_cut_db", -6.0, linear(-24.0, 24.0)),
            ("attack_ms", 10.0, linear(0.5, 250.0)),
            ("release_ms", 100.0, linear(5.0, 2000.0)),
            ("mode", 0.0, stepped(3)),
        ],
        "fx.transient" => vec![
            (
                "attack",
                0.0,
                ParamScale::Decibel {
                    min_db: -36.0,
                    max_db: 36.0,
                },
            ),
            (
                "sustain",
                0.0,
                ParamScale::Decibel {
                    min_db: -36.0,
                    max_db: 36.0,
                },
            ),
            ("fast_ms", 4.0, linear(0.5, 50.0)),
            ("slow_ms", 120.0, linear(10.0, 300.0)),
            ("mix", 1.0, MIX),
        ],
        "fx.morph_filter" => vec![
            ("cutoff_hz", 1200.0, HZ),
            ("q", 1.2, linear(0.2, 20.0)),
            ("morph", 0.0, MIX),
            ("drive", 0.0, linear(0.0, 32.0)),
            ("mix", 1.0, MIX),
            ("preset", 6.0, stepped(7)),
            ("stereo_offset", 0.0, linear(-0.5, 0.5)),
        ],
        "fx.freq_shift" => vec![
            ("shift_hz", 0.0, linear(-2000.0, 2000.0)),
            ("stereo_offset_hz", 0.0, linear(-500.0, 500.0)),
            ("feedback", 0.0, linear(-0.95, 0.95)),
            ("mix", 1.0, MIX),
        ],
        "fx.stutter" => vec![
            ("active", 0.0, TOGGLE),
            ("slice_s", 0.125, linear(0.01, 2.0)),
            ("rate", 1.0, linear(-2.0, 4.0)),
            ("reverse", 0.0, TOGGLE),
            ("tape_stop", 0.0, MIX),
            ("feedback", 0.0, linear(0.0, 0.95)),
            ("mix", 1.0, MIX),
        ],
        "fx.gate" => vec![
            ("threshold_db", -40.0, DB),
            ("ratio", 10.0, linear(1.0, 40.0)),
            ("attack_ms", 2.0, linear(0.1, 100.0)),
            ("hold_ms", 20.0, linear(0.0, 500.0)),
            ("release_ms", 80.0, linear(5.0, 2000.0)),
            ("range_db", -80.0, DB),
        ],
        _ => vec![("gain_db", 0., DB)],
    };
    DeviceSpec {
        type_id: id.into(),
        category,
        audio_in_channels: if matches!(
            category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        ) {
            0
        } else {
            2
        },
        audio_out_channels: 2,
        sidechain_in_channels: if matches!(id, "fx.comp" | "fx.dynamic_eq") {
            2
        } else {
            0
        },
        supports_exact_checkpoint: true,
        params: params
            .into_iter()
            .enumerate()
            .map(|(i, (name, v, scale))| ParamSpec {
                index: ParamIdx(i as u16),
                id: name.into(),
                label: name.into(),
                scale,
                default_value: v,
                automatable: !(id == "fx.drive" && name == "oversample"),
                per_voice: false,
            })
            .collect(),
    }
}
pub fn builtin_device_specs() -> Vec<DeviceSpec> {
    IDS.into_iter().map(device).collect()
}
fn configured<D: Dsp + 'static>(
    mut kernel: Processor<D>,
    instance: &DeviceInstanceSpec,
) -> Box<dyn AudioKernel> {
    let defaults = device(&instance.spec.type_id);
    for p in &defaults.params {
        kernel.configure(p.index, p.default_value);
    }
    for &(idx, value) in &instance.param_values {
        if defaults.params.iter().any(|p| p.index == idx) {
            kernel.configure(idx, value);
        }
    }
    Box::new(kernel)
}
fn setup<U: engine::Unit + 'static>(
    mut k: engine::Engine<U>,
    instance: &DeviceInstanceSpec,
) -> Box<dyn AudioKernel> {
    for p in &instance.spec.params {
        k.configure(p.index, p.default_value);
    }
    for &(idx, value) in &instance.param_values {
        k.configure(idx, value);
    }
    Box::new(k)
}
fn values(instance: &DeviceInstanceSpec) -> Vec<f32> {
    let mut params: Vec<_> = device(&instance.spec.type_id)
        .params
        .iter()
        .map(|p| p.default_value)
        .collect();
    for &(idx, value) in &instance.param_values {
        if let Some(p) = params.get_mut(idx.0 as usize)
            && value.is_finite()
        {
            *p = value;
        }
    }
    params
}
pub fn instantiate_kernel(instance: &DeviceInstanceSpec, sample_rate: u32) -> Box<dyn AudioKernel> {
    let id = instance.node_id;
    if let Some(p) = &instance.patch
        && let Ok(mut k) =
            PatchJitKernel::with_voice_mode(id, sample_rate, p.clone(), instance.voice_mode.clone())
    {
        for p in &instance.spec.params {
            k.configure(p.index, p.default_value);
        }
        for &(idx, value) in &instance.param_values {
            k.configure(idx, value);
        }
        return Box::new(k);
    }
    let extra = instance.extra.as_deref();
    let asset = instance
        .asset_path
        .as_deref()
        .map(|path| samples::resolve(Path::new(path)));
    match instance.spec.type_id.as_str() {
        "sampler.sfz" | "sampler.dir" | "sampler.clean_strat"
            if asset.is_some() || instance.spec.type_id != "sampler.clean_strat" =>
        {
            if let Some(path) = asset
                && let Ok(k) = SfzKernel::from_path_with_voice_mode(
                    id,
                    sample_rate,
                    &path,
                    extra.and_then(|e| e.sfz_options.as_ref()),
                    instance.voice_mode.clone(),
                )
            {
                return setup(k, instance);
            }
            let mut k = StudioSynthKernel::new(id, sample_rate);
            for p in device("sampler.clean_strat").params {
                k.configure(p.index, p.default_value);
            }
            for &(idx, val) in &instance.param_values {
                k.configure(idx, val);
            }
            Box::new(k)
        }
        "synth.waveguide" => setup(WaveguideKernel::new(id, sample_rate), instance),
        "synth.bowed_string" => {
            let vals = values(instance);
            let mut k = BowedStringKernel::new(id, sample_rate);
            for (idx, &v) in vals.iter().enumerate() {
                k.configure(ParamIdx(idx as u16), v);
            }
            k.sync_initial_params(&vals);
            Box::new(k)
        }
        "fx.gain" => configured(
            Processor::<PolarityGain>::build(id, sample_rate, &[0., 0.]),
            instance,
        ),
        "fx.delay" => Box::new(make_unit::<StereoDelay>(id, sample_rate, values(instance))),
        "fx.reverb" => Box::new(make_unit::<physical::Reverb>(
            id,
            sample_rate,
            values(instance),
        )),
        "fx.stage" => {
            let mut k = StageKernel::new(id, sample_rate);
            for (idx, v) in values(instance).into_iter().enumerate() {
                k.configure(ParamIdx(idx as u16), v);
            }
            Box::new(k)
        }
        "fx.eq" => configured(
            Processor::<Eq>::build(id, sample_rate, &[1000., 0.707, 0., 0.]),
            instance,
        ),
        "fx.rack" => {
            let mut k = extra.and_then(|e| e.rack.as_ref()).map_or_else(
                || RackKernel::new(id, sample_rate, vec![]),
                |spec| RackKernel::from_spec(id, sample_rate, spec),
            );
            let params = values(instance);
            k.configure([params[0], params[1]]);
            Box::new(k)
        }
        "synth.kit" => {
            let empty = KitSpec::default();
            let mut k = KitKernel::new(
                id,
                sample_rate,
                extra.and_then(|e| e.kit.as_ref()).unwrap_or(&empty),
            );
            for (idx, value) in values(instance).into_iter().enumerate() {
                k.configure(ParamIdx(idx as u16), value);
            }
            Box::new(k)
        }
        "sampler.zones" => {
            let params = values(instance);
            let zones = extra.map(|e| e.zones.clone()).unwrap_or_default();
            let mut k = SampleZoneKernel::with_voice_mode(
                id,
                sample_rate,
                zones.into_iter().map(|z| (z, 0.)),
                instance.voice_mode.clone(),
            )
            .unwrap_or_else(|err| {
                eprintln!(
                    "warning[sampler.zones]: failed loading sample zone(s) for `{}` ({err}); falling back to silent empty sampler",
                    instance.path
                );
                SampleZoneKernel::new(id, sample_rate, Vec::new()).expect("empty zone kernel")
            });
            for (idx, value) in params.into_iter().enumerate() {
                k.configure(ParamIdx(idx as u16), value);
            }
            Box::new(k)
        }
        "fx.convolution" => {
            if let Some(spec) = extra.and_then(|e| e.procedural_ir.as_ref()) {
                return setup(
                    ConvolutionKernel::procedural(id, sample_rate, spec),
                    instance,
                );
            }
            let (rate, left, right) = match asset {
                Some(p) => match samples::load(&p) {
                    Ok(loaded) => loaded,
                    Err(err) => {
                        eprintln!(
                            "warning[fx.convolution]: failed loading IR `{}` for `{}` ({err}); falling back to unity impulse",
                            p.display(),
                            instance.path
                        );
                        (sample_rate, vec![1.], vec![1.])
                    }
                },
                None => (sample_rate, vec![1.], vec![1.]),
            };
            let resample = |v: Vec<f32>| {
                if rate == sample_rate || v.is_empty() {
                    return v;
                }
                let n = (v.len() as u64 * u64::from(sample_rate)).div_ceil(u64::from(rate));
                (0..n)
                    .map(|i| {
                        let pos = i as f64 * f64::from(rate) / f64::from(sample_rate);
                        let j = pos as usize;
                        v[j] + (v[(j + 1).min(v.len() - 1)] - v[j]) * pos.fract() as f32
                    })
                    .collect()
            };
            setup(
                ConvolutionKernel::new(id, sample_rate, &resample(left), &resample(right)),
                instance,
            )
        }
        "synth.studio" | "sampler.clean_strat" | "vocal.synth" => {
            configured(StudioSynthKernel::new(id, sample_rate), instance)
        }
        "synth.drums" => configured(DrumSynthKernel::new(id, sample_rate), instance),
        "fx.hp" | "fx.lp" | "fx.bp" => {
            let mode = match instance.spec.type_id.as_str() {
                "fx.hp" => FilterMode::HighPass,
                "fx.bp" => FilterMode::BandPass,
                _ => FilterMode::LowPass,
            };
            configured(SvfFilterKernel::new(id, sample_rate, mode), instance)
        }
        "fx.comp" => configured(CompressorKernel::new(id, sample_rate), instance),
        "fx.amp_crunch" => configured(AmpCrunchKernel::new(id, sample_rate), instance),
        "bus.stereo" => configured(StereoBusKernel::new(id, sample_rate), instance),
        id_str if IDS.contains(&id_str) => {
            creative_fx::create(id_str, id, sample_rate, values(instance))
                .expect("registered creative effect")
        }
        _ => Box::new(GainKernel::new(
            id,
            db_gain(
                instance
                    .param_values
                    .iter()
                    .rev()
                    .find(|(p, _)| p.0 == 0)
                    .map_or(0., |p| p.1),
            ),
        )),
    }
}
pub fn write_wav_stereo(
    path: &Path,
    sample_rate: u32,
    left: &[f32],
    right: &[f32],
) -> io::Result<()> {
    if left.len() != right.len() || sample_rate == 0 || sample_rate > u32::MAX / 8 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let convert = |e| match e {
        hound::Error::IoError(e) => e,
        other => io::Error::other(other),
    };
    let mut w = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 2,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .map_err(convert)?;
    for (&l, &r) in left.iter().zip(right) {
        w.write_sample(l).map_err(convert)?;
        w.write_sample(r).map_err(convert)?;
    }
    w.finalize().map_err(convert)
}
