//! Kernel instantiation for the built-in device catalogue in `muz-types`.
//!
//! There is no substitute device: an unknown `type_id`, a missing or
//! unreadable asset, or a sample zone that cannot be loaded is a
//! [`KernelError`] returned to the caller.

use crate::{
    fx::{Eq, PolarityGain, StereoDelay, make_unit},
    notes_report::UnansweredNotes,
    processor::{Dsp, Processor},
    sfz_parse::SfzSampleError,
    *,
};
use muz_types::{devices::param, *};
use std::{
    io,
    path::{Path, PathBuf},
};

pub use muz_types::builtin_device_specs;

/// Why a device could not be instantiated.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum KernelError {
    /// The `type_id` is neither a built-in device nor a patch.
    #[error("`{path}`: unknown device type `{type_id}`")]
    UnknownDevice { path: String, type_id: String },
    /// The device reads an asset (SFZ program, sample directory, impulse
    /// response) but none was given.
    #[error("`{path}`: `{type_id}` needs an asset path")]
    MissingAsset { path: String, type_id: String },
    /// The asset exists in the piece but could not be read or parsed.
    #[error("`{path}`: cannot load `{}` for `{type_id}` ({kind})", .asset.display())]
    AssetLoad {
        path: String,
        type_id: String,
        asset: PathBuf,
        kind: io::ErrorKind,
    },
    /// A sample zone could not be loaded. `zone` indexes the device's zone
    /// list (or the patch's `sample_zones`); `pad` is the kit pad, if any.
    #[error("`{path}`: cannot load sample zone {zone} `{}` for `{type_id}` ({kind})", .asset.display())]
    ZoneLoad {
        path: String,
        type_id: String,
        pad: Option<usize>,
        zone: usize,
        asset: PathBuf,
        kind: io::ErrorKind,
    },
    /// A sample zone has an empty path. This is a mistake in the piece (for
    /// example a derived zone table whose lookup came back empty), never a
    /// missing pack. `zone` and `pad` index as in [`KernelError::ZoneLoad`].
    #[error("`{path}`: sample zone {zone} of `{type_id}` has no path")]
    ZoneWithoutPath {
        path: String,
        type_id: String,
        pad: Option<usize>,
        zone: usize,
    },
    /// A patch sample zone selects no samples: its `offset_s` is at or past
    /// its `end_s` or the end of the file. `zone` and `pad` index as in
    /// [`KernelError::ZoneLoad`].
    #[error("`{path}`: sample zone {zone} `{}` of `{type_id}` is empty", .asset.display())]
    EmptyZone {
        path: String,
        type_id: String,
        pad: Option<usize>,
        zone: usize,
        asset: PathBuf,
    },
    /// The compiled patch program is malformed. [`PatchError::op`] names the
    /// instruction at fault, when there is one.
    #[error("`{path}`: invalid patch program for `{type_id}` ({error:?})")]
    InvalidPatch {
        path: String,
        type_id: String,
        pad: Option<usize>,
        error: PatchError,
    },
    /// The SFZ program (or sample directory) `program` was found but cannot be loaded: its
    /// source is malformed, or one of its regions' samples cannot be read.
    #[error("`{path}`: cannot load `{}` for `{type_id}`: {error}", .program.display())]
    SfzLoad {
        path: String,
        type_id: String,
        program: PathBuf,
        error: Box<SfzLoadError>,
    },
    /// A parameter that has no meaning for this device as configured, set to a value other
    /// than its default: `waveform` on a `sampler.clean_strat` that plays an SFZ program (the
    /// program replaces the oscillator).
    #[error("`{path}`: `{param}` has no effect on `{type_id}` with an asset")]
    ParamWithoutEffect {
        path: String,
        type_id: String,
        param: String,
    },
}

