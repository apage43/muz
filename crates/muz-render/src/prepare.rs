//! Building a render: performed events, kernels (external plugins, vocals,
//! built-in devices), source digests and the executor.

use crate::vocals::{CANONICAL_VOCAL_SAMPLE_RATE, build_vocal_synth_requests, vocal_piece_frames};
use crate::{PluginSubstitute, RenderError, RenderWarning, asset_source_digest, song_end_frame};
use muz_graph::{AuditionCache, GraphExecutor};
use muz_kernels::{GainKernel, StudioSynthKernel, instantiate_kernel};
use muz_perform::{GestureSchedule, PerformedPart, lower_part_performed};
use muz_plugins::vocal_runner::{
    VocalFallbackPolicy, VocalRenderOutput, mix_vocal_renders, synthesize_vocals_builtin,
    synthesize_vocals_for_piece,
};
use muz_plugins::{
    ActivationConfig, HostedPluginKernel, MainThreadHost, PluginHandle, RenderMode,
    VocalAudioBuffer, VocalPlaybackKernel, plugin_input_fingerprint, resolve_external_automations,
};
use muz_proto::VocalSynthRequest;
use muz_rt::AudioKernel;
use muz_score::CompiledWorkspace;
use muz_types::{DeviceCategory, DeviceInstanceSpec, NodeId, SessionTopology, TrackBinding};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

/// What happens when the external vocal backend fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VocalFallback {
    /// The failure fails the render.
    #[default]
    Error,
    /// The built-in formant voice sings instead, with a warning.
    AllowBuiltin,
    /// Every vocal part is sung by the built-in voice; no backend is asked.
    ForceBuiltin,
}

