//! The files a device's kernel reads, resolved the way [`crate::instantiate_kernel`]
//! resolves them, so callers can fold their contents into cache keys (an
//! edited sample at an unchanged path must not reuse state rendered from the
//! old one).

use crate::{samples, sfz_parse};
use muz_types::{DeviceInstanceSpec, KitVoiceSource, SampleZoneSpec, SfzProgramOptions};
use std::path::{Path, PathBuf};

/// Every file `instance` (already passed through the score's path resolution)
/// reads when its kernel is built: SFZ programs with their includes and
/// samples, sample directories' audio files, sample zones (also those of
/// patches, kit pads and rack branches) and impulse responses. Sorted and
/// without duplicates. A program that cannot be parsed contributes only its
/// own path; building the kernel reports why it is unreadable.
pub fn device_asset_files(instance: &DeviceInstanceSpec) -> Vec<PathBuf> {
    let mut files = Vec::new();
    visit_device_assets(instance, |asset| match asset {
        DeviceAsset::Zone(path, _) | DeviceAsset::Impulse(path) => files.extend(path),
        DeviceAsset::Program(path, options) => {
            if let Some(path) = path {
                match program(&path, options, None) {
                    Ok(program) => {
                        files.extend(program.files);
                        files.extend(
                            program
                                .regions
                                .into_iter()
                                .filter(|r| !r.path.as_os_str().is_empty())
                                .map(|r| sfz_parse::case_path(&r.path)),
                        );
                        if path.is_file() {
                            files.push(path)
                        }
                    }
                    Err(_) => files.push(path),
                }
            }
        }
    });
    files.sort();
    files.dedup();
    files
}

/// Resolved playback inputs, including those nested in racks, kits and patches.
/// A required path can be missing. Never serialize local paths in a receipt.
pub enum DeviceAsset<'a> {
    Zone(Option<PathBuf>, &'a SampleZoneSpec),
    Program(Option<PathBuf>, Option<&'a SfzProgramOptions>),
    Impulse(Option<PathBuf>),
}

pub fn visit_device_assets<'a>(
    instance: &'a DeviceInstanceSpec,
    mut visit: impl FnMut(DeviceAsset<'a>),
) {
    visit_inner(instance, &mut visit)
}

fn visit_inner<'a>(instance: &'a DeviceInstanceSpec, visit: &mut dyn FnMut(DeviceAsset<'a>)) {
    let zones = |zones: &'a [SampleZoneSpec], visit: &mut dyn FnMut(DeviceAsset<'a>)| {
        for z in zones {
            let path = (!z.path.trim().is_empty()).then(|| crate::registry::zone_asset(&z.path));
            visit(DeviceAsset::Zone(path, z))
        }
    };
    if let Some(patch) = &instance.patch {
        zones(&patch.sample_zones, visit);
        return;
    }
    let extra = instance.extra.as_deref();
    if let Some(extra) = extra {
        zones(&extra.zones, visit);
        if let Some(kit) = &extra.kit {
            for voice in &kit.voices {
                match &voice.source {
                    KitVoiceSource::Patch(patch) => zones(&patch.sample_zones, visit),
                    KitVoiceSource::Sample(zone) => zones(std::slice::from_ref(&**zone), visit),
                }
            }
        }
        if let Some(rack) = &extra.rack {
            for branch in &rack.branches {
                for device in &branch.devices {
                    visit_inner(device, visit);
                }
            }
        }
    }
    let asset = instance
        .asset_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|p| samples::resolve(Path::new(p)));
    match instance.spec.type_id.as_str() {
        "sampler.clean_strat" if asset.is_none() => {}
        "sampler.sfz" | "sampler.dir" | "sampler.clean_strat" => {
            visit(DeviceAsset::Program(
                asset,
                extra.and_then(|e| e.sfz_options.as_ref()),
            ));
        }
        "fx.convolution" if extra.is_none_or(|e| e.procedural_ir.is_none()) => {
            visit(DeviceAsset::Impulse(asset))
        }
        _ => {}
    }
}

fn program<'a>(
    path: &'a Path,
    options: Option<&'a SfzProgramOptions>,
    visit: Option<sfz_parse::SourceVisitor<'a>>,
) -> std::io::Result<sfz_parse::Program> {
    if path.is_dir() {
        return sfz_parse::directory(path);
    }
    let defaults = Default::default();
    sfz_parse::parse_with_sources(
        Some(path),
        "",
        path.parent().unwrap_or(Path::new(".")),
        options.unwrap_or(&defaults),
        visit,
    )
}

pub struct RegionInput {
    pub source: Option<PathBuf>,
    pub line: usize,
    pub range: Option<crate::KeyRange>,
    pub switch: Option<u8>,
    /// None is an explicit *silence region.
    pub sample: Option<PathBuf>,
}

/// Call `visit` for each input as parsed, including nested text overlays.
/// Earlier inputs remain visible if a later include fails.
pub fn inspect_program(
    path: &Path,
    options: Option<&SfzProgramOptions>,
    mut visit: impl FnMut(&Path, &str, bool),
) -> std::io::Result<Vec<RegionInput>> {
    Ok(program(path, options, Some(&mut visit))?
        .regions
        .into_iter()
        .map(|r| RegionInput {
            range: crate::notes_report::region_range(&r),
            switch: crate::notes_report::region_switch(&r.ops),
            source: r.origin.path,
            line: r.origin.line,
            sample: (!r.path.as_os_str().is_empty()).then(|| sfz_parse::case_path(&r.path)),
        })
        .collect())
}

/// Probe the decoder used by playback, inspecting both channels.
pub fn sample_info(path: &Path) -> std::io::Result<(u32, usize, bool)> {
    let (rate, left, right) = samples::load(path)?;
    let mut silent = true;
    for &v in left.iter().chain(&right) {
        if !v.is_finite() {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        silent &= v == 0.0;
    }
    Ok((rate, left.len(), silent))
}