/// Why an SFZ program that exists could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SfzLoadError {
    /// The source text (or an included file) is malformed; located to file and line.
    #[error("{0}")]
    Parse(SfzParseError),
    /// A region's sample cannot be read; names the sample and the region using it.
    #[error("{0}")]
    Sample(SfzSampleError),
}

impl KernelError {
    /// True when the failure is an external file that does not exist on this
    /// machine (for example an uninstalled sample pack), as opposed to a
    /// malformed piece or a corrupt file.
    pub fn is_missing_external_asset(&self) -> bool {
        match self {
            Self::AssetLoad { kind, .. } | Self::ZoneLoad { kind, .. } => {
                *kind == io::ErrorKind::NotFound
            }
            Self::SfzLoad { error, .. } => matches!(
                **error,
                SfzLoadError::Sample(SfzSampleError {
                    kind: io::ErrorKind::NotFound,
                    ..
                }) | SfzLoadError::Parse(SfzParseError {
                    kind: SfzParseErrorKind::IncludeNotFound,
                    ..
                })
            ),
            _ => false,
        }
    }

    /// The device path (`track.slot`) the error belongs to.
    pub fn device_path(&self) -> &str {
        match self {
            Self::UnknownDevice { path, .. }
            | Self::MissingAsset { path, .. }
            | Self::AssetLoad { path, .. }
            | Self::ZoneLoad { path, .. }
            | Self::ZoneWithoutPath { path, .. }
            | Self::EmptyZone { path, .. }
            | Self::InvalidPatch { path, .. }
            | Self::SfzLoad { path, .. }
            | Self::ParamWithoutEffect { path, .. } => path,
        }
    }
}

/// Catalogue defaults for a built-in device, in `ParamIdx` order. Kernel
/// constructors read their defaults from here rather than restating them.
pub(crate) fn catalogue_defaults(type_id: &str) -> Vec<f32> {
    builtin_device(type_id)
        .map(BuiltinDevice::defaults)
        .unwrap_or_else(|| panic!("`{type_id}` is not in the device catalogue"))
}

fn configured<D: Dsp + 'static>(
    mut kernel: Processor<D>,
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
) -> Box<dyn AudioKernel> {
    for (i, p) in device.params.iter().enumerate() {
        kernel.configure(ParamIdx(i as u16), p.default_value);
    }
    for &(idx, value) in &instance.param_values {
        if usize::from(idx.0) < device.params.len() {
            kernel.configure(idx, value);
        }
    }
    Box::new(kernel)
}

fn setup<U: engine::Unit + 'static>(
    mut k: engine::Engine<U>,
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
) -> Box<dyn AudioKernel> {
    for (i, p) in device.params.iter().enumerate() {
        k.configure(ParamIdx(i as u16), p.default_value);
    }
    for &(idx, value) in &instance.param_values {
        k.configure(idx, value);
    }
    Box::new(k)
}

/// Catalogue defaults overlaid with the instance's finite parameter values.
fn values(device: &BuiltinDevice, instance: &DeviceInstanceSpec) -> Vec<f32> {
    let mut params = device.defaults();
    for &(idx, value) in &instance.param_values {
        if let Some(p) = params.get_mut(usize::from(idx.0))
            && value.is_finite()
        {
            *p = value;
        }
    }
    params
}

pub(crate) fn zone_asset(path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_file() {
        path.into()
    } else {
        samples::resolve(path)
    }
}

/// An empty path would resolve to the packs root and fail with whatever that
/// directory happens to hold, so it is caught before any loading.
fn blank(path: &str) -> bool {
    path.trim().is_empty()
}

/// The first sample zone of a patch program, or of a kit pad, with no path.
fn zone_without_path(
    instance: &DeviceInstanceSpec,
    pad: Option<usize>,
    zones: &[SampleZoneSpec],
) -> Result<(), KernelError> {
    match zones.iter().position(|z| blank(&z.path)) {
        Some(zone) => Err(KernelError::ZoneWithoutPath {
            path: instance.path.clone(),
            type_id: instance.spec.type_id.clone(),
            pad,
            zone,
        }),
        None => Ok(()),
    }
}