impl VocalFallback {
    /// [`Self::AllowBuiltin`] when `MZ_VOCAL_ALLOW_FALLBACK` allows it.
    pub fn from_env() -> Self {
        if VocalFallbackPolicy::from_env().allows_builtin() {
            Self::AllowBuiltin
        } else {
            Self::Error
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VocalPolicy {
    /// Re-synthesize every phrase instead of reading the vocal cache.
    pub fresh: bool,
    pub fallback: VocalFallback,
}

#[derive(Clone, Copy, Debug)]
pub struct PrepareOptions {
    pub sample_rate: u32,
    /// Activate hosted plugins in their offline (non-real-time) mode.
    pub offline: bool,
    pub vocals: VocalPolicy,
    /// Attach an audition cache (live profiling).
    pub audition: bool,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            sample_rate: crate::DEFAULT_SAMPLE_RATE,
            offline: true,
            vocals: VocalPolicy::default(),
            audition: false,
        }
    }
}

/// Hosted plugins of a render. Dropped after the executor, whose kernels
/// hold the plugins' processors.
pub(crate) struct PluginSession {
    pub(crate) host: MainThreadHost,
    pub(crate) handles: BTreeMap<NodeId, PluginHandle>,
}

impl Drop for PluginSession {
    fn drop(&mut self) {
        for (_, handle) in std::mem::take(&mut self.handles) {
            let _ = self.host.unload(handle);
        }
    }
}

/// A piece ready to render.
pub struct PreparedRender {
    // Field order is drop order: the executor owns hosted plugin processors
    // and must go before the session deactivates their controllers.
    pub executor: GraphExecutor,
    pub(crate) plugins: PluginSession,
    pub topology: SessionTopology,
    pub schedule: GestureSchedule,
    pub audition: Option<AuditionCache>,
    pub sample_rate: u32,
    /// Problems met while preparing that did not stop it.
    pub warnings: Vec<RenderWarning>,
    /// Render mode each hosted plugin accepted.
    pub plugin_modes: Vec<(NodeId, Option<RenderMode>)>,
    /// Plugin reference (bundle id or path) of each external plugin node.
    pub(crate) plugin_labels: BTreeMap<NodeId, String>,
}

pub(crate) fn is_external_plugin_device(dev: &DeviceInstanceSpec) -> bool {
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

pub(crate) fn combine_digest(a: u64, b: u64) -> u64 {
    let mut h = a ^ 0x9e37_79b9_7f4a_7c15;
    h ^= b.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Synthesizes one part's vocal requests and mixes them to `total_frames`
/// at `sample_rate`, following `policy`.
pub fn synthesize_vocal_part(
    part_id: &str,
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    has_lyrics: bool,
    policy: &VocalPolicy,
    sample_rate: u32,
    total_frames: u64,
) -> Result<(VocalRenderOutput, Vec<RenderWarning>), RenderError> {
    let mut warnings = Vec::new();
    let mut outputs = Vec::with_capacity(requests.len());
    let mut resolution = None;
    let vocal_error = |error| RenderError::Vocal {
        part: part_id.to_owned(),
        error,
    };
    for req in requests {
        if policy.fallback == VocalFallback::ForceBuiltin {
            outputs.push(synthesize_vocals_builtin(req, None, policy.fresh).map_err(vocal_error)?);
            continue;
        }
        let allow = if policy.fallback == VocalFallback::AllowBuiltin {
            VocalFallbackPolicy::AllowBuiltin
        } else {
            VocalFallbackPolicy::Error
        };
        let outcome = synthesize_vocals_for_piece(req, piece_root, None, policy.fresh, allow)
            .map_err(vocal_error)?;
        if let Some(failure) = outcome.backend_failure {
            if !warnings
                .iter()
                .any(|w| matches!(w, RenderWarning::VocalBackendFailed { .. }))
            {
                warnings.push(RenderWarning::VocalBackendFailed {
                    part: part_id.to_owned(),
                    message: failure.to_string(),
                });
            }
        } else {
            resolution = Some(outcome.resolution);
        }
        outputs.push(outcome.output);
    }
    let mixed = mix_vocal_renders(outputs, sample_rate, total_frames);
    let reason = match (&policy.fallback, &resolution) {
        (VocalFallback::ForceBuiltin, _) => {
            has_lyrics.then_some(muz_plugins::vocal_runner::VocalFallbackReason::ExplicitBuiltin)
        }
        _ if !warnings.is_empty() => None,
        (_, Some(resolution)) => resolution.builtin_fallback_reason(&mixed, has_lyrics),
        (_, None) => None,
    };
    if let Some(reason) = reason {
        warnings.push(RenderWarning::VocalBuiltin {
            part: part_id.to_owned(),
            reason,
        });
    }
    Ok((mixed, warnings))
}

impl PreparedRender {
    /// Performs every unmuted part of `topology` (a topology from
    /// [`crate::ensure_renderable_topology`], possibly adjusted by the
    /// caller), builds every kernel and compiles the graph.
    pub fn prepare(
        ws: &CompiledWorkspace,
        mut topology: SessionTopology,
        options: &PrepareOptions,
    ) -> Result<Self, RenderError> {
        let rate = options.sample_rate;
        let mut warnings = Vec::new();
        if ws.topology.tracks.is_empty() && !ws.parts.is_empty() {
            warnings.push(RenderWarning::AutoInstrumented {
                parts: ws.parts.keys().cloned().collect(),
            });
        }

        let mut performed: BTreeMap<NodeId, PerformedPart> = BTreeMap::new();
        for tr in topology.tracks.iter().filter(|tr| !tr.mute) {
            if let (Some(part_id), Some(node)) = (&tr.part_id, tr.instrument_node)
                && let Some(part) = ws.parts.get(part_id)
            {
                let part_performed =
                    lower_part_performed(part, ws.part_performance.get(part_id), &topology.spine)
                        .map_err(|error| RenderError::Perform {
                        part: part_id.clone(),
                        error,
                    })?;
                performed.insert(node, part_performed);
            }
        }

        let instrument_nodes: BTreeSet<NodeId> = topology
            .tracks
            .iter()
            .filter_map(|t| t.instrument_node)
            .collect();
        let substitute_for = |dev: &DeviceInstanceSpec| {
            if instrument_nodes.contains(&dev.node_id) || dev.spec.audio_in_channels == 0 {
                PluginSubstitute::BuiltinSynth
            } else {
                PluginSubstitute::Passthrough
            }
        };

        let mut plugins = PluginSession {
            host: MainThreadHost::new(),
            handles: BTreeMap::new(),
        };
        let mut plugin_labels = BTreeMap::new();
        let mut resolved_devs: BTreeMap<NodeId, DeviceInstanceSpec> = BTreeMap::new();
        // External plugins load first so their parameter tables exist before
        // automation targets on them are resolved.
        for dev in &topology.devices {
            let resolved = muz_score::resolve_device_paths(dev, &ws.root_dir);
            if is_external_plugin_device(&resolved) {
                plugin_labels.insert(dev.node_id, plugin_reference_label(&resolved).to_owned());
                match plugins.host.load_device(&resolved) {
                    Ok(handle) => {
                        plugins.handles.insert(dev.node_id, handle);
                    }
                    Err(err) => warnings.push(RenderWarning::PluginUnavailable {
                        node: dev.path.clone(),
                        reference: plugin_reference_label(dev).to_owned(),
                        message: err.to_string(),
                        substitute: substitute_for(dev),
                    }),
                }
            }
            resolved_devs.insert(dev.node_id, resolved);
        }
        for message in resolve_external_automations(
            &mut plugins.host,
            &plugins.handles,
            &mut topology.automations,
        ) {
            warnings.push(RenderWarning::PluginAutomation { message });
        }

        let mut schedule = GestureSchedule::new(&topology.automations, &topology.spine, rate);
        for (&node, part) in &performed {
            schedule.add_part(node, part);
        }

        // Per-node source digests: scheduled events, plus the identity of
        // the plugin binary and settings or of the asset files read.
        let mut source_digests: BTreeMap<NodeId, u64> = BTreeMap::new();
        for dev in &topology.devices {
            let mut digest = schedule.node_event_digest(dev.node_id);
            if let Some(resolved) = resolved_devs.get(&dev.node_id) {
                let extra = if is_external_plugin_device(resolved) {
                    plugin_input_fingerprint(resolved, rate, options.offline)
                } else {
                    asset_source_digest(resolved)
                };
                if extra != 0 {
                    digest = combine_digest(digest, extra);
                }
            }
            source_digests.insert(dev.node_id, digest);
        }

        let track_by_inst: BTreeMap<NodeId, &TrackBinding> = topology
            .tracks
            .iter()
            .filter_map(|t| t.instrument_node.map(|n| (n, t)))
            .collect();
        let vocal_total_frames = vocal_piece_frames(&topology, CANONICAL_VOCAL_SAMPLE_RATE);
        let mut plugin_modes = Vec::new();
        let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
        for dev in &topology.devices {
            let resolved = &resolved_devs[&dev.node_id];
            if is_external_plugin_device(resolved) {
                if let Some(&handle) = plugins.handles.get(&dev.node_id) {
                    let config = ActivationConfig {
                        sample_rate: rate,
                        max_block_frames: 256,
                        offline: options.offline,
                    };
                    match plugins
                        .host
                        .activate_in_mode(handle, config, dev.node_id, 0)
                    {
                        Ok(mut hosted) => {
                            plugin_modes.push((
                                dev.node_id,
                                plugins.host.render_mode(handle).ok().flatten(),
                            ));
                            hosted.set_meter_map(&topology.spine);
                            kernels.insert(dev.node_id, Box::new(hosted));
                            continue;
                        }
                        Err(err) => warnings.push(RenderWarning::PluginActivation {
                            node: dev.path.clone(),
                            reference: plugin_reference_label(dev).to_owned(),
                            message: err.to_string(),
                            substitute: substitute_for(dev),
                        }),
                    }
                    // A plugin that failed to activate is not kept loaded.
                    if let Some(handle) = plugins.handles.remove(&dev.node_id) {
                        let _ = plugins.host.unload(handle);
                    }
                }
                let mut substitute: Box<dyn AudioKernel> = match substitute_for(dev) {
                    PluginSubstitute::BuiltinSynth => {
                        Box::new(StudioSynthKernel::new(dev.node_id, rate))
                    }
                    PluginSubstitute::Passthrough => Box::new(GainKernel::new(dev.node_id, 1.0)),
                };
                substitute.reset(rate);
                kernels.insert(dev.node_id, substitute);
                continue;
            }

            if (dev.spec.type_id == "vocal.synth"
                || dev.spec.category == DeviceCategory::VocalSynth)
                && let Some(tr) = track_by_inst.get(&dev.node_id)
                && let Some(part_id) = tr.part_id.as_deref()
                && let Some(part) = performed.get(&dev.node_id)
                && !part.tones.is_empty()
            {
                let has_lyrics = part.tones.iter().any(|t| !t.lyric.trim().is_empty())
                    || ws
                        .parts
                        .get(part_id)
                        .is_some_and(|p| !p.syllables.is_empty());
                let requests = build_vocal_synth_requests(
                    ws,
                    part_id,
                    Some(dev),
                    &part.tones,
                    CANONICAL_VOCAL_SAMPLE_RATE,
                    vocal_total_frames,
                )
                .map_err(|e| RenderError::VocalRequest {
                    part: part_id.to_owned(),
                    message: format!("{e:#}"),
                })?;
                let (output, vocal_warnings) = synthesize_vocal_part(
                    part_id,
                    Some(&ws.root_dir),
                    &requests,
                    has_lyrics,
                    &options.vocals,
                    CANONICAL_VOCAL_SAMPLE_RATE,
                    vocal_total_frames,
                )?;
                warnings.extend(vocal_warnings);
                let buffer =
                    VocalAudioBuffer::from_render_resampled(output, rate).map_err(|error| {
                        RenderError::Vocal {
                            part: part_id.to_owned(),
                            error,
                        }
                    })?;
                let mut kernel = Box::new(VocalPlaybackKernel::new(dev.node_id, Arc::new(buffer)));
                kernel.reset(rate);
                // Stems and checkpoints downstream must change with the audio.
                let source = source_digests.entry(dev.node_id).or_default();
                *source = combine_digest(*source, kernel.content_id());
                kernels.insert(dev.node_id, kernel);
                continue;
            }

            let mut kernel = instantiate_kernel(resolved, rate)?;
            kernel.reset(rate);
            kernels.insert(dev.node_id, kernel);
        }

        let audition = options.audition.then(|| {
            AuditionCache::attach(
                &topology,
                &mut kernels,
                &schedule,
                song_end_frame(&topology, rate) as usize,
            )
        });
        let mut executor = GraphExecutor::with_source_digests(&topology, kernels, &source_digests)
            .map_err(RenderError::Graph)?;
        executor.reserve_gestures(&schedule);
        Ok(Self {
            executor,
            plugins,
            topology,
            schedule,
            audition,
            sample_rate: rate,
            warnings,
            plugin_modes,
            plugin_labels,
        })
    }

    /// Device path of `node`, or its number when it has none.
    pub fn node_path(&self, node: NodeId) -> String {
        self.topology
            .devices
            .iter()
            .find(|d| d.node_id == node)
            .map_or_else(|| format!("node {}", node.0), |d| d.path.clone())
    }

    /// Reactivates every hosted plugin that asked to be restarted and
    /// recompensates the graph for its new latency. Returns the nodes
    /// restarted. Call between renders (block boundaries of an offline
    /// render are inside the executor).
    pub fn restart_pending_plugins(&mut self) -> Result<Vec<NodeId>, RenderError> {
        if self.plugins.handles.is_empty() {
            return Ok(Vec::new());
        }
        let pending =
            self.plugins
                .host
                .pending_restarts()
                .map_err(|e| RenderError::PluginRestart {
                    node: "host".to_owned(),
                    message: e.to_string(),
                })?;
        let mut restarted = Vec::new();
        for (&node, &handle) in &self.plugins.handles {
            if !pending.contains(&handle) {
                continue;
            }
            let path = self
                .topology
                .devices
                .iter()
                .find(|d| d.node_id == node)
                .map_or_else(|| format!("node {}", node.0), |d| d.path.clone());
            let failed = |message: String| RenderError::PluginRestart {
                node: path.clone(),
                message,
            };
            // The old kernel holds the processor: swap in a placeholder and
            // drop it before the plugin is reactivated.
            let old = self
                .executor
                .replace_kernel(node, Box::new(GainKernel::new(node, 1.0)))
                .map_err(|e| failed(format!("{e:?}")))?;
            drop(old);
            let mut hosted: HostedPluginKernel = self
                .plugins
                .host
                .reactivate(handle)
                .map_err(|e| failed(e.to_string()))?;
            hosted.set_meter_map(&self.topology.spine);
            self.executor
                .replace_kernel(node, Box::new(hosted))
                .map_err(|e| failed(format!("{e:?}")))?;
            restarted.push(node);
        }
        if !restarted.is_empty() {
            self.executor.refresh_latency();
        }
        Ok(restarted)
    }
}
