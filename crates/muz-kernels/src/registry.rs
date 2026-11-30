use crate::{
    processor::{Dsp, Processor, db_gain},
    *,
};
use muz_types::*;
use std::{io, path::Path};

const IDS: [&str; 11] = [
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
fn device(id: &str) -> DeviceSpec {
    let category = match id {
        "vocal.synth" => DeviceCategory::VocalSynth,
        "bus.stereo" => DeviceCategory::BusFx,
        "synth.studio" | "synth.drums" | "sampler.clean_strat" => DeviceCategory::Instrument,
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
        ],
        "fx.amp_crunch" => vec![
            ("drive", 3., linear(0., 32.)),
            ("tone_hz", 4500., HZ),
            ("output_db", -6., DB),
        ],
        "bus.stereo" => vec![("gain_db", 0., DB), ("pan", 0., linear(-1., 1.))],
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
pub fn instantiate_kernel(instance: &DeviceInstanceSpec, sample_rate: u32) -> Box<dyn AudioKernel> {
    let id = instance.node_id;
    match instance.spec.type_id.as_str() {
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
