use super::*;
use anyhow::ensure;
use muz_gates::{
    AcousticCheckInput, StaticCheckInput, evaluate_acoustic_checks, evaluate_static_checks,
};
use muz_graph::GraphExecutor;
use muz_kernels::{builtin_device_specs, instantiate_kernel, write_wav_stereo};
use muz_perform::{allocate_voices, lower_part, lower_to_gestures};
use muz_score::CompiledWorkspace;
use muz_types::{
    AudioEdge, BusBinding, DeviceCategory, DeviceInstanceSpec, DeviceSpec, NodeId, SessionTopology,
    TrackBinding, VoiceMode,
};
use std::collections::BTreeMap;
fn ensure_renderable_topology(ws: &CompiledWorkspace) -> SessionTopology {
    let mut topo = ws.topology.clone();
    if topo.tracks.is_empty() && !ws.parts.is_empty() {
        let specs = builtin_device_specs();
        let find_spec = |type_id: &str, cat: DeviceCategory| -> DeviceSpec {
            specs
                .iter()
                .find(|s| s.type_id == type_id)
                .cloned()
                .unwrap_or(DeviceSpec {
                    type_id: type_id.to_owned(),
                    category: cat,
                    audio_in_channels: if cat == DeviceCategory::Instrument {
                        0
                    } else {
                        2
                    },
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: Vec::new(),
                    supports_exact_checkpoint: true,
                })
        };

        let mut next_id = topo
            .devices
            .iter()
            .map(|d| d.node_id.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);

        let master_node = if let Some(b) = topo.buses.iter().find(|b| b.bus_id == "master") {
            b.node_id
        } else {
            let id = NodeId(next_id);
            next_id += 1;
            topo.devices.push(DeviceInstanceSpec {
                node_id: id,
                path: "master".to_owned(),
                spec: find_spec("bus.stereo", DeviceCategory::BusFx),
                param_values: Vec::new(),
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.buses.push(BusBinding {
                bus_id: "master".to_owned(),
                node_id: id,
                insert_nodes: Vec::new(),
                output_bus: None,
                gain_db: 0.0,
                pan: 0.0,
            });
            id
        };

        for part_id in ws.parts.keys() {
            let inst_id = NodeId(next_id);
            next_id += 1;
            let is_drum = part_id.contains("drum");
            let type_id = if is_drum {
                "synth.drums"
            } else {
                "synth.studio"
            };
            let vm = ws
                .part_voice_modes
                .get(part_id)
                .cloned()
                .unwrap_or(VoiceMode::Poly);
            topo.devices.push(DeviceInstanceSpec {
                node_id: inst_id,
                path: format!("{part_id}.inst"),
                spec: find_spec(type_id, DeviceCategory::Instrument),
                param_values: Vec::new(),
                voice_mode: vm,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            topo.edges.push(AudioEdge {
                from: inst_id,
                to: master_node,
                gain_db: -3.0,
                is_sidechain: false,
            });
            topo.tracks.push(TrackBinding {
                track_id: part_id.clone(),
                part_id: Some(part_id.clone()),
                instrument_node: Some(inst_id),
                insert_nodes: Vec::new(),
                output_bus: "master".to_owned(),
                send_gain_db: -3.0,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            });
        }
    }
    topo
}

pub(super) fn execute(root: &Path, req: DaemonRequest) -> Result<DaemonResponse> {
    const RATE: u32 = 48000;
    let (path, section, preview) = match &req {
        DaemonRequest::ScanPlugins { search_dirs } => {
            return Ok(DaemonResponse::PluginScanCompleted {
                discovered_count: muz_plugins::scan_plugin_paths(
                    &search_dirs.iter().map(PathBuf::from).collect::<Vec<_>>(),
                )
                .len(),
            });
        }
        DaemonRequest::RenderTarget {
            path,
            section,
            preview,
            ..
        } => (path, section.as_deref(), *preview),
        DaemonRequest::RunGates { path, section } => (path, section.as_deref(), false),
        DaemonRequest::CheckTarget { path } => (path, None, false),
        _ => anyhow::bail!("worker.request"),
    };
    let (revision, ws) =
        crate::CollaborationStore::open(root)?.compile_snapshot(Path::new(path))?;
    let mut topo = ensure_renderable_topology(&ws);
    let mut parts = BTreeMap::new();
    for (id, part) in &ws.parts {
        let tones = lower_part(part, &topo.spine).map_err(anyhow::Error::msg)?;
        let voices = allocate_voices(&tones);
        parts.insert(id.clone(), (tones, voices));
    }
    let gates = matches!(req, DaemonRequest::RunGates { .. });
    let mut metrics = if gates || matches!(req, DaemonRequest::CheckTarget { .. }) {
        evaluate_static_checks(&StaticCheckInput {
            topology: &topo,
            parts: &ws.parts,
            performed: &parts,
            assertions: &ws.check_assertions,
            root_dir: &ws.root_dir,
        })
    } else {
        Vec::new()
    };
    if matches!(req, DaemonRequest::CheckTarget { .. }) {
        return Ok(DaemonResponse::GateReport { revision, metrics });
    }
    let mut nodes = BTreeMap::new();
    for track in &topo.tracks {
        if !track.mute
            && let (Some(node), Some(part)) = (
                track.instrument_node,
                track.part_id.as_ref().and_then(|id| parts.get(id)),
            )
        {
            nodes.insert(node, part);
        }
    }
    let mut plugin_host = muz_plugins::MainThreadHost::new();
    let mut plugin_handles = BTreeMap::new();
    let mut resolved_devices = BTreeMap::new();
    for device in &topo.devices {
        let resolved = muz_score::resolve_device_paths(device, &ws.root_dir);
        let is_ext = resolved
            .plugin_bundle_id
            .as_deref()
            .is_some_and(|s| !s.is_empty())
            || resolved.spec.category == DeviceCategory::ExternalPlugin;
        if is_ext && let Ok(handle) = plugin_host.load_device(&resolved) {
            plugin_handles.insert(device.node_id, handle);
        }
        resolved_devices.insert(device.node_id, resolved);
    }
    let _ = muz_plugins::resolve_external_automations(
        &mut plugin_host,
        &plugin_handles,
        &mut topo.automations,
    );
    let mut kernels: BTreeMap<NodeId, Box<dyn muz_rt::AudioKernel>> = BTreeMap::new();
    for device in &topo.devices {
        let resolved = resolved_devices
            .get(&device.node_id)
            .cloned()
            .unwrap_or_else(|| muz_score::resolve_device_paths(device, &ws.root_dir));
        if let Some(&handle) = plugin_handles.get(&device.node_id)
            && let Ok(mut hosted) = plugin_host.activate_in_mode(
                handle,
                muz_plugins::ActivationConfig {
                    sample_rate: RATE,
                    max_block_frames: 256,
                    offline: true,
                },
                device.node_id,
                0,
            )
        {
            hosted.set_meter_map(&topo.spine);
            kernels.insert(device.node_id, Box::new(hosted));
            continue;
        }
        let mut kernel = instantiate_kernel(&resolved, RATE)?;
        kernel.reset(RATE);
        kernels.insert(device.node_id, kernel);
    }
    let mut executor = GraphExecutor::new(&topo, kernels).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (from, start, end) = if let Some(section) = section {
        let plan = executor
            .graph()
            .plan_section_render(&topo.spine, section, RATE, preview)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        (plan.render_from_frame, plan.start_frame, plan.end_frame)
    } else {
        let tick = topo
            .spine
            .sections
            .last()
            .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
        (
            0,
            0,
            ((topo.spine.ticks_to_seconds(tick).0 + 0.25) * f64::from(RATE)).ceil() as u64,
        )
    };
    let mut stems = BTreeMap::new();
    // Buses named by an acoustic rule are measured under their bus ids.
    let bus_nodes: Vec<(String, NodeId)> = if gates {
        topo.buses
            .iter()
            .filter(|b| {
                b.bus_id != "master"
                    && topo
                        .gates
                        .iter()
                        .any(|g| g.target == b.bus_id && g.rules.iter().any(|r| !r.is_static()))
            })
            .map(|b| {
                let node = b.insert_nodes.last().copied().unwrap_or(b.node_id);
                (b.bus_id.clone(), node)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut bus_captures: BTreeMap<NodeId, (Vec<f32>, Vec<f32>)> = bus_nodes
        .iter()
        .map(|(_, node)| (*node, (Vec::new(), Vec::new())))
        .collect();
    let (left, right) = {
        let tempo = muz_perform::TempoMap::new(&topo.spine);
        let mut render = |at, frames, capture: bool| {
            executor.render_with_events_and_nodes(
                &tempo,
                RATE,
                at,
                frames,
                |node, slice, out| {
                    let (tones, voices) = nodes
                        .get(&node)
                        .map_or((&[][..], &[][..]), |p| (p.0.as_slice(), p.1.as_slice()));
                    out.extend(lower_to_gestures(
                        tones,
                        voices,
                        &topo.automations,
                        Some(node),
                        &topo.spine,
                        RATE,
                        slice.start_frame,
                        slice.frames,
                    ));
                },
                if capture { Some(&mut stems) } else { None },
                if capture && !bus_captures.is_empty() {
                    Some(&mut bus_captures)
                } else {
                    None
                },
            )
        };
        if from < start {
            render(from, (start - from) as usize, false);
        }
        render(start, (end - start) as usize, gates)
    };
    for (bus_id, node) in &bus_nodes {
        if let Some(buf) = bus_captures.remove(node).filter(|(l, _)| !l.is_empty()) {
            stems.insert(bus_id.clone(), buf);
        }
    }
    drop(executor);
    for handle in plugin_handles.into_values() {
        let _ = plugin_host.unload(handle);
    }
    if gates {
        metrics.extend(evaluate_acoustic_checks(&AcousticCheckInput {
            topology: &topo,
            section,
            sample_rate: RATE,
            master: (&left, &right),
            stems: &stems,
            references: &BTreeMap::new(),
        }));
        return Ok(DaemonResponse::GateReport { revision, metrics });
    }
    let DaemonRequest::RenderTarget { out_path, .. } = req else {
        unreachable!()
    };
    let path = PathBuf::from(out_path.unwrap_or_else(|| format!("{}.wav", topo.piece_name)));
    ensure!(
        path.extension().is_some_and(|s| s == "wav"),
        "render.extension"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("{}.tmp", crate::generate_ulid()));
    let result =
        write_wav_stereo(&temp, RATE, &left, &right).and_then(|_| std::fs::rename(&temp, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result?;
    Ok(DaemonResponse::RenderCompleted {
        out_path: path.to_string_lossy().into_owned(),
        frames: left.len() as u64,
        sample_rate: RATE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headless_jobs_compile_gate_scan_and_render() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("piece.mz");
        std::fs::write(
            &file,
            "piece test\nmeter 4/4\ntempo 120bpm\nform section_a:1\npart voice in section_a : Poly { score { | c4:w | } }\ncheck master: true_peak(< -1dBTP)\n",
        )?;
        let path = file.to_string_lossy().into_owned();
        let section = Some("section_a#1".to_owned());
        assert!(matches!(
            execute(
                dir.path(),
                DaemonRequest::CheckTarget { path: path.clone() }
            )?,
            DaemonResponse::GateReport { .. }
        ));
        assert!(
            matches!(execute(dir.path(),DaemonRequest::RunGates{path:path.clone(),section:section.clone()})?,DaemonResponse::GateReport{metrics,..} if !metrics.is_empty())
        );
        let wav = dir.path().join("out.wav");
        let response = execute(
            dir.path(),
            DaemonRequest::RenderTarget {
                path,
                section,
                out_path: Some(wav.to_string_lossy().into_owned()),
                preview: false,
                fresh: true,
            },
        )?;
        assert!(matches!(
            response,
            DaemonResponse::RenderCompleted {
                frames: 96000,
                sample_rate: 48000,
                ..
            }
        ));
        let bytes = std::fs::read(wav)?;
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(
            execute(
                dir.path(),
                DaemonRequest::ScanPlugins {
                    search_dirs: vec![dir.path().to_string_lossy().into_owned()]
                }
            )?,
            DaemonResponse::PluginScanCompleted {
                discovered_count: 0
            }
        );
        Ok(())
    }

    #[test]
    fn check_target_resolves_track_named_prosody_and_rejects_unknown_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("vocal_check.mz");
        std::fs::write(
            &file,
            r#"piece vocal_check
meter 4/4
tempo 120bpm
form verse:1

part lead_vox in verse#1 : Vocal(voice = "alto", mode = Melody) {
  score { | e4:e f4:e r:q r:h | }
  lyrics "a-bout"
}

track vocal = lead_vox -> vocal.synth() -> master

check vocal: prosody(max_phrase = 5.0s)
"#,
        )?;
        let source = std::fs::read_to_string(&file)?;
        let path = file.to_string_lossy().into_owned();
        let DaemonResponse::GateReport { metrics, .. } =
            execute(dir.path(), DaemonRequest::CheckTarget { path })?
        else {
            anyhow::bail!("expected GateReport");
        };
        let stress = metrics
            .iter()
            .find(|m| m.gate_id == "prosody.stress_meter" && m.target == "vocal")
            .expect("expected prosody.stress_meter for track `vocal`");
        assert_eq!(stress.severity, muz_types::GateSeverity::Warn);
        assert_eq!(stress.value, 1.0);

        // A check on a target that does not exist no longer compiles.
        let typo = dir.path().join("typo_check.mz");
        std::fs::write(
            &typo,
            format!("{source}check missing_trk: prosody(max_phrase = 5.0s)\n"),
        )?;
        let path = typo.to_string_lossy().into_owned();
        assert!(execute(dir.path(), DaemonRequest::CheckTarget { path }).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod S_checks_daemon_tests {
    use super::*;

    /// Acoustic rules on a bus are measured on that bus's output.
    #[test]
    fn run_gates_measures_acoustic_rules_on_buses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("bus_check.mz");
        std::fs::write(
            &file,
            r#"piece bus_check
tempo 120bpm
meter 4/4
form main:1

bus sub_bus = [fx.gain(gain_db = -1.0dB)] -> master

part p = score { | C4:q E4:q G4:q C5:q | }
track lead = p -> synth.studio() -> sub_bus

check sub_bus: true_peak(< -100dBTP), true_peak(> -100dBTP)
"#,
        )?;
        let path = file.to_string_lossy().into_owned();
        let DaemonResponse::GateReport { metrics, .. } = execute(
            dir.path(),
            DaemonRequest::RunGates {
                path,
                section: None,
            },
        )?
        else {
            panic!("expected a gate report");
        };
        let peaks: Vec<_> = metrics
            .iter()
            .filter(|m| m.gate_id == "true_peak" && m.target == "sub_bus")
            .collect();
        assert_eq!(peaks.len(), 2, "{metrics:#?}");
        assert!(peaks[0].value.is_finite() && peaks[0].value > -100.0);
        assert_eq!(peaks[0].severity, muz_types::GateSeverity::Fail);
        assert_eq!(peaks[1].severity, muz_types::GateSeverity::Pass);
        assert!(!metrics.iter().any(|m| m.gate_id == "target.unresolved"));
        Ok(())
    }
}
