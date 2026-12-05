//! Live multi-threaded audio synthesis engine (`DeskAudioEngine`) decoupled from
//! the audio output sink via an `rtrb` SPSC ring buffer and `muz_rt::PcmRingCursors`.
//!
//! - When `silent == false`: opens `cpal` default output device; callback only pops
//!   from the SPSC ring (zero allocation, zero locks).
//! - When `silent == true`: runs [`NullSink`] draining 480-frame blocks at real-time
//!   48kHz pace without ever touching `cpal` or `/dev/snd`.

mod profile;
pub use profile::{DeskBlockProfile, profile_workspace};

use crate::player::{BounceClip, BouncePlayer};
use crate::rt_sched::{RealtimeScheduling, promote_current_thread};
use crate::state::AbxSide;
use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use muz_graph::{AuditionCache, GraphExecutor, LiveMixOverride};
use muz_kernels::{GainKernel, StudioSynthKernel, builtin_device_specs, instantiate_kernel};
use muz_perform::{GestureSchedule, PerformedPart, PerformedTone, lower_part_performed};
use muz_plugins::vocal_runner::{
    VocalBackendResolution, VocalFallbackReason, mix_vocal_renders, synthesize_vocals_builtin,
    synthesize_vocals_cached_or_preview_for_piece, synthesize_vocals_resolved_for_piece,
};
use muz_plugins::{
    ActivationConfig, MainThreadHost, PluginHandle, VocalAudioBuffer, VocalPlaybackKernel,
    VocalRenderOutput, resolve_external_automations,
};
use muz_proto::{ShmTelemetrySnapshot, VocalSynthRequest};
use muz_rt::{AudioBlock, AudioKernel, PcmRingCursors, SnapshotBlob, SnapshotError};
use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str, compile_target};
use muz_types::{
    AudioEdge, AutomationSegment, BusBinding, CANONICAL_PPQ, DefId, DeviceCategory,
    DeviceInstanceSpec, DeviceSpec, FormSpine, GestureEvent, GestureKind, NodeId, ParamIdx,
    ParamScale, RenderHorizon, ScoreTick, Seconds, SessionTopology, TickSpan, TrackBinding,
    TransportSlice, VoiceMode,
};
use muz_workspace::{
    CANONICAL_VOCAL_SAMPLE_RATE, TelemetryShmWriter, build_vocal_synth_request,
    build_vocal_synth_requests, vocal_piece_frames, xdg_runtime_dir,
};
#[cfg(test)]
use muz_workspace::{DEFAULT_VOCAL_VIBRATO_DELAY_S, DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS};
use rune::Waker;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
pub const ENGINE_BLOCK_FRAMES: usize = 256;
pub const RING_CAPACITY_FRAMES: usize = 4096;

/// Frames the producer keeps queued beyond one output callback, so a callback that arrives
/// a little early still finds its audio.
pub const RING_SLACK_FRAMES: usize = 2 * ENGINE_BLOCK_FRAMES;
/// Output callback size assumed until the sink has asked for audio once.
pub const RING_ASSUMED_CALLBACK_FRAMES: usize = 512;

/// Queue depth the producer fills the output ring to: the largest callback the sink has
/// asked for plus [`RING_SLACK_FRAMES`], rounded up to whole engine blocks. Everything
/// queued is monitoring latency, so the ring is never kept full for its own sake.
pub fn ring_target_fill_frames(callback_frames: usize) -> usize {
    (callback_frames.max(1) + RING_SLACK_FRAMES)
        .div_ceil(ENGINE_BLOCK_FRAMES)
        .saturating_mul(ENGINE_BLOCK_FRAMES)
        .min(RING_CAPACITY_FRAMES)
}

/// Length of the glide that replaces a bare step when a continuous device parameter is
/// moved live.
pub const LIVE_PARAM_RAMP_SECONDS: f64 = 0.02;

/// Gesture for a live device-parameter move. Continuous parameters glide to the new value
/// over [`LIVE_PARAM_RAMP_SECONDS`] so a knob drag does not zipper; stepped and boolean
/// parameters, and parameters the topology does not describe, switch at once.
pub fn live_param_gesture(
    scale: Option<ParamScale>,
    param: ParamIdx,
    value: f32,
    sample_rate: u32,
) -> GestureKind {
    match scale {
        Some(ParamScale::Linear { .. } | ParamScale::LogHz { .. } | ParamScale::Decibel { .. }) => {
            GestureKind::ParamLinearRamp {
                param,
                target: value,
                duration_frames: ((LIVE_PARAM_RAMP_SECONDS * f64::from(sample_rate)).round()
                    as u32)
                    .max(1),
            }
        }
        Some(ParamScale::Stepped { .. } | ParamScale::Boolean) | None => {
            GestureKind::ParamSet { param, value }
        }
    }
}

/// Embedded fallback score (`examples/centrifuge_band.mz`) used when launched without
/// a project path and no local `.mz` files exist on disk.
pub const EMBEDDED_CENTRIFUGE: &str = include_str!("../../../examples/centrifuge_band.mz");

/// Compile a resolved concrete `.mz` file or piece directory (falling back to the
/// embedded `examples/centrifuge_band.mz` piece when `target` is `None` or fails).
pub fn compile_concrete_target(
    target: Option<&Path>,
    status_override: Option<String>,
) -> (CompiledWorkspace, Option<PathBuf>, String) {
    if let Some(p) = target {
        let has_mz = if p.is_file() {
            p.extension().is_some_and(|e| e == "mz")
        } else if p.is_dir() {
            crate::library::is_piece_dir(p) || crate::library::dir_has_direct_mz(p)
        } else {
            false
        };
        if has_mz {
            let short_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("piece.mz");
            match compile_target(p) {
                Ok(ws) if !ws.topology.spine.sections.is_empty() => {
                    let root = if p.is_file() {
                        p.parent().unwrap_or(p).to_path_buf()
                    } else {
                        p.to_path_buf()
                    };
                    let msg = status_override.unwrap_or_else(|| format!("Loaded {short_name}"));
                    return (ws, Some(root), msg);
                }
                Ok(ws) => {
                    let root = if p.is_file() {
                        p.parent().unwrap_or(p).to_path_buf()
                    } else {
                        p.to_path_buf()
                    };
                    let msg = status_override
                        .unwrap_or_else(|| format!("Loaded {short_name} (empty form)"));
                    return (ws, Some(root), msg);
                }
                Err(diags) => {
                    let err_msg = diags
                        .first()
                        .map(|d| d.message.clone())
                        .unwrap_or_else(|| "compile failed".into());
                    let fallback = compile_embedded_centrifuge();
                    return (
                        fallback,
                        Some(if p.is_file() {
                            p.parent().unwrap_or(p).to_path_buf()
                        } else {
                            p.to_path_buf()
                        }),
                        format!("Compile error in {short_name}: {err_msg}"),
                    );
                }
            }
        } else {
            let short_name = p.file_name().and_then(|n| n.to_str()).unwrap_or("folder");
            let fallback = compile_embedded_centrifuge();
            let root = if p.is_dir() {
                Some(p.to_path_buf())
            } else {
                p.parent().map(Path::to_path_buf)
            };
            return (
                fallback,
                root,
                format!("No .mz in {short_name}; loaded demo piece"),
            );
        }
    }

    let ws = compile_embedded_centrifuge();
    (ws, None, "Loaded embedded centrifuge_band.mz".into())
}

/// Resolve and compile the target `.mz` workspace:
/// 1. Explicit `path` if provided (supports single `.mz` file, piece dir with
///    `spine.mz`/`piece.mz`/`song.mz`, or a multi-piece library directory).
/// 2. `default_library` in `$XDG_CONFIG_HOME/mz/desk.toml`.
/// 3. `$MUZ_LIBRARY`.
/// 4. Current working directory if it is a piece.
/// 5. `examples/centrifuge_band.mz` on disk if present.
/// 6. Embedded `examples/centrifuge_band.mz` compiled in-memory.
pub fn compile_default_or_target(
    path: Option<&Path>,
) -> (CompiledWorkspace, Option<PathBuf>, String) {
    let cfg = crate::library::DeskConfig::load();
    let env_lib = crate::library::env_library_var();
    let cwd = std::env::current_dir().ok();
    let resolved =
        crate::library::resolve_launch_target(path, &cfg, env_lib.as_deref(), cwd.as_deref());
    compile_concrete_target(resolved.compile_target.as_deref(), resolved.status_hint)
}

pub fn compile_embedded_centrifuge() -> CompiledWorkspace {
    compile_source_str("examples/centrifuge_band.mz", EMBEDDED_CENTRIFUGE)
        .or_else(|_| {
            // Compatibility bridge until `check` top-level syntax lands from `lang-parity`.
            let compat = EMBEDDED_CENTRIFUGE.replace("\ncheck ", "\ngate ");
            compile_source_str("examples/centrifuge_band.mz", &compat)
        })
        .expect("embedded examples/centrifuge_band.mz must compile cleanly")
}

/// Normalize device type names to builtin `DeviceSpec`s and ensure tracks + master bus exist.
pub fn ensure_renderable_topology(ws: &CompiledWorkspace) -> SessionTopology {
    let mut topo = ws.topology.clone();
    let specs = builtin_device_specs();
    let find_spec = |type_id: &str, cat: DeviceCategory| -> DeviceSpec {
        let canonical = match type_id {
            "hp" => "fx.hp",
            "lp" => "fx.lp",
            "bp" => "fx.bp",
            "comp" => "fx.comp",
            "amp.crunch" => "fx.amp_crunch",
            "gain" => "fx.gain",
            "reverb" => "fx.reverb",
            "delay" => "fx.delay",
            "eq" => "fx.eq",
            other => other,
        };
        specs
            .iter()
            .find(|s| s.type_id == canonical || s.type_id == type_id)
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

    // Enrich any device specs whose params list is empty using builtin specs
    for dev in &mut topo.devices {
        if dev.spec.params.is_empty() {
            let builtin = find_spec(&dev.spec.type_id, dev.spec.category);
            if !builtin.params.is_empty() {
                dev.spec.params = builtin.params;
            }
        }
    }

    if topo.tracks.is_empty() && !ws.parts.is_empty() {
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
            let is_drum = part_id.contains("drum") || part_id.contains("kit");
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

    apply_extra_sends_and_bus_pan(&mut topo);
    topo
}

fn apply_extra_sends_and_bus_pan(topo: &mut SessionTopology) {
    let bus_nodes: BTreeMap<String, NodeId> = topo
        .buses
        .iter()
        .map(|b| (b.bus_id.clone(), b.node_id))
        .collect();
    for tr in &topo.tracks {
        let Some(from_node) = tr.insert_nodes.last().copied().or(tr.instrument_node) else {
            continue;
        };
        for send in &tr.extra_sends {
            let Some(&target_bus_node) = bus_nodes.get(&send.bus_id) else {
                continue;
            };
            let send_dev_path = format!("{}.send.{}", tr.track_id, send.bus_id);
            let already_present = topo
                .edges
                .iter()
                .any(|e| !e.is_sidechain && e.from == from_node && e.to == target_bus_node)
                || topo.devices.iter().any(|d| d.path == send_dev_path);
            if !already_present {
                let effective_gain_db = if send.pre_fader {
                    send.gain_db
                } else {
                    send.gain_db + tr.send_gain_db
                };
                topo.edges.push(AudioEdge {
                    from: from_node,
                    to: target_bus_node,
                    gain_db: effective_gain_db,
                    is_sidechain: false,
                });
            }
        }
    }

    for bus in &topo.buses {
        let pan_node = bus.insert_nodes.last().copied().unwrap_or(bus.node_id);
        if bus.pan.is_finite()
            && bus.pan.abs() > 1e-6
            && let Some(dev) = topo.devices.iter_mut().find(|d| d.node_id == pan_node)
            && dev.spec.type_id == "bus.stereo"
        {
            let clamped = bus.pan.clamp(-1.0, 1.0);
            if let Some((_, val)) = dev
                .param_values
                .iter_mut()
                .find(|(idx, _)| *idx == ParamIdx(1))
            {
                *val = clamped;
            } else {
                dev.param_values.push((ParamIdx(1), clamped));
            }
        }
    }
}

/// Real-time adapter around `VocalPlaybackKernel` that silences output while
/// `mz desk` transport is paused (e.g. during live QWERTY auditioning on a fixed frame).
struct DeskVocalKernel {
    inner: VocalPlaybackKernel,
    playing: Arc<AtomicBool>,
}

impl SnapshotBlob for DeskVocalKernel {
    fn snapshot_byte_len(&self) -> usize {
        self.inner.snapshot_byte_len()
    }

    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        self.inner.write_snapshot(sample_rate, dst)
    }

    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.inner.read_snapshot(sample_rate, src)
    }
}

impl AudioKernel for DeskVocalKernel {
    fn node_id(&self) -> NodeId {
        self.inner.node_id()
    }

    fn horizon(&self) -> RenderHorizon {
        self.inner.horizon()
    }

    fn reset(&mut self, sample_rate: u32) {
        self.inner.reset(sample_rate);
    }

    fn process(
        &mut self,
        transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) {
        if !self.playing.load(Ordering::Relaxed) {
            for out in audio.outputs.iter_mut() {
                let n = audio.frames.min(out.len());
                out[..n].fill(0.0);
            }
            return;
        }
        self.inner.process(transport, events, audio);
    }
}

fn is_external_plugin_device(dev: &DeviceInstanceSpec) -> bool {
    dev.plugin_bundle_id
        .as_deref()
        .is_some_and(|s| !s.is_empty())
        || dev.spec.category == DeviceCategory::ExternalPlugin
        || dev.spec.type_id.starts_with("plugin.")
        || dev.spec.type_id == "plugin"
}

fn plugin_reference_label(dev: &DeviceInstanceSpec) -> &str {
    dev.plugin_bundle_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| dev.asset_path.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&dev.spec.type_id)
}

/// Minimum ring-out window past score end before silence-detection sleeps live playback.
const LIVE_TAIL_MIN_SECS: f64 = 0.25;
/// Continuous quiet duration below `LIVE_TAIL_SILENCE_PEAK` required to auto-stop live ring-out.
const LIVE_TAIL_SILENCE_HOLD_SECS: f64 = 0.60;
/// Peak floor for auto-sleeping live playback ring-out (-80 dBFS).
const LIVE_TAIL_SILENCE_PEAK: f32 = 1e-4;
/// Safety cap so infinite-feedback effects eventually sleep (extended if declared `tail` is longer).
const LIVE_TAIL_MAX_SECS: f64 = 30.0;
/// Default offline tail ceiling for Render & Play / Freeze when a piece does not declare `tail`.
const OFFLINE_DEFAULT_TAIL_SECS: f64 = 4.5;
const OFFLINE_TAIL_SILENCE_SECS: f64 = 0.5;
const OFFLINE_TAIL_SILENCE_PEAK: f32 = 0.000_031_622_777; // -90 dBFS

fn explicit_tail_seconds(topo: &SessionTopology) -> Option<f64> {
    topo.spine.tail_s.filter(|t| t.is_finite() && *t >= 0.0)
}

pub(crate) fn build_vocal_synth_requests_for_track(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    _sample_rate: u32,
    topo: &SessionTopology,
) -> Result<Vec<VocalSynthRequest>> {
    let total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);
    build_vocal_synth_requests(
        ws,
        part_id,
        dev,
        tones,
        CANONICAL_VOCAL_SAMPLE_RATE,
        total_frames,
    )
}

#[allow(dead_code)]
pub(crate) fn build_vocal_synth_request_for_track(
    ws: &CompiledWorkspace,
    part_id: &str,
    dev: Option<&DeviceInstanceSpec>,
    tones: &[PerformedTone],
    _sample_rate: u32,
    topo: &SessionTopology,
) -> Result<VocalSynthRequest> {
    let total_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);
    build_vocal_synth_request(
        ws,
        part_id,
        dev,
        tones,
        CANONICAL_VOCAL_SAMPLE_RATE,
        total_frames,
    )
}