fn kit_zones_without_path(
    instance: &DeviceInstanceSpec,
    spec: &KitSpec,
) -> Result<(), KernelError> {
    for (pad, voice) in spec.voices.iter().enumerate() {
        match &voice.source {
            KitVoiceSource::Patch(patch) => {
                zone_without_path(instance, Some(pad), &patch.sample_zones)?
            }
            KitVoiceSource::Sample(zone) => {
                zone_without_path(instance, Some(pad), std::slice::from_ref(&**zone))?
            }
        }
    }
    Ok(())
}

fn patch_error(
    instance: &DeviceInstanceSpec,
    pad: Option<usize>,
    patch: &PatchProgram,
    error: PatchError,
) -> KernelError {
    let path = instance.path.clone();
    let type_id = instance.spec.type_id.clone();
    let asset = |zone: u16| {
        patch
            .sample_zones
            .get(usize::from(zone))
            .map_or_else(PathBuf::new, |z| zone_asset(&z.path))
    };
    match error {
        PatchError::ZoneLoad { zone, kind } => KernelError::ZoneLoad {
            path,
            type_id,
            pad,
            zone: usize::from(zone),
            asset: asset(zone),
            kind,
        },
        PatchError::EmptyZone { zone } => KernelError::EmptyZone {
            path,
            type_id,
            pad,
            zone: usize::from(zone),
            asset: asset(zone),
        },
        error => KernelError::InvalidPatch {
            path,
            type_id,
            pad,
            error,
        },
    }
}

fn kit_error(
    instance: &DeviceInstanceSpec,
    spec: &KitSpec,
    pad: usize,
    error: PatchError,
) -> KernelError {
    let patch = spec.voices.get(pad).map(|voice| match &voice.source {
        KitVoiceSource::Patch(patch) => (**patch).clone(),
        KitVoiceSource::Sample(zone) => PatchProgram {
            sample_zones: vec![(**zone).clone()],
            ..PatchProgram::default()
        },
    });
    patch_error(instance, Some(pad), &patch.unwrap_or_default(), error)
}

/// SFZ opcodes forced onto every region of a `sampler.sfz` program by its
/// `release_s` / `attack_ms` parameters. Negative values keep the program's
/// own envelope.
fn sfz_overrides(device: &BuiltinDevice, instance: &DeviceInstanceSpec) -> Vec<(String, String)> {
    if device.type_id != param::sampler_sfz::TYPE_ID {
        return Vec::new();
    }
    let p = values(device, instance);
    let mut out = Vec::new();
    if p[param::sampler_sfz::RELEASE_S] >= 0. {
        out.push((
            "ampeg_release".to_owned(),
            p[param::sampler_sfz::RELEASE_S].to_string(),
        ));
    }
    if p[param::sampler_sfz::ATTACK_MS] >= 0. {
        out.push((
            "ampeg_attack".to_owned(),
            (p[param::sampler_sfz::ATTACK_MS] * 0.001).to_string(),
        ));
    }
    out
}

/// The resolved program path of an SFZ-playing device, or `MissingAsset`.
pub(crate) fn sfz_program_path(
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
) -> Result<PathBuf, KernelError> {
    instance
        .asset_path
        .as_deref()
        .filter(|path| !blank(path))
        .map(|path| samples::resolve(Path::new(path)))
        .ok_or_else(|| KernelError::MissingAsset {
            path: instance.path.clone(),
            type_id: device.type_id.into(),
        })
}

