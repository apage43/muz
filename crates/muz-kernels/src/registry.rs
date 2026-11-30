use crate::{
    fx::{Eq, PolarityGain, SizedReverb, StereoDelay, make_unit},
    processor::{Dsp, Processor, db_gain},
    *,
};
use muz_types::*;
use std::{io, path::Path};

const IDS: [&str; 40] = [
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
    "fx.convolution",
    "fx.reverb",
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
const TOGGLE: ParamScale = ParamScale::Stepped { steps: 2 };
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
        "synth.drums" => vec![("gain_db", -6., DB)],
        "fx.hp" | "fx.lp" | "fx.bp" => {
            vec![("cutoff_hz", 1200., HZ), ("q", 0.707, linear(0.1, 30.))]
        }
        "fx.comp" => vec![
            ("threshold_db", -18., DB),
            ("ratio", 4., linear(1., 40.)),
            ("attack_ms", 5., linear(0.01, 500.)),
            ("release_ms", 80., linear(0.01, 5000.)),
            ("makeup_db", 0., DB),
            ("upward", 0., TOGGLE),
            ("upward_threshold_db", -45., DB),
            ("upward_ratio", 2., linear(1., 40.)),
            ("knee_db", 0., linear(0., 60.)),
            ("mix", 1., MIX),
        ],
        "fx.amp_crunch" => vec![
            ("drive", 3., linear(0., 32.)),
            ("tone_hz", 4500., HZ),
            ("output_db", -6., DB),
        ],
        "synth.waveguide" => vec![
            ("gain_db", -12., DB),
            ("feedback", 0.995, linear(0., 1.)),
            ("damping", 0.18, linear(0., 1.)),
            ("excitation", 0., ParamScale::Stepped { steps: 3 }),
        ],
        "fx.delay" => vec![
            ("time_s", 0.25, linear(0., 2.)),
            ("feedback", 0.35, linear(-1., 1.)),
            ("mix", 0.3, MIX),
            ("ping_pong", 0., TOGGLE),
            ("damping", 0., MIX),
        ],
        "fx.reverb" => vec![
            ("feedback", 0.82, linear(0., 1.)),
            ("damping", 0.35, linear(0., 1.)),
            ("mix", 0.18, MIX),
            ("size", 1., linear(0.25, 2.5)),
            ("pre_delay_ms", 0., linear(0., 500.)),
        ],
        "fx.convolution" => vec![("mix", 1., MIX), ("gain_db", 0., DB)],
        "fx.rack" => vec![("mix", 1., MIX)],
        "fx.eq" => vec![
            ("frequency_hz", 1000., HZ),
            ("q", 0.707, linear(0.1, 32.)),
            ("gain_db", 0., DB),
            ("mode", 0., stepped(4)),
        ],
        "bus.stereo" | "synth.kit" | "sampler.zones" => vec![("gain_db", 0., DB), ("pan", 0., PAN)],
        "fx.gain" => vec![("gain_db", 0., DB), ("invert", 0., TOGGLE)],
        "fx.limiter" => vec![
            ("ceiling_db", -1., linear(-96., 0.)),
            ("release_ms", 50., linear(1., 5000.)),
            ("lookahead_ms", 5., linear(0., 100.)),
            ("gain_db", 0., DB),
        ],
        "fx.chorus" => vec![
            ("rate_hz", 0.38, linear(0., 20.)),
            ("depth_ms", 3., linear(0., 40.)),
            ("delay_ms", 12., linear(1., 60.)),
            ("feedback", 0.12, PAN),
            ("voices", 3., linear(1., 8.)),
            ("spread", 0.65, MIX),
            ("mix", 0.4, MIX),
        ],
        "fx.allpass" => vec![
            ("frequency_hz", 750., HZ),
            ("stages", 6., linear(1., 32.)),
            ("feedback", 0.25, PAN),
            ("mix", 0.5, MIX),
            ("pinch", 0.5, linear(-4., 4.)),
        ],
        "fx.pitch_shift" => vec![
            ("semitones", 12., linear(-48., 48.)),
            ("cents", 0., linear(-100., 100.)),
            ("window_ms", 60., linear(5., 250.)),
            ("mix", 0.5, MIX),
        ],
        "fx.sympathetic" => vec![
            ("decay_s", 2., linear(0.01, 30.)),
            ("damping", 0.3, MIX),
            ("mix", 0.25, MIX),
            ("gain_db", 0., DB),
        ],
        "fx.granular" => vec![
            ("grain_ms", 60., linear(5., 300.)),
            ("density", 20., linear(0., 150.)),
            ("pitch_st", 0., linear(-24., 24.)),
            ("spray", 0.1, MIX),
            ("freeze", 0., TOGGLE),
            ("mix", 0.5, MIX),
        ],
        "fx.stereo" => vec![
            ("width", 1., linear(0., 4.)),
            ("haas_ms", 0., linear(-60., 60.)),
            ("mono_below_hz", 0., linear(0., 2000.)),
            ("pan", 0., PAN),
        ],
        "fx.drive" => vec![
            ("drive", 2., linear(0., 64.)),
            ("mode", 0., stepped(5)),
            ("tone_hz", 6500., HZ),
            ("asymmetry", 0., PAN),
            ("mix", 1., MIX),
            ("output_db", 0., DB),
        ],
        "fx.tape" => vec![
            ("drive", 1.35, linear(0.01, 64.)),
            ("wow_hz", 0.43, linear(0., 20.)),
            ("wow_depth", 0.25, linear(0., 10.)),
            ("flutter_hz", 6.7, linear(0., 150.)),
            ("flutter_depth", 0.06, linear(0., 5.)),
            ("hiss_db", -74., DB),
            ("tone_hz", 9000., HZ),
            ("mix", 1., MIX),
        ],
        "fx.spring" => vec![
            ("decay", 1.8, linear(0.05, 20.)),
            ("boing", 0.5, MIX),
            ("damping", 0.3, MIX),
            ("mix", 0.25, MIX),
        ],
        "fx.rotary" => vec![
            ("speed_hz", 3.2, linear(0., 16.)),
            ("horn_depth", 0.6, MIX),
            ("drum_depth", 0.35, MIX),
            ("drive", 1.1, linear(0., 32.)),
            ("mix", 0.55, MIX),
        ],
        "fx.envelope_filter" => vec![
            ("base_hz", 250., HZ),
            ("range_hz", 3600., linear(-20000., 20000.)),
            ("q", 2., linear(0.1, 30.)),
            ("attack_ms", 5., linear(0.01, 500.)),
            ("release_ms", 90., linear(0.01, 5000.)),
            ("sensitivity", 2., linear(0., 100.)),
            ("mode", 0., stepped(4)),
            ("mix", 1., MIX),
        ],
        "fx.bitcrusher" => vec![
            ("bits", 8., linear(1., 24.)),
            ("downsample", 4., linear(1., 256.)),
            ("mix", 1., MIX),
        ],
        "fx.dynamic_eq" => vec![
            ("frequency_hz", 1000., HZ),
            ("q", 1., linear(0.1, 30.)),
            ("threshold_db", -24., DB),
            ("ratio", 3., linear(1., 40.)),
            ("max_cut_db", 12., linear(0., 60.)),
            ("attack_ms", 5., linear(0.01, 500.)),
            ("release_ms", 100., linear(0.01, 5000.)),
            ("mode", 0., stepped(4)),
        ],
        "fx.transient" => vec![
            ("attack", 6., linear(-36., 36.)),
            ("sustain", 0., linear(-36., 36.)),
            ("fast_ms", 2., linear(0.1, 100.)),
            ("slow_ms", 45., linear(0.1, 2000.)),
            ("mix", 1., MIX),
        ],
        "fx.morph_filter" => vec![
            ("cutoff_hz", 1200., HZ),
            ("q", 0.707, linear(0.1, 30.)),
            ("morph", 0., linear(0., 1.5)),
            ("drive", 0., linear(0., 32.)),
            ("mix", 1., MIX),
        ],
        "fx.freq_shift" => vec![
            ("shift_hz", 37., linear(-20000., 20000.)),
            ("stereo_offset_hz", 0., linear(-10000., 10000.)),
            ("feedback", 0., PAN),
            ("mix", 1., MIX),
        ],
        "fx.stutter" => vec![
            ("active", 0., TOGGLE),
            ("slice_s", 0.125, linear(0.005, 4.)),
            ("rate", 1., linear(-8., 8.)),
            ("reverse", 0., TOGGLE),
            ("tape_stop", 0., MIX),
            ("feedback", 0., PAN),
            ("mix", 1., MIX),
        ],
        "fx.gate" => vec![
            ("threshold_db", -40., DB),
            ("ratio", 4., linear(1., 40.)),
            ("attack_ms", 2., linear(0.01, 500.)),
            ("hold_ms", 15., linear(0., 5000.)),
            ("release_ms", 120., linear(0.01, 5000.)),
            ("range_db", -72., linear(-120., 0.)),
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
        sidechain_in_channels: if id == "fx.comp" { 2 } else { 0 },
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
                automatable: true,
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
        && let Ok(mut k) = PatchJitKernel::new(id, sample_rate, p.clone())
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
                && let Ok(k) = SfzKernel::from_path_with_options(
                    id,
                    sample_rate,
                    &path,
                    extra.and_then(|e| e.sfz_options.as_ref()),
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
        "fx.gain" => configured(
            Processor::<PolarityGain>::build(id, sample_rate, &[0., 0.]),
            instance,
        ),
        "fx.delay" => Box::new(make_unit::<StereoDelay>(id, sample_rate, values(instance))),
        "fx.reverb" => Box::new(make_unit::<SizedReverb>(id, sample_rate, values(instance))),
        "fx.eq" => configured(
            Processor::<Eq>::build(id, sample_rate, &[1000., 0.707, 0., 0.]),
            instance,
        ),
        "fx.rack" => {
            let mut k = extra.and_then(|e| e.rack.as_ref()).map_or_else(
                || RackKernel::new(id, sample_rate, vec![]),
                |spec| RackKernel::from_spec(id, sample_rate, spec),
            );
            k.configure(values(instance)[0]);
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
            let pan = params.get(1).copied().unwrap_or(0.0).clamp(-1.0, 1.0);
            let zones = extra.map(|e| e.zones.clone()).unwrap_or_default();
            let mut k = SampleZoneKernel::with_pans(
                id,
                sample_rate,
                zones.into_iter().map(|z| (z, pan)),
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