/// Synthesize all vocal tracks in `ws` off the UI thread (warming the shared 48 kHz
/// disk `VocalCache` so reloading the audio engine and CLI renders share the exact
/// synthesized audio immediately).
pub fn synthesize_workspace_vocals_offline(
    ws: &CompiledWorkspace,
    _sample_rate: u32,
    fresh: bool,
) -> Result<usize> {
    let topo = ensure_renderable_topology(ws);
    let dev_by_id: BTreeMap<NodeId, _> = topo.devices.iter().map(|d| (d.node_id, d)).collect();
    let total_frames = vocal_piece_frames(&topo, CANONICAL_VOCAL_SAMPLE_RATE);
    let mut synthesized_tracks = 0usize;
    for tr in &topo.tracks {
        let Some(nid) = tr.instrument_node else {
            continue;
        };
        let Some(dev) = dev_by_id.get(&nid) else {
            continue;
        };
        if dev.spec.category != DeviceCategory::VocalSynth {
            continue;
        }
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(part) = ws.parts.get(part_id) else {
            continue;
        };
        let perf = ws.part_performance.get(part_id);
        let performed = lower_part_performed(part, perf, &topo.spine)
            .map_err(|e| anyhow::anyhow!("vocal lower failed for `{part_id}`: {e}"))?;
        let reqs = build_vocal_synth_requests(
            ws,
            part_id,
            Some(dev),
            &performed.tones,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
        )?;
        let has_lyrics = performed.tones.iter().any(|t| !t.lyric.trim().is_empty())
            || !part.syllables.is_empty();
        let mut dummy_warnings = Vec::new();
        let _ = synthesize_desk_vocal_requests(
            part_id,
            Some(&ws.root_dir),
            &reqs,
            has_lyrics,
            fresh,
            CANONICAL_VOCAL_SAMPLE_RATE,
            total_frames,
            false,
            &mut dummy_warnings,
        )?;
        synthesized_tracks += 1;
    }
    Ok(synthesized_tracks)
}

#[allow(clippy::too_many_arguments)]
fn synthesize_desk_vocal_requests(
    part_id: &str,
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    has_lyrics: bool,
    fresh: bool,
    sample_rate: u32,
    total_frames: u64,
    fallback_to_builtin_on_err: bool,
    warnings: &mut Vec<String>,
) -> Result<VocalRenderOutput> {
    let mut outputs = Vec::with_capacity(requests.len());
    let mut last_resolution: Option<VocalBackendResolution> = None;
    let mut fell_back_on_error = false;
    for req in requests {
        match synthesize_vocals_resolved_for_piece(req, piece_root, None, fresh) {
            Ok((out, res)) => {
                last_resolution = Some(res);
                outputs.push(out);
            }
            Err(err) if fallback_to_builtin_on_err && err.is_backend_failure() => {
                if !fell_back_on_error {
                    let msg = format!(
                        "external vocal backend failed for `{part_id}` ({err}); falling back to built-in formant synth"
                    );
                    eprintln!("warning[desk:vocal]: {msg}");
                    warnings.push(msg);
                    fell_back_on_error = true;
                }
                let out = synthesize_vocals_builtin(req, None, fresh)
                    .map_err(|e| anyhow::anyhow!("built-in vocal fallback failed: {e}"))?;
                outputs.push(out);
            }
            Err(err) => return Err(anyhow::anyhow!("vocal synthesis failed: {err}")),
        }
    }
    let mixed = mix_vocal_renders(outputs, sample_rate, total_frames);
    if !fell_back_on_error
        && let Some(res) = last_resolution.as_ref()
        && let Some(VocalFallbackReason::UnconfiguredBackend { checked_config }) =
            res.builtin_fallback_reason(&mixed, has_lyrics)
    {
        let checked = checked_config
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~/.config/mz/vocals.json".to_owned());
        let msg = format!(
            "part `{part_id}` fell back to built-in formant synth (no external vocal backend configured; checked `{checked}`) — set $MZ_VOCAL_BACKEND or configure ~/.config/mz/vocals.json"
        );
        eprintln!("warning[desk:vocal]: {msg}");
        warnings.push(msg);
    }
    Ok(mixed)
}

fn load_desk_vocal_requests_cached_or_preview(
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    sample_rate: u32,
    total_frames: u64,
) -> Result<VocalRenderOutput> {
    let mut outputs = Vec::with_capacity(requests.len());
    for req in requests {
        let out = synthesize_vocals_cached_or_preview_for_piece(req, piece_root, None)
            .map_err(|e| anyhow::anyhow!("cached vocal preview failed: {e}"))?;
        outputs.push(out);
    }
    Ok(mix_vocal_renders(outputs, sample_rate, total_frames))
}

#[allow(clippy::too_many_arguments)]
fn instantiate_desk_kernels(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    lowered_by_inst: &BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
    sample_rate: u32,
    offline_render: bool,
    playing_flag: Option<Arc<AtomicBool>>,
    plugin_host: &mut MainThreadHost,
    plugin_handles: &mut BTreeMap<NodeId, PluginHandle>,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<NodeId, Box<dyn AudioKernel>>> {
    let instrument_nodes: BTreeSet<NodeId> = topo
        .tracks
        .iter()
        .filter_map(|t| t.instrument_node)
        .collect();
    let track_by_inst: BTreeMap<NodeId, &TrackBinding> = topo
        .tracks
        .iter()
        .filter_map(|t| t.instrument_node.map(|n| (n, t)))
        .collect();
    let total_vocal_frames = vocal_piece_frames(topo, CANONICAL_VOCAL_SAMPLE_RATE);

    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for dev in &topo.devices {
        let resolved_dev = muz_score::resolve_device_paths(dev, &ws.root_dir);
        if is_external_plugin_device(&resolved_dev) {
            let is_inst =
                instrument_nodes.contains(&dev.node_id) || dev.spec.audio_in_channels == 0;
            let cfg = ActivationConfig {
                sample_rate,
                max_block_frames: ENGINE_BLOCK_FRAMES as u32,
                offline: offline_render,
            };
            match plugin_host.load_device(&resolved_dev) {
                Ok(handle) => match plugin_host.activate_in_mode(handle, cfg, dev.node_id, 0) {
                    Ok(mut hosted) => {
                        hosted.set_meter_map(&topo.spine);
                        hosted.reset(sample_rate);
                        plugin_handles.insert(dev.node_id, handle);
                        kernels.insert(dev.node_id, Box::new(hosted));
                        continue;
                    }
                    Err(err) => {
                        let _ = plugin_host.unload(handle);
                        let msg = format!(
                            "external plugin `{}` on `{}` failed to activate ({err}); using fallback",
                            plugin_reference_label(dev),
                            dev.path
                        );
                        eprintln!("warning[desk:plugin]: {msg}");
                        warnings.push(msg);
                    }
                },
                Err(err) => {
                    let msg = format!(
                        "external plugin `{}` on `{}` unavailable ({err}); using fallback",
                        plugin_reference_label(dev),
                        dev.path
                    );
                    eprintln!("warning[desk:plugin]: {msg}");
                    warnings.push(msg);
                }
            }
            let mut fallback: Box<dyn AudioKernel> = if is_inst {
                Box::new(StudioSynthKernel::new(dev.node_id, sample_rate))
            } else {
                Box::new(GainKernel::new(dev.node_id, 1.0))
            };
            fallback.reset(sample_rate);
            kernels.insert(dev.node_id, fallback);
            continue;
        }

        if (dev.spec.type_id == "vocal.synth" || dev.spec.category == DeviceCategory::VocalSynth)
            && let Some(tr) = track_by_inst.get(&dev.node_id)
            && let Some(part_id) = tr.part_id.as_deref()
            && let Some((tones, _)) = lowered_by_inst.get(&dev.node_id)
            && !tones.is_empty()
        {
            let has_lyrics = tones.iter().any(|t| !t.lyric.trim().is_empty())
                || ws
                    .parts
                    .get(part_id)
                    .is_some_and(|p| !p.syllables.is_empty());
            match build_vocal_synth_requests(
                ws,
                part_id,
                Some(dev),
                tones,
                CANONICAL_VOCAL_SAMPLE_RATE,
                total_vocal_frames,
            )
            .and_then(|reqs| {
                if offline_render {
                    synthesize_desk_vocal_requests(
                        part_id,
                        Some(&ws.root_dir),
                        &reqs,
                        has_lyrics,
                        false,
                        CANONICAL_VOCAL_SAMPLE_RATE,
                        total_vocal_frames,
                        muz_plugins::vocal_runner::VocalFallbackPolicy::from_env().allows_builtin(),
                        warnings,
                    )
                } else {
                    load_desk_vocal_requests_cached_or_preview(
                        Some(&ws.root_dir),
                        &reqs,
                        CANONICAL_VOCAL_SAMPLE_RATE,
                        total_vocal_frames,
                    )
                }
            })
            .and_then(|out| {
                VocalAudioBuffer::from_render_resampled(out, sample_rate)
                    .map_err(|e| anyhow::anyhow!("vocal buffer failed: {e}"))
            }) {
                Ok(buf) => {
                    let inner = VocalPlaybackKernel::new(dev.node_id, Arc::new(buf));
                    let mut kernel: Box<dyn AudioKernel> = match &playing_flag {
                        Some(flag) => Box::new(DeskVocalKernel {
                            inner,
                            playing: flag.clone(),
                        }),
                        None => Box::new(inner),
                    };
                    kernel.reset(sample_rate);
                    kernels.insert(dev.node_id, kernel);
                    continue;
                }
                Err(err) => {
                    let msg = format!(
                        "vocal synthesis unavailable for `{part_id}` ({err}); using builtin synth"
                    );
                    eprintln!("warning[desk:vocal]: {msg}");
                    warnings.push(msg);
                }
            }
        }

        let mut k = instantiate_kernel(&resolved_dev, sample_rate)?;
        k.reset(sample_rate);
        kernels.insert(dev.node_id, k);
    }
    Ok(kernels)
}

/// Earliest `ScoreTick` across all parts that has a sounding event (aligned to its section start
/// if it is in the first bar of that section, otherwise the event tick itself). Returns 0 if empty.
pub fn first_sounding_tick(ws: &CompiledWorkspace) -> ScoreTick {
    let mut earliest: Option<ScoreTick> = None;
    for part in ws.parts.values() {
        for ev in &part.events {
            let ScoreEvent::Voicing { at, tones, .. } = ev;
            if !tones.is_empty() {
                earliest = Some(match earliest {
                    Some(cur) if cur <= *at => cur,
                    _ => *at,
                });
            }
        }
    }
    let Some(tick) = earliest else {
        return ScoreTick::ZERO;
    };
    // Snap to section start if within the first bar of that section so PLAY starts cleanly on a downbeat.
    for sec in &ws.topology.spine.sections {
        if tick >= sec.span.start && tick < sec.span.end {
            if tick.0 - sec.span.start.0 < sec.meter.bar_ticks().0 {
                return sec.span.start;
            }
            return tick;
        }
    }
    tick
}

/// A part that could not be lowered to performed tones for playback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartLoweringFailure {
    pub part_id: String,
    pub track_id: String,
    pub reason: String,
}

impl std::fmt::Display for PartLoweringFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "lowering part `{}` failed: {}",
            self.part_id, self.reason
        )
    }
}

impl std::error::Error for PartLoweringFailure {}

/// What to do when a part cannot be lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoweringFailures {
    /// Offline renders (bounce, freeze, A/B clips, CPU profile): fail the render.
    Abort,
    /// Live playback: keep the rest of the piece sounding and report every failure first
    /// in the load warnings, which the desk raises as an error banner.
    Report,
}

/// Performed parts per instrument node, plus the parts that failed to lower.
#[derive(Default)]
pub struct LoweredParts {
    performed: Vec<(NodeId, PerformedPart)>,
    by_inst: BTreeMap<NodeId, (Vec<PerformedTone>, Vec<(u16, bool)>)>,
    pub failures: Vec<PartLoweringFailure>,
}

impl LoweredParts {
    pub fn lowered_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.performed.iter().map(|(node, _)| *node)
    }
}

/// Lower every track's part. A part whose lowering fails is recorded in
/// [`LoweredParts::failures`]; it is never dropped without a trace.
pub fn lower_desk_parts(ws: &CompiledWorkspace, topo: &SessionTopology) -> LoweredParts {
    let mut out = LoweredParts::default();
    for tr in &topo.tracks {
        let (Some(part_id), Some(node)) = (&tr.part_id, tr.instrument_node) else {
            continue;
        };
        let Some(part) = ws.parts.get(part_id) else {
            continue;
        };
        match lower_part_performed(part, ws.part_performance.get(part_id), &topo.spine) {
            Ok(performed) => {
                out.by_inst.insert(
                    node,
                    (performed.tones.clone(), performed.allocations.clone()),
                );
                out.performed.push((node, performed));
            }
            Err(reason) => out.failures.push(PartLoweringFailure {
                part_id: part_id.clone(),
                track_id: tr.track_id.clone(),
                reason: reason.to_string(),
            }),
        }
    }
    out
}

/// Gesture schedule and kernels of one prepared desk graph.
type DeskGraphParts = (GestureSchedule, BTreeMap<NodeId, Box<dyn AudioKernel>>);

/// Build the kernels and the gesture schedule of one desk graph, in the order the
/// offline CLI render uses: lower the parts, load and activate external plugins (handing
/// each the meter map), resolve external-plugin automation parameters against the loaded
/// plugins, and only then schedule automation and notes.
#[allow(clippy::too_many_arguments)]
fn prepare_desk_graph(
    ws: &CompiledWorkspace,
    topo: &mut SessionTopology,
    sample_rate: u32,
    offline_render: bool,
    playing_flag: Option<Arc<AtomicBool>>,
    plugin_host: &mut MainThreadHost,
    plugin_handles: &mut Vec<PluginHandle>,
    warnings: &mut Vec<String>,
    on_lowering_failure: LoweringFailures,
) -> Result<DeskGraphParts> {
    let lowered = lower_desk_parts(ws, topo);
    match on_lowering_failure {
        LoweringFailures::Abort => {
            if let Some(first) = lowered.failures.first() {
                return Err(first.clone().into());
            }
        }
        LoweringFailures::Report => {
            for failure in &lowered.failures {
                eprintln!("error[desk:part]: {failure}");
                warnings.push(failure.to_string());
            }
        }
    }
    let mut handles_by_node = BTreeMap::new();
    let kernels = instantiate_desk_kernels(
        ws,
        topo,
        &lowered.by_inst,
        sample_rate,
        offline_render,
        playing_flag,
        plugin_host,
        &mut handles_by_node,
        warnings,
    )?;
    let schedule = schedule_desk_gestures(
        topo,
        &lowered,
        sample_rate,
        |automations| resolve_external_automations(plugin_host, &handles_by_node, automations),
        warnings,
    );
    plugin_handles.extend(handles_by_node.into_values());
    Ok((schedule, kernels))
}

/// Resolve external-plugin automation parameters in `topo.automations`, then build the
/// gesture schedule. The order matters: the schedule copies each segment's parameter
/// index, so a segment still carrying the compile-time placeholder would never reach its
/// plugin parameter.
fn schedule_desk_gestures(
    topo: &mut SessionTopology,
    lowered: &LoweredParts,
    sample_rate: u32,
    resolve_external: impl FnOnce(&mut [AutomationSegment]) -> Vec<String>,
    warnings: &mut Vec<String>,
) -> GestureSchedule {
    for warn in resolve_external(&mut topo.automations) {
        eprintln!("warning[desk:plugin]: {warn}");
        warnings.push(warn);
    }
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, sample_rate);
    for (node, performed) in &lowered.performed {
        schedule.add_part(*node, performed);
    }
    schedule
}