/// A loader `io::Error` for the program at `program` as a [`KernelError`]: located parse and
/// sample errors become [`KernelError::SfzLoad`], anything else (the program itself missing or
/// unreadable) [`KernelError::AssetLoad`].
pub(crate) fn sfz_load_error(
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
    program: &Path,
    err: io::Error,
) -> KernelError {
    let inner = err.get_ref();
    let error = if let Some(parse) = inner.and_then(|e| e.downcast_ref::<SfzParseError>()) {
        SfzLoadError::Parse(parse.clone())
    } else if let Some(sample) = inner.and_then(|e| e.downcast_ref::<SfzSampleError>()) {
        SfzLoadError::Sample(sample.clone())
    } else {
        return KernelError::AssetLoad {
            path: instance.path.clone(),
            type_id: device.type_id.into(),
            asset: program.into(),
            kind: err.kind(),
        };
    };
    KernelError::SfzLoad {
        path: instance.path.clone(),
        type_id: device.type_id.into(),
        program: program.into(),
        error: Box::new(error),
    }
}

fn sfz_kernel(
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
) -> Result<(Box<dyn AudioKernel>, UnansweredNotes), KernelError> {
    let path = sfz_program_path(device, instance)?;
    let layout = match device.type_id {
        param::sampler_sfz::TYPE_ID => sfz::Layout::Sfz,
        param::sampler_clean_strat::TYPE_ID => {
            // The program replaces the studio oscillator; every other voicing parameter acts.
            let waveform = param::sampler_clean_strat::WAVEFORM;
            if values(device, instance)[waveform] != device.params[waveform].default_value {
                return Err(KernelError::ParamWithoutEffect {
                    path: instance.path.clone(),
                    type_id: device.type_id.into(),
                    param: device.params[waveform].id.into(),
                });
            }
            sfz::Layout::CleanStrat
        }
        _ => sfz::Layout::GainOnly,
    };
    let kernel = SfzKernel::from_path_with_overrides(
        instance.node_id,
        sample_rate,
        &path,
        instance
            .extra
            .as_deref()
            .and_then(|e| e.sfz_options.as_ref()),
        instance.voice_mode.clone(),
        &sfz_overrides(device, instance),
    )
    .map_err(|err| sfz_load_error(device, instance, &path, err))?
    .with_layout(layout, device.defaults());
    let unanswered = kernel.unanswered_notes();
    Ok((setup(kernel, device, instance), unanswered))
}

fn convolution_kernel(
    device: &BuiltinDevice,
    instance: &DeviceInstanceSpec,
    asset: Option<PathBuf>,
    sample_rate: u32,
) -> Result<Box<dyn AudioKernel>, KernelError> {
    let id = instance.node_id;
    if let Some(spec) = instance
        .extra
        .as_deref()
        .and_then(|e| e.procedural_ir.as_ref())
    {
        return Ok(setup(
            ConvolutionKernel::procedural(id, sample_rate, spec),
            device,
            instance,
        ));
    }
    let path = asset.ok_or_else(|| KernelError::MissingAsset {
        path: instance.path.clone(),
        type_id: device.type_id.into(),
    })?;
    let (rate, left, right) = samples::load(&path).map_err(|err| KernelError::AssetLoad {
        path: instance.path.clone(),
        type_id: device.type_id.into(),
        asset: path.clone(),
        kind: err.kind(),
    })?;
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
    Ok(setup(
        ConvolutionKernel::new(id, sample_rate, &resample(left), &resample(right)),
        device,
        instance,
    ))
}

/// Builds the kernel for one device instance, or says why it cannot.
pub fn instantiate_kernel(
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
) -> Result<Box<dyn AudioKernel>, KernelError> {
    instantiate_kernel_with_report(instance, sample_rate).map(|k| k.kernel)
}

/// A kernel and the render-time reports it keeps.
pub struct InstantiatedKernel {
    pub kernel: Box<dyn AudioKernel>,
    /// For a sampled instrument (`sampler.sfz`, `sampler.dir`, `sampler.clean_strat` with an
    /// asset, `sampler.zones`, `synth.kit`): the notes it was sent that nothing answered.
    /// Read it after rendering; a non-zero count means notes were dropped silently.
    pub unanswered_notes: Option<UnansweredNotes>,
}

