//! Inspect a compiled snapshot before rendering. Deliberately project only
//! identifiers and measurements. Worker arguments, file names, text and error
//! strings can contain credentials or machine-specific paths.
mod instruments;
use anyhow::Result;
use muz_perform::PerformancePlan;
use muz_plugins::{VocalBackend, VocalBackendOrigin, VocalCache, plan_vocal_phrases_for};
use muz_types::DeviceCategory;
use serde_json::{Value, json};
use std::path::Path;

pub(crate) fn write(plan: &PerformancePlan<'_>, path: &Path) -> Result<()> {
    if let Ok(dest) = path.canonicalize()
        && plan
            .workspace()
            .source
            .files
            .keys()
            .any(|file| file.canonicalize().is_ok_and(|src| src == dest))
    {
        anyhow::bail!("choose a resource report path separate from the source files");
    }
    let mut report = instruments::inventory(plan);
    report["vocals"] = Value::Array(singers(plan));
    crate::cli_output::write_atomically(path, &serde_json::to_vec_pretty(&report)?)
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

fn singers(plan: &PerformancePlan<'_>) -> Vec<Value> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let root = Some(ws.source.root_dir.as_path());
    let mut rows = Vec::new();
    let cache = std::sync::OnceLock::new();
    for tr in &topo.tracks {
        let Some(dev) = topo.devices.iter().find(|d| {
            Some(d.node_id) == tr.instrument_node && d.spec.category == DeviceCategory::VocalSynth
        }) else {
            continue;
        };
        let Some(r) = plan.track(&tr.track_id) else {
            continue;
        };
        let part = &r.written().score.part_id;
        let mut track = json!({"track":tr.track_id,"part":part,"performance":r.name()});
        let Ok(performed) = r.performed() else {
            track["status"] = json!("performance_failed");
            rows.push(track);
            continue;
        };
        let resolution = VocalBackend::resolve_for_piece(root);
        let backend = resolution.backend;
        let external = matches!(backend, VocalBackend::Command { .. });
        track["backend"] = json!(match resolution.origin {
            VocalBackendOrigin::UnconfiguredFallback { .. } => "unconfigured",
            VocalBackendOrigin::InvalidConfig { .. } => "invalid_configuration",
            _ if external => "external",
            _ => "builtin",
        });
        if let VocalBackend::Command {
            program,
            fingerprint_paths,
            ..
        } = &backend
        {
            track["fingerprint_inputs"] = json!(fingerprint_paths.len());
            track["model_pin"] = json!(if fingerprint_paths.is_empty() {
                "unpinned"
            } else {
                "declared_inputs"
            });
            track["executable_available"] = json!(if program.components().count() > 1 {
                executable(program)
            } else {
                std::env::var_os("PATH").is_some_and(|v| {
                    std::env::split_paths(&v).any(|p| executable(&p.join(program)))
                })
            });
        }
        let Ok((requests, _)) = muz_workspace::build_vocal_synth_requests_canonical(
            ws,
            part,
            Some(dev),
            &performed.tones,
            topo,
        ) else {
            track["status"] = json!("request_unavailable");
            rows.push(track);
            continue;
        };
        if external && requests.iter().any(|r| !r.depends.is_empty()) {
            track["model_pin"] = json!("declared_inputs");
        }
        let mut groups = Vec::new();
        for req in requests {
            let mut group = json!({"sample_rate":req.sample_rate,"prompt_available":req.prompt_wav.as_deref().map(|p| Path::new(p).is_file())});
            let Ok(identity) = backend.identity(&req.voice_id, root) else {
                group["status"] = json!("identity_unavailable");
                groups.push(group);
                continue;
            };
            group["backend_sha256"] = json!(identity.digest);
            let Ok(phrases) = plan_vocal_phrases_for(&req, &identity) else {
                group["status"] = json!("phrases_unavailable");
                groups.push(group);
                continue;
            };
            let mut takes = Vec::new();
            for p in &phrases {
                let hit = if external {
                    cache
                        .get_or_init(|| VocalCache::open_default_configured().ok())
                        .as_ref()
                        .and_then(|c| c.inspect_phrase(p))
                } else {
                    None
                };
                let origin = match &hit {
                    Some(take) if take.alignment.is_some() => "cached_aligned",
                    Some(_) => "cached_audio_only",
                    None if external => "uncached",
                    None => "builtin",
                };
                let status = match &hit {
                    Some(take) if take.silent => "silent",
                    Some(_) => "verified",
                    None if track["backend"] == "unconfigured" => "substituted",
                    None if track["backend"] == "invalid_configuration"
                        || track["executable_available"] == false
                        || group["prompt_available"] == false =>
                    {
                        "unavailable"
                    }
                    None if external => "unverified",
                    None => "builtin",
                };
                let notes = p.request.notes.iter().enumerate().map(|(i,n)|json!({
                    "note":i,"tone_id":n.tone_id,"onset_s":n.onset_s,"release_s":n.release_s,
                    "slur":n.slur,"score_phones":n.phones,
                })).collect::<Vec<_>>();
                takes.push(json!({
                    "start_frame":p.start_frame,"frames":p.request.total_frames,
                    "digest":p.request.request_digest,"source":origin,"status":status,"notes":notes,
                    "worker":hit.and_then(|h|h.alignment),
                }));
            }
            group["phrases"] = Value::Array(takes);
            groups.push(group);
        }
        track["groups"] = Value::Array(groups);
        rows.push(track);
    }
    rows
}