/// Render a `TickSpan` of a `CompiledWorkspace` offline into a `BounceClip` (for live-vs-staged A/B/X).
pub fn render_workspace_span_clip(
    label: impl Into<String>,
    ws: &CompiledWorkspace,
    span: TickSpan,
    sample_rate: u32,
) -> Result<BounceClip> {
    let mut topo = ensure_renderable_topology(ws);
    let mut plugin_host = MainThreadHost::new();
    let mut plugin_handles = Vec::new();
    let mut warnings = Vec::new();
    let (schedule, kernels) = prepare_desk_graph(
        ws,
        &mut topo,
        sample_rate,
        true,
        None,
        &mut plugin_host,
        &mut plugin_handles,
        &mut warnings,
        LoweringFailures::Abort,
    )?;
    let exec_res = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("bounce graph compilation failed: {e:?}"));
    let mut exec = match exec_res {
        Ok(exec) => exec,
        Err(err) => {
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            return Err(err);
        }
    };
    exec.reserve_gestures(&schedule);
    let start_sec = topo.spine.ticks_to_seconds(span.start).0;
    let end_sec = topo.spine.ticks_to_seconds(span.end).0.max(start_sec + 0.5);
    let start_frame = (start_sec * sample_rate as f64).round().max(0.0) as u64;
    let frames = (((end_sec - start_sec) * sample_rate as f64).ceil() as usize)
        .clamp(256, sample_rate as usize * 30);
    let (l, r) = exec.render_with_events(
        &schedule.tempo,
        sample_rate,
        start_frame,
        frames,
        schedule.render_events(),
        None,
    );
    drop(exec);
    for handle in plugin_handles.drain(..) {
        let _ = plugin_host.unload(handle);
    }
    Ok(BounceClip::from_planar(label, &l, &r, sample_rate))
}

/// Offline-render a single track's stereo stem (from frame 0 through piece end) so
/// [`EngineCmd::SetFrozenStem`] can substitute cached PCM while keeping downstream
/// fader, pan, sends, M/S, and meters completely live.
pub fn render_track_stem_offline(
    ws: &CompiledWorkspace,
    track_id: &str,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<Arc<(Vec<f32>, Vec<f32>)>> {
    progress_pct.store(2, Ordering::Relaxed);
    let mut topo = ensure_renderable_topology(ws);
    let mut plugin_host = MainThreadHost::new();
    let mut plugin_handles = Vec::new();
    let mut warnings = Vec::new();
    let (schedule, kernels) = prepare_desk_graph(
        ws,
        &mut topo,
        sample_rate,
        true,
        None,
        &mut plugin_host,
        &mut plugin_handles,
        &mut warnings,
        LoweringFailures::Abort,
    )?;
    let exec_res = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("freeze graph compilation failed: {e:?}"));
    let mut exec = match exec_res {
        Ok(exec) => exec,
        Err(err) => {
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            return Err(err);
        }
    };
    exec.reserve_gestures(&schedule);

    let end_tick = topo
        .spine
        .sections
        .last()
        .map(|s| s.span.end)
        .unwrap_or(ScoreTick(CANONICAL_PPQ * 16));
    let tail_s = explicit_tail_seconds(&topo).unwrap_or(OFFLINE_DEFAULT_TAIL_SECS);
    let total_secs = topo.spine.ticks_to_seconds(end_tick).0.max(0.5) + tail_s;
    let total_frames =
        ((total_secs * sample_rate as f64).ceil() as usize).clamp(256, sample_rate as usize * 600);
    let chunk_frames = (sample_rate as usize / 2).max(4096); // ~0.5s chunks for responsive progress/cancel

    let mut out_l = Vec::with_capacity(total_frames);
    let mut out_r = Vec::with_capacity(total_frames);
    let mut done = 0usize;
    while done < total_frames {
        if cancel.load(Ordering::Relaxed) {
            drop(exec);
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            anyhow::bail!("freeze cancelled");
        }
        let n = (total_frames - done).min(chunk_frames);
        let mut stems = BTreeMap::new();
        stems.insert(
            track_id.to_owned(),
            (Vec::with_capacity(n), Vec::with_capacity(n)),
        );
        let _ = exec.render_with_events(
            &schedule.tempo,
            sample_rate,
            done as u64,
            n,
            schedule.render_events(),
            Some(&mut stems),
        );
        if let Some((sl, sr)) = stems.remove(track_id) {
            out_l.extend_from_slice(&sl);
            out_r.extend_from_slice(&sr);
        } else {
            out_l.resize(out_l.len() + n, 0.0);
            out_r.resize(out_r.len() + n, 0.0);
        }
        done += n;
        let pct = ((done as f64 / total_frames as f64) * 98.0).clamp(2.0, 99.0) as u8;
        progress_pct.store(pct, Ordering::Relaxed);
    }

    drop(exec);
    for handle in plugin_handles.drain(..) {
        let _ = plugin_host.unload(handle);
    }
    progress_pct.store(100, Ordering::Relaxed);
    Ok(Arc::new((out_l, out_r)))
}

/// Offline-render the entire piece (or active span) in chunks for glitch-free
/// "Render & Play" playback with progress reporting and cancellation.
pub fn render_piece_bounce_offline(
    label: impl Into<String>,
    ws: &CompiledWorkspace,
    sample_rate: u32,
    cancel: &AtomicBool,
    progress_pct: &AtomicU8,
) -> Result<BounceClip> {
    progress_pct.store(2, Ordering::Relaxed);
    let mut topo = ensure_renderable_topology(ws);
    let mut plugin_host = MainThreadHost::new();
    let mut plugin_handles = Vec::new();
    let mut warnings = Vec::new();
    let (schedule, kernels) = prepare_desk_graph(
        ws,
        &mut topo,
        sample_rate,
        true,
        None,
        &mut plugin_host,
        &mut plugin_handles,
        &mut warnings,
        LoweringFailures::Abort,
    )?;
    let exec_res = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("bounce graph compilation failed: {e:?}"));
    let mut exec = match exec_res {
        Ok(exec) => exec,
        Err(err) => {
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            return Err(err);
        }
    };
    exec.reserve_gestures(&schedule);

    let end_tick = topo
        .spine
        .sections
        .last()
        .map(|s| s.span.end)
        .unwrap_or(ScoreTick(CANONICAL_PPQ * 16));
    let score_secs = topo.spine.ticks_to_seconds(end_tick).0.max(0.5);
    let score_frames =
        ((score_secs * sample_rate as f64).ceil() as usize).clamp(256, sample_rate as usize * 600);
    let explicit_tail = explicit_tail_seconds(&topo);
    let max_tail_frames =
        (explicit_tail.unwrap_or(OFFLINE_DEFAULT_TAIL_SECS) * sample_rate as f64).round() as usize;
    let total_frames = score_frames
        .saturating_add(max_tail_frames)
        .clamp(256, sample_rate as usize * 600);
    let quiet_start = schedule
        .last_event_frame()
        .map_or(score_frames as u64, |last| {
            (score_frames as u64).max(last.saturating_add(1))
        });
    let quiet_target = (OFFLINE_TAIL_SILENCE_SECS * sample_rate as f64) as usize;
    let chunk_frames = (sample_rate as usize / 2).max(4096);

    let mut out_l = Vec::with_capacity(total_frames);
    let mut out_r = Vec::with_capacity(total_frames);
    let mut done = 0usize;
    let mut quiet = 0usize;
    while done < total_frames {
        if cancel.load(Ordering::Relaxed) {
            drop(exec);
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            anyhow::bail!("render cancelled");
        }
        let n = (total_frames - done).min(chunk_frames);
        let (sl, sr) = exec.render_with_events(
            &schedule.tempo,
            sample_rate,
            done as u64,
            n,
            schedule.render_events(),
            None,
        );
        let mut keep = n;
        if explicit_tail.is_none() && done + n > score_frames {
            for i in 0..n {
                let frame = (done + i) as u64;
                if frame < quiet_start {
                    continue;
                }
                if sl[i].abs() < OFFLINE_TAIL_SILENCE_PEAK
                    && sr[i].abs() < OFFLINE_TAIL_SILENCE_PEAK
                {
                    quiet += 1;
                } else {
                    quiet = 0;
                }
                if quiet >= quiet_target {
                    keep = i + 1;
                    break;
                }
            }
        }
        out_l.extend_from_slice(&sl[..keep]);
        out_r.extend_from_slice(&sr[..keep]);
        done += keep;
        let pct = ((done as f64 / total_frames as f64) * 98.0).clamp(2.0, 99.0) as u8;
        progress_pct.store(pct, Ordering::Relaxed);
        if explicit_tail.is_none() && (keep < n || quiet >= quiet_target) {
            break;
        }
    }

    drop(exec);
    for handle in plugin_handles.drain(..) {
        let _ = plugin_host.unload(handle);
    }
    progress_pct.store(100, Ordering::Relaxed);
    Ok(BounceClip::from_planar(label, &out_l, &out_r, sample_rate))
}

/// Offline CPU profiling pass measuring per-node CPU % across a representative 1.5s slice.
pub fn measure_piece_cpu_offline(
    ws: &CompiledWorkspace,
    sample_rate: u32,
) -> Result<BTreeMap<NodeId, f32>> {
    let mut topo = ensure_renderable_topology(ws);
    let mut plugin_host = MainThreadHost::new();
    let mut plugin_handles = Vec::new();
    let mut warnings = Vec::new();
    let (schedule, kernels) = prepare_desk_graph(
        ws,
        &mut topo,
        sample_rate,
        true,
        None,
        &mut plugin_host,
        &mut plugin_handles,
        &mut warnings,
        LoweringFailures::Abort,
    )?;
    let exec_res = GraphExecutor::new(&topo, kernels)
        .map_err(|e| anyhow::anyhow!("CPU profile graph compilation failed: {e:?}"));
    let mut exec = match exec_res {
        Ok(exec) => exec,
        Err(err) => {
            for handle in plugin_handles.drain(..) {
                let _ = plugin_host.unload(handle);
            }
            return Err(err);
        }
    };
    exec.reserve_gestures(&schedule);
    exec.set_node_profiling(true);

    let start_tick = first_sounding_tick(ws);
    let start_sec = topo.spine.ticks_to_seconds(start_tick).0;
    let start_frame = (start_sec * sample_rate as f64).round().max(0.0) as u64;
    let blocks = 64usize;
    let block_budget_us = (ENGINE_BLOCK_FRAMES as f64 / sample_rate as f64) * 1_000_000.0;
    let mut totals: BTreeMap<NodeId, f64> = BTreeMap::new();
    for b in 0..blocks {
        let _ = exec.render_with_events(
            &schedule.tempo,
            sample_rate,
            start_frame + (b * ENGINE_BLOCK_FRAMES) as u64,
            ENGINE_BLOCK_FRAMES,
            schedule.render_events(),
            None,
        );
        for &(nid, us) in exec.node_micros() {
            *totals.entry(nid).or_insert(0.0) += us as f64;
        }
    }
    drop(exec);
    for handle in plugin_handles.drain(..) {
        let _ = plugin_host.unload(handle);
    }
    let out = totals
        .into_iter()
        .map(|(nid, sum_us)| {
            let avg_us = sum_us / blocks as f64;
            let pct = ((avg_us / block_budget_us.max(1.0)) * 100.0) as f32;
            (nid, pct)
        })
        .collect();
    Ok(out)
}

/// Equal-power crossfade length (~10.67 ms at 48 kHz = 2 engine blocks) used when
/// seamlessly hot-swapping a freshly built revision during active playback.
const REVISION_CROSSFADE_FRAMES: usize = ENGINE_BLOCK_FRAMES * 2;

/// Background-prepared workspace ready for zero-stall swap onto the audio producer thread.
pub struct PreparedRevision {
    seq: u64,
    is_initial: bool,
    seek_to: Option<ScoreTick>,
    topo: SessionTopology,
    executor: Option<GraphExecutor>,
    plugin_handles: Vec<PluginHandle>,
    schedule: GestureSchedule,
    audition_cache: AuditionCache,
    strip_nodes: Vec<NodeId>,
    total_frames: u64,
    warnings: Vec<String>,
}

impl std::fmt::Debug for PreparedRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRevision")
            .field("seq", &self.seq)
            .field("piece", &self.topo.piece_name)
            .field("total_frames", &self.total_frames)
            .finish_non_exhaustive()
    }
}

/// Previous revision held briefly across `REVISION_CROSSFADE_FRAMES` (~10.67 ms) so
/// hot-swapping mid-playback has zero dropout and zero click, then retired off-thread.
struct FadingRevision {
    executor: Option<GraphExecutor>,
    plugin_handles: Vec<PluginHandle>,
    schedule: GestureSchedule,
    audition_cache: AuditionCache,
    xfade_pos: usize,
    xfade_len: usize,
}

enum LoaderMsg {
    Prepare {
        seq: u64,
        ws: Box<CompiledWorkspace>,
        is_initial: bool,
        seek_to: Option<ScoreTick>,
    },
    Retire {
        executor: Option<GraphExecutor>,
        plugin_handles: Vec<PluginHandle>,
    },
    Shutdown,
}

/// Commands sent from the UI thread (or headless test harness) to `DeskAudioEngine`.
#[derive(Debug)]
pub enum EngineCmd {
    Play,
    Pause,
    Toggle,
    SeekTick(ScoreTick),
    SetFrozenStem(NodeId, Option<Arc<(Vec<f32>, Vec<f32>)>>),
    SetLoop(Option<TickSpan>),
    SetLooping(bool),
    SetTrackMix {
        node_id: NodeId,
        mix: LiveMixOverride,
    },
    SetAllMix {
        overrides: BTreeMap<NodeId, LiveMixOverride>,
        muted_edges: BTreeSet<(NodeId, NodeId)>,
    },
    SetDeviceParam {
        node_id: NodeId,
        param: ParamIdx,
        value: f32,
    },
    LiveGesture {
        node_id: NodeId,
        kind: GestureKind,
    },
    AllNotesOff,
    /// Silence compiled score notes on these instrument nodes while keeping their audio,
    /// FX, sends, and live `LiveGesture` auditioning active (live play-through / noodling).
    SetScoreMutedNodes(BTreeSet<NodeId>),
    /// Audition captured noodle replay notes through `node_id`'s live instrument & FX chain.
    PlayNoodleReplay {
        node_id: NodeId,
        /// `(start_ticks_rel, dur_ticks, pitch_midi, velocity)`
        notes: Vec<(i64, i64, u8, f32)>,
        bpm: f64,
    },
    /// Stop any active noodle replay audition immediately.
    StopNoodleReplay,
    LoadWorkspace(Box<CompiledWorkspace>),
    #[doc(hidden)]
    SwapPrepared(Box<PreparedRevision>),
    LoadAbxClips {
        clips: Vec<BounceClip>,
        offset_secs: f64,
        enabled: bool,
        /// Which clip X plays for the trial these clips start.
        hidden_x_is_b: bool,
    },
    /// New blind trial on the loaded clips: which clip X plays from now on.
    SetAbxHiddenX(bool),
    SwitchAbx(AbxSide),
    SetAbxCompareActive(bool),
    SetRenderPlayback(Option<BounceClip>),
    Shutdown,
}

/// Shared atomic/locked telemetry published from the render worker to the UI.
pub struct SharedTelemetry {
    snapshot: Mutex<ShmTelemetrySnapshot>,
    node_cpu_pct: Mutex<BTreeMap<NodeId, f32>>,
    seq: AtomicU64,
    loaded_generation: AtomicU64,
    loaded_seq: AtomicU64,
    active_playing: AtomicBool,
    live_auditioning: AtomicBool,
    /// `0` = inactive; `1..=10001` = noodle replay progress in `[0.0, 1.0]`.
    noodle_replay_progress: AtomicU32,
    audio_error: Mutex<Option<String>>,
    output_label: Mutex<String>,
    /// Largest frame count one output callback has asked for (`0` until the first one).
    sink_callback_frames: AtomicU32,
    /// Scheduling the `mz-desk-engine` producer thread obtained when it started.
    realtime: Mutex<RealtimeScheduling>,
}

impl SharedTelemetry {
    fn new(initial: ShmTelemetrySnapshot, output_label: String) -> Self {
        Self {
            snapshot: Mutex::new(initial),
            node_cpu_pct: Mutex::new(BTreeMap::new()),
            seq: AtomicU64::new(initial.sequence),
            loaded_generation: AtomicU64::new(0),
            loaded_seq: AtomicU64::new(0),
            active_playing: AtomicBool::new(initial.playing != 0),
            live_auditioning: AtomicBool::new(false),
            noodle_replay_progress: AtomicU32::new(0),
            audio_error: Mutex::new(None),
            output_label: Mutex::new(output_label),
            sink_callback_frames: AtomicU32::new(0),
            realtime: Mutex::new(RealtimeScheduling::NotRequested),
        }
    }