/// [`instantiate_kernel`], keeping a handle on the kernel's render-time reports.
pub fn instantiate_kernel_with_report(
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
) -> Result<InstantiatedKernel, KernelError> {
    instantiate_on_timeline(instance, sample_rate, None)
}

/// Bind one immutable song clock before processing, including nested racks.
/// Standalone hosts can supply transport slices instead.
pub fn instantiate_on_timeline(
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
    clock: Option<&muz_types::TempoMap>,
) -> Result<InstantiatedKernel, KernelError> {
    let (kernel, unanswered_notes) = build_kernel(instance, sample_rate, clock)?;
    Ok(InstantiatedKernel {
        kernel,
        unanswered_notes,
    })
}

type Built = (Box<dyn AudioKernel>, Option<UnansweredNotes>);

fn build_kernel(
    instance: &DeviceInstanceSpec,
    sample_rate: u32,
    clock: Option<&muz_types::TempoMap>,
) -> Result<Built, KernelError> {
    let id = instance.node_id;
    if let Some(p) = &instance.patch {
        zone_without_path(instance, None, &p.sample_zones)?;
        let mut k = PatchJitKernel::with_voice_mode(
            id,
            sample_rate,
            p.clone(),
            instance.voice_mode.clone(),
        )
        .map_err(|e| patch_error(instance, None, p, e))?;
        for p in &instance.spec.params {
            k.configure(p.index, p.default_value);
        }
        if let Some(map) = clock {
            k.set_tempo_map(map);
        }
        for &(idx, value) in &instance.param_values {
            k.configure(idx, value);
        }
        return Ok((Box::new(k), None));
    }
    let type_id = instance.spec.type_id.as_str();
    let device = builtin_device(type_id).ok_or_else(|| KernelError::UnknownDevice {
        path: instance.path.clone(),
        type_id: type_id.into(),
    })?;
    let extra = instance.extra.as_deref();
    // A blank asset path counts as no asset: resolving it would load the packs
    // root itself.
    let given_asset = instance.asset_path.is_some();
    let asset = instance
        .asset_path
        .as_deref()
        .filter(|path| !blank(path))
        .map(|path| samples::resolve(Path::new(path)));
    let sampled = |(kernel, notes): (Box<dyn AudioKernel>, UnansweredNotes)| (kernel, Some(notes));
    Ok((
        match type_id {
            "sampler.sfz" | "sampler.dir" => {
                return sfz_kernel(device, instance, sample_rate).map(sampled);
            }
            // `sampler.clean_strat` is the studio voicing only when no asset was
            // written at all; a blank one is a missing asset.
            "sampler.clean_strat" if given_asset => {
                return sfz_kernel(device, instance, sample_rate).map(sampled);
            }
            "synth.studio" | "sampler.clean_strat" | "vocal.synth" => {
                configured(StudioSynthKernel::new(id, sample_rate), device, instance)
            }
            "synth.drums" => configured(DrumSynthKernel::new(id, sample_rate), device, instance),
            "synth.waveguide" => setup(WaveguideKernel::new(id, sample_rate), device, instance),
            "synth.woodwind" => setup(WoodwindKernel::new(id, sample_rate), device, instance),
            "synth.string_instrument" => {
                let vals = values(device, instance);
                let mut k = StringInstrumentKernel::new(id, sample_rate);
                for (idx, &v) in vals.iter().enumerate() {
                    k.configure(ParamIdx(idx as u16), v);
                }
                k.sync_initial_params(&vals);
                Box::new(k)
            }
            "fx.gain" => configured(
                Processor::<PolarityGain>::build(id, sample_rate, &device.defaults()),
                device,
                instance,
            ),
            "fx.hp" | "fx.lp" | "fx.bp" => {
                let mode = match type_id {
                    "fx.hp" => FilterMode::HighPass,
                    "fx.bp" => FilterMode::BandPass,
                    _ => FilterMode::LowPass,
                };
                configured(
                    SvfFilterKernel::new(id, sample_rate, mode),
                    device,
                    instance,
                )
            }
            "fx.comp" => configured(CompressorKernel::new(id, sample_rate), device, instance),
            "fx.amp_crunch" => configured(AmpCrunchKernel::new(id, sample_rate), device, instance),
            "bus.stereo" => configured(StereoBusKernel::new(id, sample_rate), device, instance),
            "fx.eq" => configured(
                Processor::<Eq>::build(id, sample_rate, &device.defaults()),
                device,
                instance,
            ),
            "fx.delay" => Box::new(
                make_unit::<StereoDelay>(id, sample_rate, values(device, instance))
                    .with_timing(engine::BeatTime::bind(&instance.spec, clock)),
            ),
            "fx.reverb" => Box::new(make_unit::<physical::Reverb>(
                id,
                sample_rate,
                values(device, instance),
            )),
            "fx.stage" => {
                let mut k = StageKernel::new(id, sample_rate);
                for (idx, v) in values(device, instance).into_iter().enumerate() {
                    k.configure(ParamIdx(idx as u16), v);
                }
                Box::new(k)
            }
            "fx.convolution" => {
                return Ok((
                    convolution_kernel(device, instance, asset, sample_rate)?,
                    None,
                ));
            }
            "fx.rack" => {
                let mut k = match extra.and_then(|e| e.rack.as_ref()) {
                    Some(spec) => RackKernel::on_timeline(id, sample_rate, spec, clock)?,
                    None => RackKernel::new(id, sample_rate, vec![]),
                };
                let params = values(device, instance);
                k.configure([params[param::fx_rack::MIX], params[param::fx_rack::GAIN_DB]]);
                Box::new(k)
            }
            "synth.kit" => {
                let notes = UnansweredNotes::default();
                let empty = KitSpec::default();
                let spec = extra.and_then(|e| e.kit.as_ref()).unwrap_or(&empty);
                kit_zones_without_path(instance, spec)?;
                let mut k = KitKernel::new(id, sample_rate, spec)
                    .map_err(|(pad, error)| kit_error(instance, spec, pad, error))?;
                for (idx, value) in values(device, instance).into_iter().enumerate() {
                    k.configure(ParamIdx(idx as u16), value);
                }
                return Ok((Box::new(k.with_unanswered(notes.clone())), Some(notes)));
            }
            "sampler.zones" => {
                let zones = extra.map(|e| e.zones.clone()).unwrap_or_default();
                zone_without_path(instance, None, &zones)?;
                let mut k = SampleZoneKernel::with_voice_mode(
                    id,
                    sample_rate,
                    zones.iter().cloned().map(|z| {
                        let pan = z.pan;
                        (z, pan)
                    }),
                    instance.voice_mode.clone(),
                )
                .map_err(|(zone, err)| KernelError::ZoneLoad {
                    path: instance.path.clone(),
                    type_id: type_id.into(),
                    pad: None,
                    zone,
                    asset: zones
                        .get(zone)
                        .map_or_else(PathBuf::new, |z| zone_asset(&z.path)),
                    kind: err.kind(),
                })?;
                for (idx, value) in values(device, instance).into_iter().enumerate() {
                    k.configure(ParamIdx(idx as u16), value);
                }
                let notes = k.unanswered_notes();
                return Ok((Box::new(k), Some(notes)));
            }
            _ => creative_fx::create(
                type_id,
                id,
                sample_rate,
                values(device, instance),
                engine::BeatTime::bind(&instance.spec, clock),
            )
            .ok_or_else(|| KernelError::UnknownDevice {
                path: instance.path.clone(),
                type_id: type_id.into(),
            })?,
        },
        None,
    ))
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
