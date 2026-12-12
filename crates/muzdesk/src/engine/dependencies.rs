//! Live graph identity beyond the source image. Never discover plugins here.
//! Both the desk and the worker can hash a bundle without mapping its code.
use anyhow::{Context, Result, ensure};
use muz_graph::identity::AUDIO_BUILD_ID;
use muz_plugins::{
    KeyswitchMode, PluginDeviceOptions, PluginFormat, VocalBackend, VocalCache,
    host::bundle_binary, locate_device_plugin, plan_vocal_phrases_for,
};
use muz_proto::live::PluginState;
use muz_render::{ensure_renderable_topology, file_sha256};
use muz_score::{CompiledWorkspace, resolve_device_paths};
use muz_types::{DeviceCategory, DeviceInstanceSpec, NodeId, SessionTopology};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(super) fn identify(ws: &CompiledWorkspace) -> Result<(String, BTreeMap<NodeId, PluginState>)> {
    identify_in_process(ws, &mut BTreeMap::new())
}

pub(super) fn identify_in_process(
    ws: &CompiledWorkspace,
    loaded: &mut BTreeMap<PathBuf, String>,
) -> Result<(String, BTreeMap<NodeId, PluginState>)> {
    let topo = ensure_renderable_topology(ws);
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &("mz-live-v1", AUDIO_BUILD_ID, &topo))?;
    // Also fence changes applied to compiled products without a source edit.
    for (id, part) in &ws.parts {
        serde_json::to_writer(
            &mut hash,
            &(id, &part.score, &part.performance, &part.voice_mode),
        )?;
        for voice in &part.section_voices {
            serde_json::to_writer(
                &mut hash,
                &(&voice.section_id, voice.span, &voice.voice_mode),
            )?;
        }
    }

    let mut plugins = BTreeMap::new();
    let mut binaries = BTreeMap::new();
    let mut assets = BTreeSet::new();
    for dev in &topo.devices {
        let resolved = resolve_device_paths(dev, &ws.source.root_dir);
        if resolved.is_external_plugin() {
            let fingerprint = plugin(&resolved, &mut binaries)
                .with_context(|| format!("identifying plugin {}", dev.path))?;
            serde_json::to_writer(&mut hash, &(dev.node_id, &fingerprint))?;
            let slot = PluginState {
                fingerprint,
                capture: None,
                dirty: false,
            };
            ensure!(
                plugins.insert(dev.node_id, slot).is_none(),
                "duplicate plugin node"
            );
        } else {
            for file in muz_kernels::device_asset_files(&resolved) {
                serde_json::to_writer(
                    &mut hash,
                    &(dev.node_id, file.as_os_str().as_encoded_bytes()),
                )?;
                assets.insert(file);
            }
        }
    }
    // Dynamic loaders may return a module that is already mapped even after
    // its file changes. Never attach the new fingerprint to that mapping.
    for (path, digest) in binaries {
        if let Some(old) = loaded.get(&path) {
            ensure!(
                old == &digest,
                "plugin binary changed, load the score in a new worker"
            );
        } else {
            loaded.insert(path, digest);
        }
    }
    native_assets(assets, &mut hash)?;
    if topo
        .devices
        .iter()
        .any(|d| d.spec.category == DeviceCategory::VocalSynth || d.spec.type_id == "vocal.synth")
    {
        vocals(ws, &topo, &mut hash)?;
    }
    Ok((format!("{:x}", hash.finalize()), plugins))
}

