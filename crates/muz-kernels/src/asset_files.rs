//! The files a device's kernel reads, resolved the way [`crate::instantiate_kernel`]
//! resolves them, so callers can fold their contents into cache keys (an
//! edited sample at an unchanged path must not reuse state rendered from the
//! old one).

use crate::{samples, sfz_parse};
use muz_types::{DeviceInstanceSpec, KitVoiceSource, SampleZoneSpec};
use std::path::{Path, PathBuf};

/// Every file `instance` (already passed through the score's path resolution)
/// reads when its kernel is built: SFZ programs with their includes and
/// samples, sample directories' audio files, sample zones (also those of
/// patches, kit pads and rack branches) and impulse responses. Sorted and
/// without duplicates. A program that cannot be parsed contributes only its
/// own path; building the kernel reports why it is unreadable.
pub fn device_asset_files(instance: &DeviceInstanceSpec) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect(instance, &mut files);
    files.sort();
    files.dedup();
    files
}

fn collect(instance: &DeviceInstanceSpec, out: &mut Vec<PathBuf>) {
    let zones = |zones: &[SampleZoneSpec], out: &mut Vec<PathBuf>| {
        out.extend(
            zones
                .iter()
                .filter(|z| !z.path.trim().is_empty())
                .map(|z| zone_asset(&z.path)),
        );
    };
    if let Some(patch) = &instance.patch {
        zones(&patch.sample_zones, out);
        return;
    }
    let extra = instance.extra.as_deref();
    if let Some(extra) = extra {
        zones(&extra.zones, out);
        if let Some(kit) = &extra.kit {
            for voice in &kit.voices {
                match &voice.source {
                    KitVoiceSource::Patch(patch) => zones(&patch.sample_zones, out),
                    KitVoiceSource::Sample(zone) => zones(std::slice::from_ref(&**zone), out),
                }
            }
        }
        if let Some(rack) = &extra.rack {
            for branch in &rack.branches {
                for device in &branch.devices {
                    collect(device, out);
                }
            }
        }
    }
    let Some(asset) = instance
        .asset_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(|p| samples::resolve(Path::new(p)))
    else {
        return;
    };
    match instance.spec.type_id.as_str() {
        "sampler.sfz" | "sampler.dir" | "sampler.clean_strat" => {
            let program = if asset.is_dir() {
                sfz_parse::directory(&asset)
            } else {
                let defaults = Default::default();
                let opts = extra
                    .and_then(|e| e.sfz_options.as_ref())
                    .unwrap_or(&defaults);
                sfz_parse::parse(
                    Some(&asset),
                    "",
                    asset.parent().unwrap_or(Path::new(".")),
                    opts,
                )
            };
            match program {
                Ok(program) => {
                    out.extend(program.files);
                    out.extend(
                        program
                            .regions
                            .into_iter()
                            .map(|r| r.path)
                            .filter(|p| !p.as_os_str().is_empty()),
                    );
                    if asset.is_file() {
                        out.push(asset);
                    }
                }
                Err(_) => out.push(asset),
            }
        }
        "fx.convolution" if extra.is_none_or(|e| e.procedural_ir.is_none()) => out.push(asset),
        _ => {}
    }
}

/// As the registry resolves a sample zone path.
fn zone_asset(path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_file() {
        path.into()
    } else {
        samples::resolve(path)
    }
}