    /// Called by the output sink for every callback; lock-free.
    fn note_sink_callback(&self, frames: usize) {
        self.sink_callback_frames
            .fetch_max(frames.min(u32::MAX as usize) as u32, Ordering::Relaxed);
    }

    /// Queue depth the producer currently fills the output ring to.
    pub fn ring_target_frames(&self) -> usize {
        let seen = self.sink_callback_frames.load(Ordering::Relaxed) as usize;
        ring_target_fill_frames(if seen == 0 {
            RING_ASSUMED_CALLBACK_FRAMES
        } else {
            seen
        })
    }

    pub fn noodle_replay_progress(&self) -> Option<f32> {
        let v = self.noodle_replay_progress.load(Ordering::Relaxed);
        if v == 0 {
            None
        } else {
            Some(((v - 1) as f32 / 10_000.0).clamp(0.0, 1.0))
        }
    }

    fn set_noodle_replay_progress(&self, progress: Option<f32>) {
        let raw = match progress {
            None => 0,
            Some(p) => 1 + (p.clamp(0.0, 1.0) * 10_000.0).round() as u32,
        };
        self.noodle_replay_progress.store(raw, Ordering::Relaxed);
    }

    pub fn read(&self) -> ShmTelemetrySnapshot {
        *self.snapshot.lock().unwrap()
    }

    pub fn read_node_cpu(&self) -> BTreeMap<NodeId, f32> {
        self.node_cpu_pct.lock().unwrap().clone()
    }

    fn publish_node_cpu(&self, map: &BTreeMap<NodeId, f32>) {
        if let Ok(mut published) = self.node_cpu_pct.try_lock() {
            for (out, value) in published.values_mut().zip(map.values()) {
                *out = *value;
            }
        }
    }

    pub fn sequence(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn loaded_generation(&self) -> u64 {
        self.loaded_generation.load(Ordering::Acquire)
    }

    pub fn loaded_seq(&self) -> u64 {
        self.loaded_seq.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.loaded_generation() > 0
    }

    fn mark_loaded(&self, seq: u64) {
        self.loaded_seq.store(seq, Ordering::Release);
        self.loaded_generation.fetch_add(1, Ordering::Release);
    }

    pub fn is_active(&self) -> bool {
        self.active_playing.load(Ordering::Relaxed) || self.live_auditioning.load(Ordering::Relaxed)
    }

    pub fn output_label(&self) -> String {
        self.output_label.lock().unwrap().clone()
    }

    pub fn take_error(&self) -> Option<String> {
        self.audio_error.lock().unwrap().take()
    }

    fn set_realtime(&self, sched: RealtimeScheduling) {
        *self.realtime.lock().unwrap() = sched;
    }

    fn realtime(&self) -> RealtimeScheduling {
        *self.realtime.lock().unwrap()
    }

    fn publish(&self, snap: ShmTelemetrySnapshot, auditioning: bool) {
        *self.snapshot.lock().unwrap() = snap;
        self.active_playing
            .store(snap.playing != 0, Ordering::Relaxed);
        self.live_auditioning.store(auditioning, Ordering::Relaxed);
        self.seq.store(snap.sequence, Ordering::Release);
    }
}

/// Handle to the running background audio engine and sink. Cloneable so `DeskState` stays `Clone`.
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for EngineHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineHandle")
            .field("silent", &self.inner.silent)
            .finish_non_exhaustive()
    }
}