fn plugin(dev: &DeviceInstanceSpec, binaries: &mut BTreeMap<PathBuf, String>) -> Result<String> {
    let resolved = locate_device_plugin(dev)?;
    let module = bundle_binary(&resolved.path)
        .context("missing plugin binary")?
        .canonicalize()?;
    let binary = match binaries.entry(module.clone()) {
        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
        std::collections::btree_map::Entry::Vacant(entry) => entry.insert(file_sha256(&module)?),
    };
    let opts = PluginDeviceOptions::from_instance(dev, &resolved);
    let state = if let Some(text) = opts.state_nih_json.as_deref().filter(|s| !s.is_empty()) {
        Some(muz_plugins::encode_nih_plug_state(text))
    } else {
        opts.state_path
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
            .map(muz_plugins::read_state_file)
            .transpose()?
    };
    let state = state.map(|s| <[u8; 32]>::from(Sha256::digest(s)));
    // None is the host's first-class selector for this exact module.
    // Enumerating the actual ID here would run third-party code.
    let mut hash = Sha256::new();
    serde_json::to_writer(
        &mut hash,
        &(
            "mz-live-plugin-v1",
            dev,
            module.as_os_str().as_encoded_bytes(),
            binary,
            match resolved.format {
                PluginFormat::Clap => "clap",
                PluginFormat::Vst3 => "vst3",
            },
            resolved.plugin_id,
            state,
            opts.params,
            opts.param_values,
            opts.native_params,
            opts.offline_render,
            opts.legato_notes,
            opts.bend_range.up.to_bits(),
            opts.bend_range.down.to_bits(),
            opts.keyswitch_mode == KeyswitchMode::Latched,
        ),
    )?;
    Ok(format!("{:x}", hash.finalize()))
}