struct EngineInner {
    cmd_tx: mpsc::Sender<EngineCmd>,
    loader_tx: mpsc::Sender<LoaderMsg>,
    load_seq: Arc<AtomicU64>,
    telemetry: Arc<SharedTelemetry>,
    cursors: Arc<PcmRingCursors>,
    silent: bool,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    loader: Mutex<Option<JoinHandle<()>>>,
    sink: Mutex<Option<OutputSink>>,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(EngineCmd::Shutdown);
        if let Some(sink) = self.sink.lock().unwrap().take() {
            drop(sink);
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        let _ = self.loader_tx.send(LoaderMsg::Shutdown);
        if let Some(handle) = self.loader.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[allow(dead_code)]
enum OutputSink {
    Cpal(cpal::Stream),
    Null(NullSink),
}

struct NullSink {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NullSink {
    const BLOCK: usize = 480;

    fn start(
        mut consumer: rtrb::Consumer<[f32; 2]>,
        cursors: Arc<PcmRingCursors>,
        telemetry: Arc<SharedTelemetry>,
        sample_rate: u32,
        fast_mode: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        telemetry.note_sink_callback(Self::BLOCK);
        let thread = std::thread::Builder::new()
            .name("mz-desk-null-sink".into())
            .spawn(move || {
                let t0 = Instant::now();
                let mut drained: u64 = 0;
                while !quit.load(Ordering::Relaxed) {
                    if fast_mode {
                        let mut popped = 0u64;
                        for _ in 0..Self::BLOCK {
                            if consumer.pop().is_ok() {
                                popped += 1;
                            } else {
                                break;
                            }
                        }
                        if popped > 0 {
                            cursors.commit_read(popped);
                        } else {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    } else {
                        let due = (t0.elapsed().as_secs_f64() * sample_rate as f64) as u64;
                        while drained + Self::BLOCK as u64 <= due {
                            let mut popped = 0u64;
                            for _ in 0..Self::BLOCK {
                                if consumer.pop().is_ok() {
                                    popped += 1;
                                } else {
                                    break;
                                }
                            }
                            if popped > 0 {
                                cursors.commit_read(popped);
                            }
                            drained += Self::BLOCK as u64;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for NullSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn cpal_error_is_fatal(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

impl EngineHandle {
    /// Start the live synthesis worker and audio output sink (`cpal` if `!silent`, else `NullSink`).
    ///
    /// **Safety:** When `silent == true`, `cpal` is NEVER called and zero audio devices are opened.
    pub fn start(
        ws: CompiledWorkspace,
        initial_tick: ScoreTick,
        silent: bool,
        fast_null_sink: bool,
        waker: Option<Waker>,
    ) -> Result<Self> {
        let (producer, consumer) = rtrb::RingBuffer::<[f32; 2]>::new(RING_CAPACITY_FRAMES);
        let cursors = Arc::new(PcmRingCursors::new(RING_CAPACITY_FRAMES as u64));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>();

        let topo = ensure_renderable_topology(&ws);
        let initial_secs = topo.spine.ticks_to_seconds(initial_tick).0;
        let initial_frame = (initial_secs * DEFAULT_SAMPLE_RATE as f64).round().max(0.0) as u64;
        let mut init_snap = ShmTelemetrySnapshot {
            sequence: 1,
            playing: 0,
            sample_rate: DEFAULT_SAMPLE_RATE,
            current_frame: initial_frame,
            current_tick: initial_tick.0,
            underrun_count: 0,
            cpu_load_permille: 0,
            active_strips: (topo.tracks.len() + topo.buses.len().saturating_sub(1)).min(64) as u32,
            ..ShmTelemetrySnapshot::default()
        };
        init_snap.sample_rate = DEFAULT_SAMPLE_RATE;

        let telemetry = Arc::new(SharedTelemetry::new(
            init_snap,
            if silent {
                "silent (no audio)".into()
            } else {
                "live".into()
            },
        ));

        let (sink, out_rate) = if silent {
            let null = NullSink::start(
                consumer,
                cursors.clone(),
                telemetry.clone(),
                DEFAULT_SAMPLE_RATE,
                fast_null_sink,
            )?;
            (OutputSink::Null(null), DEFAULT_SAMPLE_RATE)
        } else {
            match open_cpal_sink(consumer, cursors.clone(), telemetry.clone()) {
                Ok((stream, sr, name)) => {
                    *telemetry.output_label.lock().unwrap() = name;
                    (OutputSink::Cpal(stream), sr)
                }
                Err(err) => {
                    *telemetry.audio_error.lock().unwrap() = Some(format!(
                        "Audio device unavailable ({err}); falling back to silent sink"
                    ));
                    *telemetry.output_label.lock().unwrap() = "silent (fallback)".into();
                    // Re-create ring for fallback null sink since consumer was moved into attempt
                    return Self::start(ws, initial_tick, true, fast_null_sink, waker);
                }
            }
        };

        let worker_cursors = cursors.clone();
        let worker_tel = telemetry.clone();
        let worker_stop = stop_flag.clone();
        let vocal_playing_flag = Arc::new(AtomicBool::new(false));
        let load_seq = Arc::new(AtomicU64::new(1));
        let (loader_tx, loader_rx) = mpsc::channel::<LoaderMsg>();

        // Dedicated background loader + reaper thread owning `MainThreadHost`:
        // prepares fresh revisions (SFZ/FLAC decoding, kernel & CLAP instantiation, GraphExecutor)
        // AND unloads/drops retired revisions completely off the audio producer thread!
        let loader_cmd_tx = cmd_tx.clone();
        let loader_seq = load_seq.clone();
        let loader_vocal_flag = vocal_playing_flag.clone();
        let loader_stop = stop_flag.clone();
        let loader = std::thread::Builder::new()
            .name("mz-desk-loader".into())
            .spawn(move || {
                run_loader_reaper_thread(
                    loader_rx,
                    loader_cmd_tx,
                    loader_seq,
                    out_rate,
                    loader_vocal_flag,
                    loader_stop,
                );
            })
            .context("spawning mz-desk-loader background thread")?;

        // Enqueue initial revision build onto the loader thread (worker waits for it synchronously
        // during EngineWorker::new so startup/tests remain deterministic, while subsequent
        // hot-reloads run completely asynchronously with zero audio stall!).
        let _ = loader_tx.send(LoaderMsg::Prepare {
            seq: 1,
            ws: Box::new(ws),
            is_initial: true,
            seek_to: Some(initial_tick),
        });

        let worker_loader_tx = loader_tx.clone();
        let worker_vocal_flag = vocal_playing_flag;
        let worker = std::thread::Builder::new()
            .name("mz-desk-engine".into())
            .spawn(move || {
                // Best effort, live sessions only: a refusal leaves normal scheduling and
                // is reported through the telemetry, never retried in a loop.
                worker_tel.set_realtime(if silent {
                    RealtimeScheduling::NotRequested
                } else {
                    promote_current_thread()
                });
                let mut rt = EngineWorker::new(
                    out_rate,
                    producer,
                    worker_cursors,
                    worker_tel,
                    waker,
                    !silent,
                    worker_vocal_flag,
                    worker_loader_tx,
                );
                rt.run(cmd_rx, worker_stop);
            })
            .context("spawning mz-desk-engine worker thread")?;

        Ok(Self {
            inner: Arc::new(EngineInner {
                cmd_tx,
                loader_tx,
                load_seq,
                telemetry,
                cursors,
                silent,
                stop_flag,
                worker: Mutex::new(Some(worker)),
                loader: Mutex::new(Some(loader)),
                sink: Mutex::new(Some(sink)),
            }),
        })
    }

    /// Dispatch a compiled workspace onto the background loader thread (latest-wins).
    /// The audio producer keeps rendering the previous revision smoothly until the new
    /// revision is ready, then crossfades seamlessly (~10.67 ms) and retires the old
    /// revision off-thread.
    pub fn load_workspace(&self, ws: CompiledWorkspace) {
        let seq = self.inner.load_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.inner.loader_tx.send(LoaderMsg::Prepare {
            seq,
            ws: Box::new(ws),
            is_initial: false,
            seek_to: None,
        });
    }

    pub fn send(&self, cmd: EngineCmd) {
        match cmd {
            EngineCmd::LoadWorkspace(ws) => {
                let seq = self.inner.load_seq.fetch_add(1, Ordering::AcqRel) + 1;
                let _ = self.inner.loader_tx.send(LoaderMsg::Prepare {
                    seq,
                    ws,
                    is_initial: false,
                    seek_to: None,
                });
            }
            other => {
                let _ = self.inner.cmd_tx.send(other);
            }
        }
    }

    pub fn telemetry(&self) -> ShmTelemetrySnapshot {
        self.inner.telemetry.read()
    }

    pub fn node_cpu_pct(&self) -> BTreeMap<NodeId, f32> {
        self.inner.telemetry.read_node_cpu()
    }

    pub fn telemetry_seq(&self) -> u64 {
        self.inner.telemetry.sequence()
    }

    pub fn loaded_generation(&self) -> u64 {
        self.inner.telemetry.loaded_generation()
    }

    pub fn is_ready(&self) -> bool {
        self.inner.telemetry.is_ready()
    }

    /// Returns `true` while a queued initial load or workspace switch is still being prepared
    /// off-thread by the audio loader (SFZ/FLAC/CLAP instantiation) and has not yet swapped in.
    pub fn is_load_pending(&self) -> bool {
        self.inner.telemetry.loaded_seq() < self.inner.load_seq.load(Ordering::Acquire)
    }

    /// Wait up to `timeout` for the background engine worker to finish compiling
    /// and instantiating its initial graph/kernels (including SFZ & external plugins).
    pub fn wait_until_ready(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.is_ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.is_ready()
    }

    pub fn is_active(&self) -> bool {
        self.inner.telemetry.is_active()
    }

    pub fn noodle_replay_progress(&self) -> Option<f32> {
        self.inner.telemetry.noodle_replay_progress()
    }

    pub fn output_label(&self) -> String {
        self.inner.telemetry.output_label()
    }

    pub fn take_error(&self) -> Option<String> {
        self.inner.telemetry.take_error()
    }

    pub fn underrun_count(&self) -> u64 {
        self.inner.cursors.underrun_count()
    }

    /// Frames rendered but not yet taken by the output sink.
    pub fn output_queue_frames(&self) -> u64 {
        self.inner.cursors.available_to_read()
    }

    /// Queue depth the producer fills the output ring to (see [`ring_target_fill_frames`]).
    pub fn output_queue_target_frames(&self) -> usize {
        self.inner.telemetry.ring_target_frames()
    }

    pub fn is_silent(&self) -> bool {
        self.inner.silent
    }

    /// Scheduling the audio producer thread obtained (`NotRequested` until it has started,
    /// and always in a silent session).
    pub fn realtime_scheduling(&self) -> RealtimeScheduling {
        self.inner.telemetry.realtime()
    }

    pub fn shutdown(&self) {
        self.inner.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.inner.cmd_tx.send(EngineCmd::Shutdown);
    }
}

fn open_cpal_sink(
    mut consumer: rtrb::Consumer<[f32; 2]>,
    cursors: Arc<PcmRingCursors>,
    telemetry: Arc<SharedTelemetry>,
) -> Result<(cpal::Stream, u32, String)> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no default audio output device")?;
    let dev_name = device
        .description()
        .ok()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|| "audio out".into());
    let config = device.default_output_config()?.config();
    let channels = config.channels as usize;
    let out_rate = config.sample_rate;
    let err_tel = telemetry.clone();

    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |out: &mut [f32], _| {
            let frames = out.len() / channels.max(1);
            telemetry.note_sink_callback(frames);
            let mut popped = 0u64;
            for frame in out.chunks_mut(channels.max(1)) {
                if let Ok([l, r]) = consumer.pop() {
                    popped += 1;
                    for (ch, slot) in frame.iter_mut().enumerate() {
                        *slot = if ch == 0 { l } else { r };
                    }
                } else {
                    frame.fill(0.0);
                }
            }
            if popped > 0 {
                cursors.commit_read(popped);
            } else if frames > 0 && telemetry.is_active() {
                cursors.commit_read(frames as u64);
            }
        },
        move |err| {
            if !cpal_error_is_fatal(err.kind()) {
                return;
            }
            *err_tel.audio_error.lock().unwrap() = Some(format!("Audio stream error: {err}"));
        },
        None,
    )?;
    stream.play()?;
    Ok((stream, out_rate, dev_name))
}

/// Dedicated background loader & reaper thread owning `MainThreadHost`.
///
/// Builds new revisions (topology, gesture schedules, SFZ/FLAC sample decoding,
/// DSP/CLAP kernel instantiation, `GraphExecutor`) and retires old revisions
/// (`GraphExecutor` drop + `plugin_host.unload`) completely off the audio producer thread.
fn run_loader_reaper_thread(
    loader_rx: mpsc::Receiver<LoaderMsg>,
    cmd_tx: mpsc::Sender<EngineCmd>,
    load_seq: Arc<AtomicU64>,
    sample_rate: u32,
    vocal_playing_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut plugin_host = MainThreadHost::new();
    while let Ok(msg) = loader_rx.recv() {
        match msg {
            LoaderMsg::Prepare {
                seq,
                ws,
                is_initial,
                seek_to,
            } => {
                // Latest-wins: skip superseded builds before doing expensive work
                if !is_initial
                    && (stop_flag.load(Ordering::Relaxed) || load_seq.load(Ordering::Acquire) > seq)
                {
                    continue;
                }
                let mut topo = ensure_renderable_topology(&ws);
                let mut warnings = Vec::new();
                let mut plugin_handles = Vec::new();
                let (schedule, mut kernels, kernels_ok) = match prepare_desk_graph(
                    &ws,
                    &mut topo,
                    sample_rate,
                    false,
                    Some(vocal_playing_flag.clone()),
                    &mut plugin_host,
                    &mut plugin_handles,
                    &mut warnings,
                    LoweringFailures::Report,
                ) {
                    Ok((schedule, kernels)) => (schedule, kernels, true),
                    Err(err) => {
                        let msg = format!("{err:#}");
                        eprintln!("error[desk:device]: {msg}");
                        warnings.push(msg);
                        (GestureSchedule::default(), BTreeMap::new(), false)
                    }
                };
                let end_tick = topo
                    .spine
                    .sections
                    .last()
                    .map(|s| s.span.end)
                    .unwrap_or(ScoreTick(CANONICAL_PPQ * 16));
                let total_secs = topo.spine.ticks_to_seconds(end_tick).0.max(0.5);
                let total_frames = ((total_secs * sample_rate as f64).ceil() as u64).max(256);
                let cache_tail_secs = explicit_tail_seconds(&topo).unwrap_or(5.0).max(5.0);
                let cache_frames = total_frames
                    .saturating_add((cache_tail_secs * sample_rate as f64).ceil() as u64);
                let audition_cache =
                    AuditionCache::attach(&topo, &mut kernels, &schedule, cache_frames as usize);
                // A device that cannot be instantiated leaves no executor; its error is in `warnings`.
                let mut executor = if kernels_ok {
                    GraphExecutor::new(&topo, kernels).ok()
                } else {
                    None
                };
                if let Some(exec) = &mut executor {
                    exec.reserve_gestures(&schedule);
                    // The mixer's per-node CPU meters read `node_micros`.
                    exec.set_node_profiling(true);
                }

                // Check again after building: if a newer save superseded us, retire immediately!
                if !is_initial
                    && (stop_flag.load(Ordering::Relaxed) || load_seq.load(Ordering::Acquire) > seq)
                {
                    drop(executor);
                    for handle in plugin_handles.drain(..) {
                        let _ = plugin_host.unload(handle);
                    }
                    continue;
                }

                let mut strip_nodes = Vec::new();
                for tr in &topo.tracks {
                    if let Some(nid) = tr.insert_nodes.last().copied().or(tr.instrument_node) {
                        strip_nodes.push(nid);
                    }
                }
                for bus in &topo.buses {
                    if bus.bus_id != "master" {
                        strip_nodes.push(bus.insert_nodes.last().copied().unwrap_or(bus.node_id));
                    }
                }
                strip_nodes.truncate(64);

                let prep = Box::new(PreparedRevision {
                    seq,
                    is_initial,
                    seek_to,
                    topo,
                    executor,
                    plugin_handles,
                    schedule,
                    audition_cache,
                    strip_nodes,
                    total_frames,
                    warnings,
                });
                if cmd_tx.send(EngineCmd::SwapPrepared(prep)).is_err() {
                    break;
                }
            }
            LoaderMsg::Retire {
                executor,
                mut plugin_handles,
            } => {
                // Drop executor (and HostedPluginKernel audio processors) BEFORE unloading
                // main-thread plugin controllers on `plugin_host`.
                drop(executor);
                for handle in plugin_handles.drain(..) {
                    let _ = plugin_host.unload(handle);
                }
            }
            LoaderMsg::Shutdown => break,
        }
    }
}

struct NoodleReplayEvent {
    frame: u64,
    kind: GestureKind,
}

struct NoodleReplayState {
    node_id: NodeId,
    events: Vec<NoodleReplayEvent>,
    cursor: usize,
    frame: u64,
    end_frame: u64,
    active_slots: BTreeSet<(u16, u64)>,
}

fn is_score_note_gesture(kind: &GestureKind) -> bool {
    matches!(
        kind,
        GestureKind::NoteOn { .. }
            | GestureKind::NoteGlide { .. }
            | GestureKind::NoteOff { .. }
            | GestureKind::VoiceExpression { .. }
            | GestureKind::PitchBend { .. }
            | GestureKind::Keyswitch { .. }
    )
}

struct EngineWorker {
    topo: SessionTopology,
    // Active revision (retired off-thread via `loader_tx`, never dropped on audio thread)
    executor: Option<GraphExecutor>,
    plugin_handles: Vec<PluginHandle>,
    fading_out: Option<FadingRevision>,
    active_load_seq: u64,
    user_seeked: bool,
    loader_tx: mpsc::Sender<LoaderMsg>,
    vocal_playing_flag: Arc<AtomicBool>,
    schedule: GestureSchedule,
    chase: bool,
    audition_cache: AuditionCache,
    warm_next: Option<u64>,
    warm_completed: Option<u64>,
    strip_nodes: Vec<NodeId>,
    mix_overrides: BTreeMap<NodeId, LiveMixOverride>,
    muted_edges: BTreeSet<(NodeId, NodeId)>,
    score_muted_nodes: BTreeSet<NodeId>,
    noodle_replay: Option<NoodleReplayState>,
    pending_gestures: Vec<(NodeId, GestureEvent)>,
    active_live_voices: BTreeSet<(NodeId, u16, u64)>,
    audition_tail_frames: usize,
    bounce_player: BouncePlayer,
    render_player: BouncePlayer,
    abx_side: AbxSide,
    abx_hidden_x_is_b: bool,
    sample_rate: u32,
    playing: bool,
    looping: bool,
    loop_span: Option<TickSpan>,
    loop_frames: Option<(u64, u64)>,
    current_frame: u64,
    total_frames: u64,
    tail_quiet_frames: usize,
    seq: u64,
    producer: rtrb::Producer<[f32; 2]>,
    cursors: Arc<PcmRingCursors>,
    telemetry: Arc<SharedTelemetry>,
    shm_writer: Option<TelemetryShmWriter>,
    waker: Option<Waker>,
    out_l: [f32; ENGINE_BLOCK_FRAMES],
    out_r: [f32; ENGINE_BLOCK_FRAMES],
    xfade_l: [f32; ENGINE_BLOCK_FRAMES],
    xfade_r: [f32; ENGINE_BLOCK_FRAMES],
    strip_peaks_l: [f32; 64],
    strip_peaks_r: [f32; 64],
    smooth_master_l: f32,
    smooth_master_r: f32,
    smooth_strip_l: [f32; 64],
    smooth_strip_r: [f32; 64],
    smooth_node_cpu: BTreeMap<NodeId, f32>,
}

impl EngineWorker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        sample_rate: u32,
        producer: rtrb::Producer<[f32; 2]>,
        cursors: Arc<PcmRingCursors>,
        telemetry: Arc<SharedTelemetry>,
        waker: Option<Waker>,
        enable_shm: bool,
        vocal_playing_flag: Arc<AtomicBool>,
        loader_tx: mpsc::Sender<LoaderMsg>,
    ) -> Self {
        let shm_writer = if enable_shm {
            let path = xdg_runtime_dir().join("telemetry.shm");
            TelemetryShmWriter::create(&path).ok()
        } else {
            None
        };
        Self {
            topo: SessionTopology::default(),
            executor: None,
            plugin_handles: Vec::new(),
            fading_out: None,
            active_load_seq: 0,
            user_seeked: false,
            loader_tx,
            vocal_playing_flag,
            schedule: GestureSchedule::default(),
            chase: true,
            audition_cache: AuditionCache::default(),
            warm_next: None,
            warm_completed: None,
            strip_nodes: Vec::new(),
            mix_overrides: BTreeMap::new(),
            muted_edges: BTreeSet::new(),
            score_muted_nodes: BTreeSet::new(),
            noodle_replay: None,
            pending_gestures: Vec::new(),
            active_live_voices: BTreeSet::new(),
            audition_tail_frames: 0,
            bounce_player: BouncePlayer::default(),
            render_player: BouncePlayer::default(),
            abx_side: AbxSide::A,
            abx_hidden_x_is_b: false,
            sample_rate: sample_rate.max(8_000),
            playing: false,
            looping: false,
            loop_span: None,
            loop_frames: None,
            current_frame: 0,
            total_frames: sample_rate as u64 * 8,
            tail_quiet_frames: 0,
            seq: 1,
            producer,
            cursors,
            telemetry,
            shm_writer,
            waker,
            out_l: [0.0; ENGINE_BLOCK_FRAMES],
            out_r: [0.0; ENGINE_BLOCK_FRAMES],
            xfade_l: [0.0; ENGINE_BLOCK_FRAMES],
            xfade_r: [0.0; ENGINE_BLOCK_FRAMES],
            strip_peaks_l: [0.0; 64],
            strip_peaks_r: [0.0; 64],
            smooth_master_l: 0.0,
            smooth_master_r: 0.0,
            smooth_strip_l: [0.0; 64],
            smooth_strip_r: [0.0; 64],
            smooth_node_cpu: BTreeMap::new(),
        }
    }

    fn retire_off_thread(
        &self,
        executor: Option<GraphExecutor>,
        plugin_handles: Vec<PluginHandle>,
    ) {
        if executor.is_none() && plugin_handles.is_empty() {
            return;
        }
        let _ = self.loader_tx.send(LoaderMsg::Retire {
            executor,
            plugin_handles,
        });
    }

    /// Seamlessly swap in a background-prepared revision with ZERO blocking on the audio
    /// producer thread, using a ~10.67 ms equal-power crossfade when playing the same piece.
    fn swap_prepared(&mut self, prep: PreparedRevision) {
        if prep.seq < self.active_load_seq {
            self.retire_off_thread(prep.executor, prep.plugin_handles);
            return;
        }
        self.active_load_seq = prep.seq;

        if let Some(first_warn) = prep.warnings.first() {
            let mut slot = self.telemetry.audio_error.lock().unwrap();
            if slot.is_none() {
                *slot = Some(first_warn.clone());
            }
        }

        // Flush any already-fading previous revision off-thread before starting a new crossfade
        if let Some(old_fade) = self.fading_out.take() {
            self.retire_off_thread(old_fade.executor, old_fade.plugin_handles);
        }

        let same_piece = !prep.is_initial
            && !self.topo.piece_name.is_empty()
            && self.topo.piece_name == prep.topo.piece_name;
        let should_crossfade = self.playing
            && same_piece
            && self.executor.is_some()
            && !self.bounce_player.enabled
            && !self.render_player.enabled;

        let old_executor = self.executor.take();
        let old_handles = std::mem::take(&mut self.plugin_handles);
        let old_schedule = std::mem::replace(&mut self.schedule, prep.schedule);
        let old_cache = std::mem::replace(&mut self.audition_cache, prep.audition_cache);

        if should_crossfade {
            self.fading_out = Some(FadingRevision {
                executor: old_executor,
                plugin_handles: old_handles,
                schedule: old_schedule,
                audition_cache: old_cache,
                xfade_pos: 0,
                xfade_len: REVISION_CROSSFADE_FRAMES,
            });
        } else {
            self.retire_off_thread(old_executor, old_handles);
        }

        self.topo = prep.topo;
        self.total_frames = prep.total_frames;
        self.tail_quiet_frames = 0;
        self.executor = prep.executor;
        if let Some(exec) = self.executor.as_mut() {
            exec.set_muted_edges(&self.muted_edges);
        }
        self.plugin_handles = prep.plugin_handles;
        self.strip_nodes = prep.strip_nodes;
        self.chase = true;
        self.update_loop_frames();

        self.smooth_node_cpu = self
            .executor
            .iter()
            .flat_map(|exec| exec.node_micros())
            .map(|&(id, _)| (id, 0.))
            .collect();
        *self.telemetry.node_cpu_pct.lock().unwrap() = self.smooth_node_cpu.clone();
        if !same_piece {
            self.render_player.clear();
        }

        if let Some(t) = prep.seek_to
            && !self.user_seeked
        {
            let secs = self.topo.spine.ticks_to_seconds(t).0;
            self.current_frame = ((secs * self.sample_rate as f64).round().max(0.0) as u64)
                .min(self.total_frames.saturating_sub(1));
        } else {
            self.current_frame = self.current_frame.min(self.total_frames.saturating_sub(1));
        }
        self.warm_completed = None;
        self.warm_next = None;
        self.start_warming();
        self.publish_snapshot(0);
        self.telemetry.mark_loaded(prep.seq);
    }

    fn start_warming(&mut self) {
        if !self.playing
            && self.pending_gestures.is_empty()
            && self.active_live_voices.is_empty()
            && !self.audition_cache.is_empty()
            && self.warm_completed != Some(self.current_frame)
        {
            self.audition_cache.set_transport_active(true);
            self.warm_next = Some(self.current_frame);
        }
    }

    fn finish_warming(&mut self) {
        if self
            .warm_next
            .take()
            .is_some_and(|frame| frame != self.current_frame)
            && let Some(exec) = &mut self.executor
        {
            exec.reset_all(self.sample_rate);
            self.chase = true;
        }
    }

    // Render one idle block at a time so a transport command can interrupt warmup.
    fn warm_one(&mut self) -> bool {
        let (Some(frame), Some(exec)) = (self.warm_next, self.executor.as_mut()) else {
            return false;
        };
        let frames = self
            .total_frames
            .saturating_sub(frame)
            .min(ENGINE_BLOCK_FRAMES as u64) as usize;
        if frames == 0 {
            self.warm_completed = Some(self.current_frame);
            self.finish_warming();
            return false;
        }
        self.vocal_playing_flag.store(true, Ordering::Relaxed);
        let score_muted = &self.score_muted_nodes;
        exec.render_block_live(
            &self.schedule.tempo,
            self.sample_rate,
            frame,
            frames,
            |id, slice, events| {
                let muted_score = score_muted.contains(&id);
                let start_len = events.len();
                if frame == self.current_frame {
                    self.schedule.append_initial_state(id, frame, events);
                }
                self.schedule
                    .events_for_block(id, frame, slice.frames, events);
                if muted_score {
                    let mut keep = start_len;
                    for idx in start_len..events.len() {
                        if !is_score_note_gesture(&events[idx].kind) {
                            events.swap(keep, idx);
                            keep += 1;
                        }
                    }
                    events.truncate(keep);
                }
            },
            &self.mix_overrides,
            &[],
            &mut self.out_l,
            &mut self.out_r,
            &mut [],
            &mut [],
        );
        self.vocal_playing_flag.store(false, Ordering::Relaxed);
        self.warm_next = Some(frame + frames as u64);
        true
    }

    fn run(&mut self, cmd_rx: mpsc::Receiver<EngineCmd>, stop_flag: Arc<AtomicBool>) {
        while !stop_flag.load(Ordering::Relaxed) {
            // Drain all pending commands
            let mut should_exit = false;
            loop {
                match cmd_rx.try_recv() {
                    Ok(cmd) => {
                        if self.handle_cmd(cmd) {
                            should_exit = true;
                            break;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        should_exit = true;
                        break;
                    }
                }
            }
            if should_exit {
                break;
            }

            let audition_active = !self.active_live_voices.is_empty()
                || self.audition_tail_frames > 0
                || !self.pending_gestures.is_empty()
                || self.noodle_replay.is_some();
            let active = self.playing || audition_active;

            if !active {
                if self.warm_one() {
                    continue;
                }
                // Smoothly decay meters to 0 when paused & idle
                let mut changed = false;
                if self.smooth_master_l > 0.001 || self.smooth_master_r > 0.001 {
                    self.smooth_master_l *= 0.72;
                    self.smooth_master_r *= 0.72;
                    if self.smooth_master_l < 0.001 {
                        self.smooth_master_l = 0.0;
                    }
                    if self.smooth_master_r < 0.001 {
                        self.smooth_master_r = 0.0;
                    }
                    changed = true;
                }
                for i in 0..self.strip_nodes.len().min(64) {
                    if self.smooth_strip_l[i] > 0.001 || self.smooth_strip_r[i] > 0.001 {
                        self.smooth_strip_l[i] *= 0.72;
                        self.smooth_strip_r[i] *= 0.72;
                        if self.smooth_strip_l[i] < 0.001 {
                            self.smooth_strip_l[i] = 0.0;
                        }
                        if self.smooth_strip_r[i] < 0.001 {
                            self.smooth_strip_r[i] = 0.0;
                        }
                        changed = true;
                    }
                }
                if changed {
                    self.publish_snapshot(0);
                }
                match cmd_rx.recv_timeout(Duration::from_millis(16)) {
                    Ok(cmd) => {
                        if self.handle_cmd(cmd) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                continue;
            }

            // Fill the ring to its target depth, not to capacity: every queued frame is
            // monitoring latency on top of the device's own buffer.
            let free = self.producer.slots();
            let queued = RING_CAPACITY_FRAMES.saturating_sub(free);
            if free < ENGINE_BLOCK_FRAMES || queued >= self.telemetry.ring_target_frames() {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }

            self.render_one_block();
        }
    }

    /// Returns `true` on Shutdown.
    fn handle_cmd(&mut self, cmd: EngineCmd) -> bool {
        let changed_mix = match &cmd {
            EngineCmd::SetTrackMix { node_id, mix } => {
                self.mix_overrides.get(node_id).copied().unwrap_or_default() != *mix
            }
            EngineCmd::SetAllMix {
                overrides,
                muted_edges,
            } => {
                muted_edges != &self.muted_edges
                    || overrides.iter().chain(&self.mix_overrides).any(|(id, _)| {
                        overrides.get(id).copied().unwrap_or_default()
                            != self.mix_overrides.get(id).copied().unwrap_or_default()
                    })
            }
            _ => false,
        };
        let edits_audio = changed_mix
            || matches!(
                &cmd,
                EngineCmd::SetFrozenStem(..)
                    | EngineCmd::SetDeviceParam { .. }
                    | EngineCmd::LiveGesture { .. }
                    | EngineCmd::SetScoreMutedNodes(_)
                    | EngineCmd::PlayNoodleReplay { .. }
                    | EngineCmd::StopNoodleReplay
            );
        let transport_changed = matches!(
            &cmd,
            EngineCmd::Play
                | EngineCmd::Pause
                | EngineCmd::Toggle
                | EngineCmd::SeekTick(_)
                | EngineCmd::AllNotesOff
                | EngineCmd::Shutdown
                | EngineCmd::LoadWorkspace(_)
                | EngineCmd::SwapPrepared(_)
        );
        let restart = self.warm_next.is_some() && changed_mix;
        if edits_audio {
            self.warm_completed = None;
        }
        if edits_audio || transport_changed {
            self.finish_warming();
        }
        match cmd {
            EngineCmd::SetFrozenStem(id, stem) => {
                self.audition_cache.invalidate(id, true);
                if let Some(exec) = &mut self.executor {
                    match stem {
                        Some(pcm) => exec.set_frozen_stem(id, pcm),
                        None => {
                            exec.clear_frozen_stem(id);
                            self.chase = true;
                        }
                    }
                }
            }
            EngineCmd::Play => {
                if !self.looping && self.current_frame >= self.total_frames {
                    self.current_frame = 0;
                    self.bounce_player.seek_secs(0.0);
                    self.render_player.seek_secs(0.0);
                    if let Some(exec) = self.executor.as_mut() {
                        exec.reset_all(self.sample_rate);
                        self.chase = true;
                    }
                }
                self.tail_quiet_frames = 0;
                self.playing = true;
                self.publish_snapshot(0);
            }
            EngineCmd::Pause => {
                self.playing = false;
                self.tail_quiet_frames = 0;
                if self.current_frame > self.total_frames {
                    self.current_frame = self.total_frames;
                }
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(self.sample_rate);
                    self.chase = true;
                }
                self.publish_snapshot(0);
            }
            EngineCmd::Toggle => {
                self.playing = !self.playing;
                self.tail_quiet_frames = 0;
                if self.playing {
                    if !self.looping && self.current_frame >= self.total_frames {
                        self.current_frame = 0;
                        self.bounce_player.seek_secs(0.0);
                        self.render_player.seek_secs(0.0);
                        if let Some(exec) = self.executor.as_mut() {
                            exec.reset_all(self.sample_rate);
                            self.chase = true;
                        }
                    }
                } else {
                    if self.current_frame > self.total_frames {
                        self.current_frame = self.total_frames;
                    }
                    if let Some(exec) = self.executor.as_mut() {
                        exec.reset_all(self.sample_rate);
                        self.chase = true;
                    }
                }
                self.publish_snapshot(0);
            }
            EngineCmd::SeekTick(tick) => {
                self.user_seeked = true;
                self.tail_quiet_frames = 0;
                if let Some(old_fade) = self.fading_out.take() {
                    self.retire_off_thread(old_fade.executor, old_fade.plugin_handles);
                }
                let secs = self.topo.spine.ticks_to_seconds(tick).0;
                self.current_frame = ((secs * self.sample_rate as f64).round().max(0.0) as u64)
                    .min(self.total_frames.saturating_sub(1));
                self.bounce_player.seek_secs(secs);
                self.render_player.seek_secs(secs);
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(self.sample_rate);
                    self.chase = true;
                }
                self.start_warming();
                self.publish_snapshot(0);
            }
            EngineCmd::SetLoop(span) => {
                self.loop_span = span;
                self.update_loop_frames();
            }
            EngineCmd::SetLooping(l) => {
                self.looping = l;
            }
            EngineCmd::SetTrackMix { node_id, mix } => {
                if changed_mix {
                    self.audition_cache.invalidate(node_id, false);
                }
                self.mix_overrides.insert(node_id, mix);
            }
            EngineCmd::SetAllMix {
                overrides,
                muted_edges,
            } => {
                for (id, _) in overrides.iter().chain(&self.mix_overrides) {
                    if overrides.get(id).copied().unwrap_or_default()
                        != self.mix_overrides.get(id).copied().unwrap_or_default()
                    {
                        self.audition_cache.invalidate(*id, false);
                    }
                }
                if muted_edges != self.muted_edges {
                    for &(from, to) in muted_edges.symmetric_difference(&self.muted_edges) {
                        self.audition_cache.invalidate(from, false);
                        self.audition_cache.invalidate(to, true);
                    }
                    self.muted_edges = muted_edges;
                    if let Some(exec) = self.executor.as_mut() {
                        exec.set_muted_edges(&self.muted_edges);
                    }
                }
                self.mix_overrides = overrides;
            }
            EngineCmd::SetDeviceParam {
                node_id,
                param,
                value,
            } => {
                self.audition_cache.invalidate(node_id, true);
                let scale = self
                    .topo
                    .devices
                    .iter()
                    .find(|d| d.node_id == node_id)
                    .and_then(|d| d.spec.params.iter().find(|p| p.index == param))
                    .map(|p| p.scale);
                let kind = live_param_gesture(scale, param, value, self.sample_rate);
                // While paused, keep rendering until the glide has landed so it does not
                // finish audibly at the next start.
                let glide_frames = match kind {
                    GestureKind::ParamLinearRamp {
                        duration_frames, ..
                    } => duration_frames as usize,
                    _ => 0,
                };
                self.pending_gestures.push((
                    node_id,
                    GestureEvent {
                        sample_offset: 0,
                        kind,
                    },
                ));
                self.audition_tail_frames = self
                    .audition_tail_frames
                    .max(glide_frames + ENGINE_BLOCK_FRAMES);
            }
            EngineCmd::LiveGesture { node_id, kind } => {
                self.audition_cache.invalidate(node_id, true);
                match kind {
                    GestureKind::NoteOn {
                        voice_slot,
                        tone_id,
                        ..
                    } => {
                        self.active_live_voices
                            .insert((node_id, voice_slot, tone_id.0));
                        self.audition_tail_frames = self.sample_rate as usize;
                    }
                    GestureKind::NoteOff {
                        voice_slot,
                        tone_id,
                        ..
                    } => {
                        self.active_live_voices
                            .remove(&(node_id, voice_slot, tone_id.0));
                        self.audition_tail_frames =
                            self.audition_tail_frames.max(self.sample_rate as usize / 2);
                    }
                    _ => {
                        self.audition_tail_frames =
                            self.audition_tail_frames.max(ENGINE_BLOCK_FRAMES);
                    }
                }
                self.pending_gestures.push((
                    node_id,
                    GestureEvent {
                        sample_offset: 0,
                        kind,
                    },
                ));
            }
            EngineCmd::AllNotesOff => {
                if let Some(replay) = self.noodle_replay.take() {
                    for (slot, tone_id) in replay.active_slots {
                        self.pending_gestures.push((
                            replay.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                    self.telemetry.set_noodle_replay_progress(None);
                }
                let voices: Vec<_> = self.active_live_voices.iter().copied().collect();
                self.active_live_voices.clear();
                for (node_id, voice_slot, tone_id) in voices {
                    self.pending_gestures.push((
                        node_id,
                        GestureEvent {
                            sample_offset: 0,
                            kind: GestureKind::NoteOff {
                                voice_slot,
                                tone_id: DefId(tone_id),
                                release_velocity: 0.0,
                            },
                        },
                    ));
                }
                self.audition_tail_frames = self.audition_tail_frames.min(ENGINE_BLOCK_FRAMES * 4);
            }
            EngineCmd::SetScoreMutedNodes(nodes) => {
                if nodes != self.score_muted_nodes {
                    for &nid in nodes.symmetric_difference(&self.score_muted_nodes) {
                        self.audition_cache.invalidate(nid, true);
                    }
                    if let Some(exec) = self.executor.as_mut() {
                        for &nid in nodes.difference(&self.score_muted_nodes) {
                            exec.reset_node(nid, self.sample_rate);
                        }
                    }
                    self.score_muted_nodes = nodes;
                }
            }
            EngineCmd::PlayNoodleReplay {
                node_id,
                notes,
                bpm,
            } => {
                if let Some(old) = self.noodle_replay.take() {
                    for (slot, tone_id) in old.active_slots {
                        self.pending_gestures.push((
                            old.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                }
                if notes.is_empty() {
                    self.telemetry.set_noodle_replay_progress(None);
                } else {
                    self.audition_cache.invalidate(node_id, true);
                    let bpm_clamped = bpm.clamp(20.0, 360.0);
                    let secs_per_tick = (60.0 / bpm_clamped) / CANONICAL_PPQ as f64;
                    let mut events: Vec<(u64, u8, GestureKind)> =
                        Vec::with_capacity(notes.len() * 2);
                    let mut end_frame = 0u64;
                    for (idx, &(start_rel, dur_ticks, pitch, vel)) in notes.iter().enumerate() {
                        let start_f =
                            ((start_rel.max(0) as f64) * secs_per_tick * self.sample_rate as f64)
                                .round() as u64;
                        let dur_f = ((dur_ticks.max(CANONICAL_PPQ / 16) as f64)
                            * secs_per_tick
                            * self.sample_rate as f64)
                            .round()
                            .max(64.0) as u64;
                        let off_f = start_f.saturating_add(dur_f);
                        end_frame = end_frame.max(off_f);
                        let slot = crate::noodle::AUDITION_VOICE_BASE
                            + (pitch as u16 % crate::noodle::AUDITION_VOICE_COUNT);
                        let tone_raw =
                            0xE000_0000_0000_0000 | ((pitch as u64) << 32) | ((idx as u64) + 1);
                        events.push((
                            start_f,
                            1,
                            GestureKind::NoteOn {
                                voice_slot: slot,
                                voicing_id: DefId(tone_raw),
                                tone_id: DefId(tone_raw),
                                pitch_midi: pitch as f64,
                                velocity: vel.clamp(0.05, 1.0),
                            },
                        ));
                        events.push((
                            off_f,
                            0,
                            GestureKind::NoteOff {
                                voice_slot: slot,
                                tone_id: DefId(tone_raw),
                                release_velocity: 0.0,
                            },
                        ));
                    }
                    events.sort_by_key(|(f, ord, _)| (*f, *ord));
                    let replay_events = events
                        .into_iter()
                        .map(|(frame, _, kind)| NoodleReplayEvent { frame, kind })
                        .collect();
                    self.noodle_replay = Some(NoodleReplayState {
                        node_id,
                        events: replay_events,
                        cursor: 0,
                        frame: 0,
                        end_frame: end_frame.max(1),
                        active_slots: BTreeSet::new(),
                    });
                    self.audition_tail_frames = self.sample_rate as usize;
                    self.telemetry.set_noodle_replay_progress(Some(0.0));
                }
            }
            EngineCmd::StopNoodleReplay => {
                if let Some(old) = self.noodle_replay.take() {
                    for (slot, tone_id) in old.active_slots {
                        self.pending_gestures.push((
                            old.node_id,
                            GestureEvent {
                                sample_offset: 0,
                                kind: GestureKind::NoteOff {
                                    voice_slot: slot,
                                    tone_id: DefId(tone_id),
                                    release_velocity: 0.0,
                                },
                            },
                        ));
                    }
                    self.audition_tail_frames =
                        self.audition_tail_frames.max(ENGINE_BLOCK_FRAMES * 4);
                }
                self.telemetry.set_noodle_replay_progress(None);
            }
            EngineCmd::LoadWorkspace(ws) => {
                // Fallback if sent directly on channel: dispatch onto background loader thread
                let next_seq = self.active_load_seq.saturating_add(1);
                let _ = self.loader_tx.send(LoaderMsg::Prepare {
                    seq: next_seq,
                    ws,
                    is_initial: false,
                    seek_to: None,
                });
            }
            EngineCmd::SwapPrepared(prep) => {
                self.swap_prepared(*prep);
            }
            EngineCmd::LoadAbxClips {
                clips,
                offset_secs,
                enabled,
                hidden_x_is_b,
            } => {
                self.abx_hidden_x_is_b = hidden_x_is_b;
                self.bounce_player.load(clips, offset_secs, enabled);
                self.apply_abx_side();
                self.publish_snapshot(0);
            }
            EngineCmd::SetAbxHiddenX(hidden_x_is_b) => {
                self.abx_hidden_x_is_b = hidden_x_is_b;
                self.apply_abx_side();
            }
            EngineCmd::SwitchAbx(side) => {
                self.abx_side = side;
                self.apply_abx_side();
            }
            EngineCmd::SetAbxCompareActive(active) => {
                self.bounce_player.enabled = active && self.bounce_player.has_clips();
            }
            EngineCmd::SetRenderPlayback(clip) => match clip {
                Some(c) => {
                    let secs = self.current_frame as f64 / self.sample_rate.max(1) as f64;
                    self.render_player.load(vec![c], 0.0, true);
                    self.render_player.seek_secs(secs);
                    self.playing = true;
                    self.publish_snapshot(0);
                }
                None => {
                    self.render_player.clear();
                    self.chase = true;
                    self.publish_snapshot(0);
                }
            },
            EngineCmd::Shutdown => return true,
        }
        if restart {
            self.start_warming();
        }
        false
    }

    fn apply_abx_side(&mut self) {
        let idx = match self.abx_side {
            AbxSide::A => 0,
            AbxSide::B => 1,
            AbxSide::X => usize::from(self.abx_hidden_x_is_b),
        };
        self.bounce_player.switch(idx);
    }

    fn render_one_block(&mut self) {
        let t_start = Instant::now();
        let mut n = ENGINE_BLOCK_FRAMES;
        if self.playing && !self.bounce_player.enabled && self.looping {
            let end = self.loop_frames.map_or(self.total_frames, |(_, end)| end);
            n = (n as u64).min(end.saturating_sub(self.current_frame).max(1)) as usize;
        }
        let sample_rate = self.sample_rate;
        self.vocal_playing_flag
            .store(self.playing, Ordering::Relaxed);

        let (master_l, master_r) =
            if self.playing && self.bounce_player.enabled && self.bounce_player.has_clips() {
                let (ml, mr) = self.bounce_player.render_block(
                    sample_rate,
                    &mut self.out_l[..n],
                    &mut self.out_r[..n],
                    self.looping,
                );
                let piece_secs = self.bounce_player.offset_secs + self.bounce_player.pos_secs;
                self.current_frame = (piece_secs * sample_rate as f64).round().max(0.0) as u64;
                self.strip_peaks_l.fill(0.0);
                self.strip_peaks_r.fill(0.0);
                (ml, mr)
            } else if self.playing && self.render_player.enabled && self.render_player.has_clips() {
                let (ml, mr) = self.render_player.render_block(
                    sample_rate,
                    &mut self.out_l[..n],
                    &mut self.out_r[..n],
                    self.looping,
                );
                let piece_secs = self.render_player.offset_secs + self.render_player.pos_secs;
                self.current_frame = (piece_secs * sample_rate as f64).round().max(0.0) as u64;
                if !self.looping && self.render_player.pos_secs >= self.render_player.span_secs() {
                    self.playing = false;
                }
                self.strip_peaks_l.fill(0.0);
                self.strip_peaks_r.fill(0.0);
                (ml, mr)
            } else if let Some(exec) = self.executor.as_mut() {
                let playing = self.playing;
                self.audition_cache.set_transport_active(playing);
                let frame_pos = self.current_frame;
                let schedule = &self.schedule;
                let chase = playing && std::mem::take(&mut self.chase);
                let pending = &self.pending_gestures;
                let score_muted = &self.score_muted_nodes;
                let replay_ref = self.noodle_replay.as_ref();

                let (mut ml, mut mr) = exec.render_block_live(
                    &schedule.tempo,
                    sample_rate,
                    frame_pos,
                    n,
                    |node_id, slice, out_events| {
                        if playing {
                            let muted_score = score_muted.contains(&node_id);
                            if chase && slice.start_frame == frame_pos {
                                let start_len = out_events.len();
                                schedule.append_initial_state(node_id, frame_pos, out_events);
                                if muted_score {
                                    let mut keep = start_len;
                                    for idx in start_len..out_events.len() {
                                        if !is_score_note_gesture(&out_events[idx].kind) {
                                            out_events.swap(keep, idx);
                                            keep += 1;
                                        }
                                    }
                                    out_events.truncate(keep);
                                }
                            }
                            let before_len = out_events.len();
                            schedule.events_for_block(
                                node_id,
                                slice.start_frame,
                                slice.frames,
                                out_events,
                            );
                            if muted_score {
                                let mut keep = before_len;
                                for idx in before_len..out_events.len() {
                                    if !is_score_note_gesture(&out_events[idx].kind) {
                                        out_events.swap(keep, idx);
                                        keep += 1;
                                    }
                                }
                                out_events.truncate(keep);
                            }
                        }
                        if let Some(replay) = replay_ref
                            && replay.node_id == node_id
                        {
                            let r_start = replay.frame;
                            let r_end = r_start.saturating_add(n as u64);
                            for ev in &replay.events[replay.cursor..] {
                                if ev.frame >= r_end {
                                    break;
                                }
                                if ev.frame >= r_start {
                                    let sample_offset = (ev.frame - r_start)
                                        .min(slice.frames.saturating_sub(1) as u64)
                                        as u32;
                                    let ge = GestureEvent {
                                        sample_offset,
                                        kind: ev.kind,
                                    };
                                    let at = out_events
                                        .partition_point(|e| e.sample_offset <= ge.sample_offset);
                                    out_events.insert(at, ge);
                                }
                            }
                        }
                        for &(target_node, ev) in pending {
                            if target_node == node_id {
                                let at = out_events
                                    .partition_point(|e| e.sample_offset <= ev.sample_offset);
                                out_events.insert(at, ev);
                            }
                        }
                    },
                    &self.mix_overrides,
                    &self.strip_nodes,
                    &mut self.out_l[..n],
                    &mut self.out_r[..n],
                    &mut self.strip_peaks_l[..self.strip_nodes.len()],
                    &mut self.strip_peaks_r[..self.strip_nodes.len()],
                );
                let block_budget = ((n as f64 / sample_rate as f64) * 1_000_000.0).max(1.0);
                for &(nid, us) in exec.node_micros() {
                    let pct = ((us as f64 / block_budget) * 100.0).clamp(0.0, 999.0) as f32;
                    if let Some(entry) = self.smooth_node_cpu.get_mut(&nid) {
                        *entry = *entry * 0.75 + pct * 0.25;
                    }
                }
                self.telemetry.publish_node_cpu(&self.smooth_node_cpu);
                self.pending_gestures.clear();

                // Equal-power crossfade from retiring revision -> freshly swapped revision (~10.67 ms)
                if let Some(mut old) = self.fading_out.take() {
                    if let Some(old_exec) = old.executor.as_mut() {
                        old.audition_cache.set_transport_active(playing);
                        let old_sched = &old.schedule;
                        old_exec.render_block_live(
                            &old_sched.tempo,
                            sample_rate,
                            frame_pos,
                            n,
                            |node_id, slice, out_events| {
                                if playing {
                                    old_sched.events_for_block(
                                        node_id,
                                        slice.start_frame,
                                        slice.frames,
                                        out_events,
                                    );
                                }
                            },
                            &self.mix_overrides,
                            &[],
                            &mut self.xfade_l[..n],
                            &mut self.xfade_r[..n],
                            &mut [],
                            &mut [],
                        );
                        let mut peak_l = 0.0_f32;
                        let mut peak_r = 0.0_f32;
                        for i in 0..n {
                            let pos = old.xfade_pos + i;
                            if pos < old.xfade_len {
                                let t = (pos as f32 + 0.5) / old.xfade_len as f32;
                                let angle = t * std::f32::consts::FRAC_PI_2;
                                let g_old = angle.cos();
                                let g_new = angle.sin();
                                self.out_l[i] = self.xfade_l[i] * g_old + self.out_l[i] * g_new;
                                self.out_r[i] = self.xfade_r[i] * g_old + self.out_r[i] * g_new;
                            }
                            peak_l = peak_l.max(self.out_l[i].abs());
                            peak_r = peak_r.max(self.out_r[i].abs());
                        }
                        ml = peak_l;
                        mr = peak_r;
                    }
                    old.xfade_pos = old.xfade_pos.saturating_add(n);
                    if old.xfade_pos >= old.xfade_len {
                        self.retire_off_thread(old.executor, old.plugin_handles);
                    } else {
                        self.fading_out = Some(old);
                    }
                }

                if playing {
                    self.advance_playhead(n as u64, ml.max(mr));
                }
                // Advance active noodle replay audition clock & track active slots
                if let Some(replay) = self.noodle_replay.as_mut() {
                    let r_end = replay.frame.saturating_add(n as u64);
                    while replay.cursor < replay.events.len()
                        && replay.events[replay.cursor].frame < r_end
                    {
                        match replay.events[replay.cursor].kind {
                            GestureKind::NoteOn {
                                voice_slot,
                                tone_id,
                                ..
                            } => {
                                replay.active_slots.insert((voice_slot, tone_id.0));
                            }
                            GestureKind::NoteOff {
                                voice_slot,
                                tone_id,
                                ..
                            } => {
                                replay.active_slots.remove(&(voice_slot, tone_id.0));
                            }
                            _ => {}
                        }
                        replay.cursor += 1;
                    }
                    replay.frame = r_end;
                    let prog =
                        (replay.frame as f32 / replay.end_frame.max(1) as f32).clamp(0.0, 1.0);
                    self.telemetry.set_noodle_replay_progress(Some(prog));
                    if replay.frame >= replay.end_frame && replay.cursor >= replay.events.len() {
                        self.noodle_replay = None;
                        self.telemetry.set_noodle_replay_progress(None);
                        self.audition_tail_frames = self.sample_rate as usize;
                    }
                }
                if self.active_live_voices.is_empty()
                    && self.noodle_replay.is_none()
                    && self.audition_tail_frames > 0
                {
                    self.audition_tail_frames = self.audition_tail_frames.saturating_sub(n);
                }
                (ml, mr)
            } else {
                self.out_l[..n].fill(0.0);
                self.out_r[..n].fill(0.0);
                if self.playing {
                    self.advance_playhead(n as u64, 0.0);
                }
                (0.0, 0.0)
            };

        // Push stereo block into SPSC ring buffer
        let mut written = 0u64;
        for i in 0..n {
            if self.producer.push([self.out_l[i], self.out_r[i]]).is_ok() {
                written += 1;
            } else {
                break;
            }
        }
        if written > 0 {
            self.cursors.commit_write(written);
        }

        // Smooth meter ballistics (fast attack, smooth release)
        self.smooth_master_l = master_l.max(self.smooth_master_l * 0.86);
        self.smooth_master_r = master_r.max(self.smooth_master_r * 0.86);
        for i in 0..self.strip_nodes.len().min(64) {
            self.smooth_strip_l[i] = self.strip_peaks_l[i].max(self.smooth_strip_l[i] * 0.86);
            self.smooth_strip_r[i] = self.strip_peaks_r[i].max(self.smooth_strip_r[i] * 0.86);
        }

        let block_budget_us = (n as f64 / sample_rate as f64) * 1_000_000.0;
        let elapsed_us = t_start.elapsed().as_secs_f64() * 1_000_000.0;
        let cpu_permille =
            ((elapsed_us / block_budget_us.max(1.0)) * 1000.0).clamp(0.0, 9999.0) as u32;

        self.publish_snapshot(cpu_permille);
    }

    fn update_loop_frames(&mut self) {
        let frame =
            |t| (self.topo.spine.ticks_to_seconds(t).0 * self.sample_rate as f64).round() as u64;
        self.loop_frames = self.loop_span.filter(|s| s.end > s.start).map(|s| {
            let start = frame(s.start);
            (start, frame(s.end).max(start.saturating_add(1)))
        });
    }

    fn advance_playhead(&mut self, frames: u64, block_peak: f32) {
        let next = self.current_frame.saturating_add(frames);
        if self.looping
            && let Some((loop_start, loop_end)) = self.loop_frames
            && next >= loop_end
        {
            self.current_frame = loop_start;
            self.tail_quiet_frames = 0;
            if let Some(exec) = self.executor.as_mut() {
                exec.reset_all(self.sample_rate);
                self.chase = true;
            }
            return;
        }
        if next >= self.total_frames {
            if self.looping {
                self.current_frame = 0;
                self.tail_quiet_frames = 0;
                if let Some(exec) = self.executor.as_mut() {
                    exec.reset_all(self.sample_rate);
                    self.chase = true;
                }
            } else {
                // Keep rendering past score end so reverbs, delays, and natural note
                // releases ring out completely, sleeping playback once audio goes quiet.
                let quiet_start = self
                    .schedule
                    .last_event_frame()
                    .map_or(self.total_frames, |last| {
                        self.total_frames.max(last.saturating_add(1))
                    });
                let past = next.saturating_sub(quiet_start);
                let min_tail = (LIVE_TAIL_MIN_SECS * self.sample_rate as f64) as u64;
                let max_tail_secs = explicit_tail_seconds(&self.topo)
                    .unwrap_or(0.0)
                    .max(LIVE_TAIL_MAX_SECS);
                let max_tail = (max_tail_secs * self.sample_rate as f64) as u64;
                let silence_hold = (LIVE_TAIL_SILENCE_HOLD_SECS * self.sample_rate as f64) as usize;

                if next >= quiet_start && past >= min_tail && block_peak < LIVE_TAIL_SILENCE_PEAK {
                    self.tail_quiet_frames = self.tail_quiet_frames.saturating_add(frames as usize);
                } else {
                    self.tail_quiet_frames = 0;
                }

                if self.tail_quiet_frames >= silence_hold || past >= max_tail {
                    self.current_frame = self.total_frames;
                    self.playing = false;
                    self.tail_quiet_frames = 0;
                    if let Some(exec) = self.executor.as_mut() {
                        exec.reset_all(self.sample_rate);
                        self.chase = true;
                    }
                } else {
                    self.current_frame = next;
                }
            }
        } else {
            self.current_frame = next;
            self.tail_quiet_frames = 0;
        }
    }

    fn publish_snapshot(&mut self, cpu_permille: u32) {
        self.seq = self.seq.wrapping_add(1);
        let tick_frame = self.current_frame.min(self.total_frames);
        let secs = Seconds(tick_frame as f64 / self.sample_rate as f64);
        let tick = self.schedule.tempo.seconds_to_tick(secs);
        let mut snap = ShmTelemetrySnapshot {
            sequence: self.seq,
            playing: u32::from(self.playing),
            sample_rate: self.sample_rate,
            current_frame: self.current_frame,
            current_tick: tick.0,
            underrun_count: self.cursors.underrun_count(),
            cpu_load_permille: cpu_permille,
            active_strips: self.strip_nodes.len().min(64) as u32,
            master_peak_l: self.smooth_master_l,
            master_peak_r: self.smooth_master_r,
            strip_peak_l: self.smooth_strip_l,
            strip_peak_r: self.smooth_strip_r,
            ..ShmTelemetrySnapshot::default()
        };
        if snap.sample_rate == 0 {
            snap.sample_rate = DEFAULT_SAMPLE_RATE;
        }
        let auditioning = !self.active_live_voices.is_empty()
            || self.audition_tail_frames > 0
            || self.noodle_replay.is_some();
        self.telemetry.publish(snap, auditioning);
        if let Some(writer) = &mut self.shm_writer {
            writer.publish(&snap);
        }
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

impl Drop for EngineWorker {
    fn drop(&mut self) {
        if let Some(old_fade) = self.fading_out.take() {
            let _ = self.loader_tx.send(LoaderMsg::Retire {
                executor: old_fade.executor,
                plugin_handles: old_fade.plugin_handles,
            });
        }
        let exec = self.executor.take();
        let handles = std::mem::take(&mut self.plugin_handles);
        if exec.is_some() || !handles.is_empty() {
            let _ = self.loader_tx.send(LoaderMsg::Retire {
                executor: exec,
                plugin_handles: handles,
            });
        }
    }
}

/// Invert `FormSpine::ticks_to_seconds` monotonically via binary search so telemetry
/// `current_tick` matches exact tempo curves (including `LinearRamp`).
pub fn seconds_to_tick(spine: &FormSpine, target: Seconds) -> ScoreTick {
    let end = spine
        .sections
        .last()
        .map(|s| s.span.end.0)
        .unwrap_or(CANONICAL_PPQ * 16);
    if target.0 <= 0.0 || end <= 0 {
        return ScoreTick::ZERO;
    }
    let total_s = spine.ticks_to_seconds(ScoreTick(end)).0;
    if target.0 >= total_s {
        return ScoreTick(end);
    }
    let mut lo: i64 = 0;
    let mut hi: i64 = end;
    for _ in 0..36 {
        let mid = lo + (hi - lo) / 2;
        if spine.ticks_to_seconds(ScoreTick(mid)).0 < target.0 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    ScoreTick(hi)
}

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_engine_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{DeviceExtraSpec, SendRoute};

    #[test]
    fn desk_engine_wires_vocal_playback_external_plugin_fallback_and_bus_pan() {
        let src = r#"piece desk_wiring_demo
meter 4/4
tempo 120bpm
key C major
form verse:2
harmony verse = | Cmaj7 | G |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score {
    | c5:h d5:h | e5:w |
  }
  lyrics "hold on | home"
}

track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -2.0dB
"#;
        let mut ws = compile_source_str("desk_wiring_demo.mz", src).expect("compile fixture");
        // Mark the insert FX as an optional unavailable external plugin with DeviceExtraSpec
        let insert_id = ws.topology.tracks[0].insert_nodes[0];
        let insert_dev = ws
            .topology
            .devices
            .iter_mut()
            .find(|d| d.node_id == insert_id)
            .unwrap();
        insert_dev.spec.category = DeviceCategory::ExternalPlugin;
        insert_dev.plugin_bundle_id = Some("missing_desk_optional_fx".to_owned());
        insert_dev.extra = Some(Box::new(DeviceExtraSpec {
            plugin_state_path: Some("missing.json".to_owned()),
            clap_param_values: vec![(7, 0.25)],
            offline_render: false,
            ..Default::default()
        }));

        // Add hard-right aux bus routed via extra_sends
        let aux_id = NodeId(901);
        let master_id = ws
            .topology
            .buses
            .iter()
            .find(|b| b.bus_id == "master")
            .unwrap()
            .node_id;
        let bus_spec = builtin_device_specs()
            .into_iter()
            .find(|s| s.type_id == "bus.stereo")
            .unwrap();
        ws.topology.devices.push(DeviceInstanceSpec {
            node_id: aux_id,
            path: "aux_r".to_owned(),
            spec: bus_spec,
            param_values: vec![(ParamIdx(0), 0.0)],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
        ws.topology.buses.push(BusBinding {
            bus_id: "aux_r".to_owned(),
            node_id: aux_id,
            insert_nodes: Vec::new(),
            output_bus: Some("master".to_owned()),
            gain_db: 0.0,
            pan: 1.0,
        });
        ws.topology
            .edges
            .retain(|e| !(e.to == master_id && !e.is_sidechain));
        ws.topology.edges.push(AudioEdge {
            from: aux_id,
            to: master_id,
            gain_db: 0.0,
            is_sidechain: false,
        });
        ws.topology.tracks[0].extra_sends.push(SendRoute {
            bus_id: "aux_r".to_owned(),
            gain_db: 0.0,
            pre_fader: true,
        });

        let span = ws.topology.spine.sections[0].span;
        let clip = render_workspace_span_clip("vocal_test", &ws, span, DEFAULT_SAMPLE_RATE)
            .expect("bounce clip succeeds with vocal playback + external plugin fallback");
        let l_peak = clip
            .frames
            .iter()
            .fold(0.0_f32, |acc, &[l, _]| acc.max(l.abs()));
        let r_peak = clip
            .frames
            .iter()
            .fold(0.0_f32, |acc, &[_, r]| acc.max(r.abs()));
        assert!(
            l_peak < 1e-5,
            "hard-right bus pan should silence left channel, got {l_peak}"
        );
        assert!(
            r_peak > 0.005,
            "hard-right bus pan + VocalPlaybackKernel should produce audible right channel, got {r_peak}"
        );

        // Verify DeskVocalKernel outputs silence when paused and audio when playing
        let playing = Arc::new(AtomicBool::new(false));
        let buf = Arc::new(VocalAudioBuffer::new(48_000, vec![0.5; 256], vec![-0.5; 256]).unwrap());
        let mut vk = DeskVocalKernel {
            inner: VocalPlaybackKernel::new(NodeId(42), buf),
            playing: playing.clone(),
        };
        vk.reset(48_000);
        let mut out_l = [0.0_f32; 64];
        let mut out_r = [0.0_f32; 64];
        let slice = TransportSlice {
            start_tick: ScoreTick::ZERO,
            end_tick: ScoreTick(1000),
            start_frame: 0,
            frames: 64,
        };
        {
            let mut outputs = [&mut out_l[..], &mut out_r[..]];
            vk.process(
                slice,
                &[],
                &mut AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut outputs,
                    frames: 64,
                    sample_rate: 48_000,
                },
            );
        }
        assert!(out_l.iter().all(|&s| s == 0.0));
        playing.store(true, Ordering::Relaxed);
        {
            let mut outputs = [&mut out_l[..], &mut out_r[..]];
            vk.process(
                slice,
                &[],
                &mut AudioBlock {
                    inputs: &[],
                    sidechain: &[],
                    outputs: &mut outputs,
                    frames: 64,
                    sample_rate: 48_000,
                },
            );
        }
        assert!((out_l[0] - 0.5).abs() < 1e-6);
        assert!((out_r[0] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn hot_reload_mid_playback_has_zero_dropout_and_swaps_to_new_revision() {
        let src_v1 = r#"piece seamless_reload_test
meter 4/4
tempo 120bpm
key C major
form main:8
harmony main = | Cmaj7 | Cmaj7 | Fmaj7 | G7 | Cmaj7 | Am7 | Dm7 | G7 |

part pad in main : Poly {
  score {
    | c4:w | e4:w | f4:w | g4:w | c4:w | a3:w | d4:w | g4:w |
  }
}

track pad = pad -> synth.studio() -> master @ -4.0dB
"#;
        let src_v2 = src_v1.replace("@ -4.0dB", "@ -1.0dB");
        let ws1 = compile_source_str("seamless_reload_test.mz", src_v1).expect("compile v1");
        let ws2 = compile_source_str("seamless_reload_test.mz", &src_v2).expect("compile v2");

        // Real-time paced silent NullSink (`fast_null_sink = false`) so ring-buffer underruns
        // would show up immediately if the audio producer thread ever stalled on reload!
        let engine = EngineHandle::start(ws1, ScoreTick::ZERO, true, false, None)
            .expect("start silent engine");
        assert!(
            engine.wait_until_ready(Duration::from_secs(10)),
            "initial workspace load ready"
        );
        let gen1 = engine.loaded_generation();
        assert!(gen1 >= 1);

        engine.send(EngineCmd::Play);
        let warmup_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < warmup_deadline {
            let snap = engine.telemetry();
            if snap.current_frame >= 2048 && snap.master_peak_l.max(snap.master_peak_r) > 1e-4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let pre = engine.telemetry();
        assert!(
            pre.playing != 0,
            "engine should be playing before hot-reload"
        );
        assert!(
            pre.master_peak_l.max(pre.master_peak_r) > 1e-4,
            "v1 audio must be audible before hot-reload"
        );
        let underruns_before = engine.underrun_count();

        // Trigger off-thread hot-reload mid-playback!
        engine.load_workspace(ws2);

        let swap_deadline = Instant::now() + Duration::from_secs(5);
        let mut min_peak_during_swap = f32::MAX;
        let mut swapped = false;
        while Instant::now() < swap_deadline {
            let snap = engine.telemetry();
            let pk = snap.master_peak_l.max(snap.master_peak_r);
            min_peak_during_swap = min_peak_during_swap.min(pk);
            if engine.loaded_generation() > gen1 {
                swapped = true;
                // Let crossfade complete and render a few blocks of v2
                std::thread::sleep(Duration::from_millis(40));
                break;
            }
            std::thread::sleep(Duration::from_millis(3));
        }

        let post = engine.telemetry();
        let underruns_after = engine.underrun_count();
        engine.shutdown();

        assert!(swapped, "background loader must swap in v2 revision");
        assert_eq!(
            underruns_after, underruns_before,
            "mid-playback hot-reload must produce ZERO ring-buffer underruns"
        );
        assert!(
            post.playing != 0,
            "playing state must be preserved across same-piece reload"
        );
        assert!(
            post.current_frame > pre.current_frame,
            "playhead must continue advancing smoothly across reload"
        );
        assert!(
            min_peak_during_swap > 1e-4 && post.master_peak_l.max(post.master_peak_r) > 1e-4,
            "audio output must remain continuously audible through crossfade (min={min_peak_during_swap}, post={})",
            post.master_peak_l.max(post.master_peak_r)
        );
    }

    #[test]
    fn live_playback_rings_out_past_score_end_and_auto_sleeps_when_quiet() {
        // 1 beat at 120bpm (= 0.5s = 24,000 frames) with a long reverb tail and NO `tail` decl.
        let src = r#"
piece ring_out_test
tempo 120bpm
meter 1/4
form main:1
part p in main : Poly { score { | C4:q | } }
track t = p -> synth.studio({ release: 0.4s }) -> [fx.reverb({ mix: 0.65, decay: 0.85 })] -> master
"#;
        let ws = compile_source_str("ring_out_test.mz", src).expect("compile");
        let score_frames = (0.5 * DEFAULT_SAMPLE_RATE as f64).ceil() as u64;

        let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None)
            .expect("start fast silent engine");
        assert!(engine.wait_until_ready(Duration::from_secs(5)));

        engine.send(EngineCmd::Play);
        let mut saw_ringing_past_end = false;
        let mut saw_audible_in_tail = false;
        let mut auto_stopped = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let snap = engine.telemetry();
            if snap.playing != 0 && snap.current_frame > score_frames + 4096 {
                saw_ringing_past_end = true;
                if snap.master_peak_l.max(snap.master_peak_r) > 1e-4 {
                    saw_audible_in_tail = true;
                }
            }
            if saw_ringing_past_end && snap.playing == 0 {
                auto_stopped = true;
                assert_eq!(
                    snap.current_frame, score_frames,
                    "auto-stop should park playhead cleanly at score end"
                );
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        engine.shutdown();

        assert!(
            saw_ringing_past_end,
            "live playback must continue past score end instead of cutting off abruptly"
        );
        assert!(
            saw_audible_in_tail,
            "reverb/release tail must remain audibly ringing past score end"
        );
        assert!(
            auto_stopped,
            "live playback must automatically sleep once tail decays below silence floor"
        );
    }

    #[test]
    fn score_mute_silences_written_notes_while_keeping_live_noodle_and_replay_audible() {
        let src = r#"
piece score_mute_test
tempo 120bpm
meter 4/4
form main:4
part p in main : Poly { score { | C4:w | E4:w | G4:w | C5:w | } }
track lead = p -> synth.studio() -> master
"#;
        let ws = compile_source_str("score_mute_test.mz", src).expect("compile");
        let lead_node = ws.topology.tracks[0]
            .instrument_node
            .expect("instrument node");

        let engine = EngineHandle::start(ws, ScoreTick::ZERO, true, true, None)
            .expect("start fast silent engine");
        assert!(engine.wait_until_ready(Duration::from_secs(5)));

        // 1. Mute lead's written score BEFORE playing -> playback advances silently!
        let mut muted = BTreeSet::new();
        muted.insert(lead_node);
        engine.send(EngineCmd::SetScoreMutedNodes(muted));
        engine.send(EngineCmd::Play);

        let mut peak_while_score_muted = 0.0_f32;
        let d1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d1 {
            let snap = engine.telemetry();
            peak_while_score_muted =
                peak_while_score_muted.max(snap.master_peak_l.max(snap.master_peak_r));
            if snap.current_frame >= 16_384 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            peak_while_score_muted < 1e-4,
            "score-muted track must silence written score notes during playback, got peak {peak_while_score_muted}"
        );

        // 2. While STILL score-muted and playing, trigger a LiveGesture on the exact same node -> MUST sound!
        engine.send(EngineCmd::LiveGesture {
            node_id: lead_node,
            kind: GestureKind::NoteOn {
                voice_slot: crate::noodle::AUDITION_VOICE_BASE,
                voicing_id: DefId(999),
                tone_id: DefId(999),
                pitch_midi: 69.0,
                velocity: 0.9,
            },
        });
        let mut peak_live_noodle = 0.0_f32;
        let d2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d2 {
            let snap = engine.telemetry();
            peak_live_noodle = peak_live_noodle.max(snap.master_peak_l.max(snap.master_peak_r));
            if peak_live_noodle > 1e-3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            peak_live_noodle > 1e-3,
            "live noodling on a score-muted track must sound through its instrument & FX, got {peak_live_noodle}"
        );

        // 3. Pause and audition a Replay Buffer phrase via PlayNoodleReplay -> MUST sound!
        engine.send(EngineCmd::Pause);
        engine.send(EngineCmd::AllNotesOff);
        std::thread::sleep(Duration::from_millis(30));
        engine.send(EngineCmd::PlayNoodleReplay {
            node_id: lead_node,
            notes: vec![
                (0, CANONICAL_PPQ / 2, 60, 0.85),
                (CANONICAL_PPQ / 2, CANONICAL_PPQ / 2, 64, 0.85),
            ],
            bpm: 120.0,
        });
        let mut peak_replay = 0.0_f32;
        let d3 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d3 {
            let snap = engine.telemetry();
            peak_replay = peak_replay.max(snap.master_peak_l.max(snap.master_peak_r));
            if peak_replay > 1e-3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        engine.shutdown();

        assert!(
            peak_replay > 1e-3,
            "PlayNoodleReplay must audition captured notes cleanly, got {peak_replay}"
        );
    }

    #[test]
    fn desk_vocal_synth_requests_forward_opts_and_preserve_section_voices() {
        let src = r#"piece desk_vocal_sections
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 5.1Hz, depth = 24c, delay = 210ms)
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 5.9Hz, depth = 38c, delay = 150ms)
}

track vocal = lead_vox -> vocal.synth(
  control_mode = "melody",
  cfg = 4.1,
  steps = 48,
  seed = 707,
  scoop_cents = -50c,
  fall_cents = -25c
) -> master
"#;
        let ws = compile_source_str("desk_vocal_sections.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"];
        let perf = ws.part_performance.get("lead_vox");
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();

        let reqs = build_vocal_synth_requests_for_track(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            &topo,
        )
        .unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].voice_id, "alto_warm");
        assert_eq!(reqs[1].voice_id, "tenor_bright");
        for req in &reqs {
            assert_eq!(req.control_mode.as_deref(), Some("melody"));
            assert!((req.cfg.unwrap() - 4.1).abs() < 1e-4);
            assert_eq!(req.steps, Some(48));
            assert_eq!(req.seed, Some(707));
        }
        assert!((reqs[0].notes[0].vibrato_rate_hz - 5.1).abs() < 1e-4);
        assert!((reqs[0].notes[0].vibrato_depth_cents - 24.0).abs() < 1e-3);
        assert!((reqs[0].notes[0].scoop_cents + 50.0).abs() < 1e-3);
        assert!((reqs[0].notes[0].fall_cents + 25.0).abs() < 1e-3);
        assert!((reqs[1].notes[0].vibrato_rate_hz - 5.9).abs() < 1e-4);
        assert!((reqs[1].notes[0].vibrato_depth_cents - 38.0).abs() < 1e-3);
    }

    #[test]
    fn extract_vocals_merges_partial_vibrato_without_cross_section_bleed() {
        let src = r#"piece desk_vocal_partial_vib
meter 4/4
tempo 120bpm
key C major
form verse:1 bridge:1 chorus:1
harmony verse = | Cmaj7 |
harmony bridge = | Am7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

part lead_vox in bridge : Vocal(voice = "alto_warm", mode = Melody) {
  score { | e5:h f5:h | }
  lyrics "stay warm"
  with { vibrato_depth: 40c }
}

part lead_vox in chorus : Vocal(voice = "alto_warm", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 6.1Hz, depth = 46c, delay = 120ms)
}

track vocal = lead_vox -> vocal.synth(vibrato_rate = 5.0Hz) -> master
"#;
        let ws = compile_source_str("desk_vocal_partial_vib.mz", src).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let tr = &topo.tracks[0];
        let dev = topo
            .devices
            .iter()
            .find(|d| Some(d.node_id) == tr.instrument_node)
            .unwrap();
        let part = &ws.parts["lead_vox"];
        let perf = ws.part_performance.get("lead_vox");
        let performed = lower_part_performed(part, perf, &topo.spine).unwrap();

        let reqs = build_vocal_synth_requests_for_track(
            &ws,
            "lead_vox",
            Some(dev),
            &performed.tones,
            DEFAULT_SAMPLE_RATE,
            &topo,
        )
        .unwrap();
        assert_eq!(reqs.len(), 1);
        let notes = &reqs[0].notes;
        assert_eq!(notes.len(), 6);

        // Verse: inherits device vibrato_rate=5.0Hz + default depth/delay, no bleed from chorus
        for n in &notes[0..2] {
            assert!((n.vibrato_rate_hz - 5.0).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS).abs() < 1e-3);
            assert!((n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4);
        }
        // Bridge: partial vibrato_depth=40c merges over device rate=5.0Hz + default delay
        for n in &notes[2..4] {
            assert!((n.vibrato_rate_hz - 5.0).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 40.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4);
        }
        // Chorus: full explicit vibrato
        for n in &notes[4..6] {
            assert!((n.vibrato_rate_hz - 6.1).abs() < 1e-4);
            assert!((n.vibrato_depth_cents - 46.0).abs() < 1e-3);
            assert!((n.vibrato_delay_s - 0.12).abs() < 1e-4);
        }
    }
}