// Reuse a content digest only across adjacent loads on the same control
// thread, using the same file-identity fields as muz_render::asset_source_digest.
#[cfg(unix)]
type Stamp = (u64, u64, u64, i64, i64, i64, i64);
#[cfg(unix)]
thread_local! {
    static ASSETS: std::cell::RefCell<BTreeMap<PathBuf, (Stamp, String)>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

fn native_assets(paths: BTreeSet<PathBuf>, hash: &mut Sha256) -> Result<()> {
    #[cfg(unix)]
    let mut previous = ASSETS.take();
    for path in paths {
        // Keep missing samples missing. Preparation owns their normal
        // silence warnings and may still be able to render the graph.
        let digest = asset(
            &path,
            #[cfg(unix)]
            &mut previous,
        )
        .map_err(|error| error.raw_os_error());
        serde_json::to_writer(&mut *hash, &(path.as_os_str().as_encoded_bytes(), digest))?;
    }
    Ok(())
}

fn asset(
    path: &Path,
    #[cfg(unix)] previous: &mut BTreeMap<PathBuf, (Stamp, String)>,
) -> std::io::Result<String> {
    let m = path.metadata()?;
    if !m.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let stamp = (
            m.dev(),
            m.ino(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        );
        // Re-read small inputs such as SFZ manifests even on coarse clocks.
        let digest = match previous.remove(path) {
            Some((old, digest)) if old == stamp && m.len() >= 65536 => digest,
            _ => file_sha256(path)?,
        };
        ASSETS.with_borrow_mut(|map| map.insert(path.to_owned(), (stamp, digest.clone())));
        Ok(digest)
    }
    #[cfg(not(unix))]
    file_sha256(path)
}

fn vocals(ws: &CompiledWorkspace, topo: &SessionTopology, hash: &mut Sha256) -> Result<()> {
    let plan = muz_perform::PerformancePlan::new(ws, topo);
    let root = Some(ws.source.root_dir.as_path());
    let resolution = VocalBackend::try_resolve_for_piece(root);
    let cache = VocalCache::open_default_configured();
    for tr in &topo.tracks {
        let Some(dev) = topo.devices.iter().find(|d| {
            Some(d.node_id) == tr.instrument_node
                && (d.spec.category == DeviceCategory::VocalSynth
                    || d.spec.type_id == "vocal.synth")
        }) else {
            continue;
        };
        let Some(realization) = plan.track(&tr.track_id) else {
            continue;
        };
        let Ok(part) = realization.performed() else {
            continue;
        };
        if part.tones.is_empty() {
            continue;
        }
        let Ok((requests, _)) = muz_workspace::build_vocal_synth_requests_canonical(
            ws,
            &realization.written().score.part_id,
            Some(dev),
            &part.tones,
            topo,
        ) else {
            serde_json::to_writer(&mut *hash, &(dev.node_id, "no vocal requests"))?;
            continue;
        };
        for req in requests {
            serde_json::to_writer(&mut *hash, &(dev.node_id, &req))?;
            let preview = || -> Option<Vec<_>> {
                let backend = &resolution.as_ref().ok()?.backend;
                let cache = cache.as_ref().ok()?;
                let identity = backend.identity(&req.voice_id, root).ok()?;
                let mut keys = vec![(identity.digest.clone(), None)];
                if matches!(backend, VocalBackend::Command { .. }) {
                    for phrase in plan_vocal_phrases_for(&req, &identity).ok()? {
                        let audio = cache.phrase_audio_digest(&phrase);
                        keys.push((phrase.request.request_digest, audio));
                    }
                }
                Some(keys)
            };
            // No generated phrase means the live host uses a preview.
            // Missing configuration is also distinct from a cache hit.
            serde_json::to_writer(&mut *hash, &preview())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_score::{CompileSession, compile_target};
    use std::fs;
    use std::sync::Arc;

    fn source(dir: &Path, instrument: &str, insert: &str) -> CompiledWorkspace {
        let path = dir.join("piece.mz");
        fs::write(
            &path,
            format!(
                r#"piece dependency_test
meter 4/4
tempo 120bpm
form main:1
part lead : Poly {{ score {{ | c4:w | }} }}
track keys = lead -> {instrument} -> {insert}master @ -12dB
"#
            ),
        )
        .unwrap();
        compile_target(&path).unwrap()
    }

    #[test]
    fn plugin_identity_reads_the_module_selector_and_state_without_loading() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let module = dir.path().join("unit.clap");
        let state = dir.path().join("preset.state");
        fs::write(&module, b"not a plugin")?;
        fs::write(&state, b"preset abc")?;
        let ws = source(
            dir.path(),
            "synth.studio()",
            r#"[plugin("unit.clap", { state: "preset.state" })] -> "#,
        );
        let node = ws.topology.tracks[0].insert_nodes[0];
        let original = identify(&ws)?;
        let image = ws.source.image();
        let copy = CompileSession::new().compile_image(&image).unwrap();
        assert_eq!(original, identify(&copy)?);
        assert!(original.1[&node].capture.is_none());
        assert!(!original.1[&node].dirty);

        fs::write(&module, b"new contents")?;
        let replaced = identify(&ws)?;
        assert_ne!(original.0, replaced.0);
        assert_ne!(original.1, replaced.1);
        fs::write(&state, b"preset xyz")?;
        let edited = identify(&ws)?;
        assert_ne!(replaced.1, edited.1);
        let mut selected = ws.clone();
        let select = |ws: &mut CompiledWorkspace, id: &str| {
            let dev = Arc::make_mut(&mut ws.topology)
                .devices
                .iter_mut()
                .find(|d| d.node_id == node)
                .unwrap();
            dev.asset_path = Some("unit.clap".into());
            dev.plugin_bundle_id = Some(id.into());
        };
        select(&mut selected, "one");
        let one = identify(&selected)?;
        select(&mut selected, "two");
        assert_ne!(one.1, identify(&selected)?.1);
        assert_eq!(selected.source.image(), image);
        fs::remove_file(&state)?;
        assert!(identify(&ws).is_err());
        Ok(())
    }

    #[test]
    fn missing_native_audio_still_has_an_identity_and_edits_invalidate_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tone.wav");
        let mut ws = source(
            dir.path(),
            r#"sampler.zones([{ path: "tone.wav", root: A3, lokey: C0, hikey: C8, gain_db: 0dB }])"#,
            "",
        );
        let missing = identify(&ws)?;
        fs::write(&path, b"one")?;
        let before = identify(&ws)?;
        assert_ne!(missing, before);
        assert_eq!(before, identify(&ws)?);
        fs::write(&path, b"two")?;
        assert_ne!(before, identify(&ws)?);
        let image = ws.source.image();
        let prior = identify(&ws)?;
        Arc::make_mut(ws.parts.get_mut("lead").unwrap())
            .score
            .events
            .clear();
        assert_ne!(prior, identify(&ws)?);
        assert_eq!(image, ws.source.image());
        Ok(())
    }
}
