//! Building a render: performed events, kernels (external plugins, vocals,
//! built-in devices), source digests and the executor.

use crate::coverage::{CoverageIssue, CoverageKind, SwitchedKeys};
use crate::vocals::{CANONICAL_VOCAL_SAMPLE_RATE, build_vocal_synth_requests, vocal_piece_frames};
use crate::{PluginFailure, RenderError, RenderWarning, asset_source_digest, total_piece_frames};
use muz_graph::{AuditionCache, GraphExecutor};
use muz_kernels::{GainKernel, SampleZoneKernel, UnansweredNotes, instantiate_on_timeline};
use muz_perform::{GestureSchedule, PerformancePlan};
use muz_plugins::vocal_runner::{
    VocalFallbackPolicy, VocalRenderOutput, mix_vocal_renders, synthesize_vocals_builtin,
    synthesize_vocals_cached_or_preview_for_piece, synthesize_vocals_for_piece,
};
use muz_plugins::{
    ActivationConfig, HostError, HostedPluginKernel, IsolatedPluginKernel, MainThreadHost,
    PluginController, PluginHandle, PluginHealth, RenderMode, VocalAudioBuffer,
    VocalPlaybackKernel, locate_device_plugin, plugin_input_fingerprint,
    resolve_external_automations,
};
use muz_proto::VocalSynthRequest;
use muz_rt::{AudioBlock, AudioKernel};
use muz_score::CompiledWorkspace;
use muz_types::{
    DeviceCategory, DeviceInstanceSpec, FormSpine, NodeId, ScoreTick, SessionTopology,
    TrackBinding, TransportSlice,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// What happens when the external vocal backend fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VocalFallback {
    /// The failure fails the render.
    #[default]
    Error,
    /// The built-in formant voice sings instead, reported as
    /// [`RenderWarning::VocalBackendFailed`] (`--allow-vocal-fallback`).
    AllowBuiltin,
    /// Every vocal part is sung by the built-in voice; no backend is asked.
    ForceBuiltin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VocalPolicy {
    /// Re-synthesize every phrase instead of reading the vocal cache.
    pub fresh: bool,
    pub fallback: VocalFallback,
    /// Play cached phrases and a quick preview of the rest instead of
    /// waiting for the backend (live playback). A preview that cannot be
    /// built is [`RenderWarning::VocalPreviewUnavailable`] and the built-in
    /// vocal synth plays the part.
    pub preview: bool,
}

/// What preparing does with a part that cannot be performed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PerformFailures {
    /// [`RenderError::Perform`].
    #[default]
    Fail,
    /// The part stays silent and is reported as
    /// [`RenderWarning::PartNotPerformed`] (live playback keeps the rest of
    /// the piece sounding).
    Skip,
}

/// Supplies the controller of an external plugin device instead of loading
/// its module from disk (a plugin built into the host, or a test double).
/// `None` loads the device normally.
pub type PluginLoader = fn(&DeviceInstanceSpec) -> Option<Box<dyn PluginController>>;

/// Builds the command that starts one out-of-process plugin host: a process
/// that serves `muz_plugins::serve_plugin_host_stdio`, such as `mz
/// plugin-host`; an error when the host program cannot be found (the path of
/// the running executable cannot be read, for example).
pub type PluginHostCommand = fn() -> std::io::Result<std::process::Command>;

/// Where external plugin modules loaded from disk run.
#[derive(Clone, Copy, Debug, Default)]
pub enum PluginHosting {
    /// In this process: the daemon's supervised worker (itself the crash
    /// boundary) and live playback.
    #[default]
    InProcess,
    /// Each plugin in its own child process, so a plugin that crashes, hangs
    /// or breaks protocol fails the render with [`RenderError::Plugin`]
    /// instead of taking the caller down. Every block is a blocking round
    /// trip: for offline renders only (`mz render`, `mz stems` and `mz check
    /// --audio` without a daemon).
    Isolated(PluginHostCommand),
}

impl PluginHosting {
    /// Serve offline plugins in children of this exact `mz` executable.
    /// Fail the job if this host cannot start.
    pub fn isolated_mz() -> Self {
        Self::Isolated(|| {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.arg("plugin-host");
            Ok(command)
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PrepareOptions {
    pub sample_rate: u32,
    /// Activate hosted plugins in their offline (non-real-time) mode.
    pub offline: bool,
    pub vocals: VocalPolicy,
    /// Attach an audition cache (live playback and profiling).
    pub audition: bool,
    pub perform_failures: PerformFailures,
    pub plugin_loader: Option<PluginLoader>,
    /// Where plugins that [`Self::plugin_loader`] does not supply run.
    pub plugin_hosting: PluginHosting,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            sample_rate: crate::DEFAULT_SAMPLE_RATE,
            offline: true,
            vocals: VocalPolicy::default(),
            audition: false,
            perform_failures: PerformFailures::default(),
            plugin_loader: None,
            plugin_hosting: PluginHosting::default(),
        }
    }
}

/// Frames of the silent block that settles a plugin's latency.
const SETTLE_FRAMES: usize = 256;

/// Runs one silent block through a freshly activated plugin and resets it.
/// Some plugins only settle their latency once they process (JUCE-wrapped
/// ones prepare with their real-time oversampling and switch to the offline
/// one in `process`, announcing the new latency there). This brings that out
/// before the graph is compensated and before the plugin has heard any of the
/// piece, instead of some way into a render that then starts over. A plugin
/// hosted in process announces to its host: follow this with
/// `MainThreadHost::take_latency_changes`.
fn settle_latency(kernel: &mut dyn AudioKernel, rate: u32) {
    let silent = [0.0f32; SETTLE_FRAMES];
    let (mut left, mut right) = (silent, silent);
    let transport = TransportSlice {
        start_tick: ScoreTick::ZERO,
        end_tick: ScoreTick::ZERO,
        start_frame: 0,
        frames: SETTLE_FRAMES as u32,
    };
    kernel.reset(rate);
    let _ = kernel.process(
        transport,
        &[],
        &mut AudioBlock {
            inputs: &[&silent, &silent],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: SETTLE_FRAMES,
        },
    );
    kernel.reset(rate);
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

impl PluginSession {
    /// Nodes whose plugin announced a new latency while running without
    /// asking to be restarted. Their kernels report the latency read from
    /// now on; the plugins are not reactivated.
    fn take_latency_changes(&mut self) -> Result<Vec<NodeId>, RenderError> {
        if self.handles.is_empty() {
            return Ok(Vec::new());
        }
        let changes = self
            .host
            .take_latency_changes()
            .map_err(|e| RenderError::PluginRestart {
                node: "host".to_owned(),
                message: e.to_string(),
            })?;
        Ok(changes.iter().map(|change| change.node_id).collect())
    }

    /// Nodes whose plugin asked to be restarted since its latest activation.
    /// [`Self::take_latency_changes`] goes first: an announced latency raises
    /// the same signal.
    fn pending(&mut self) -> Result<Vec<NodeId>, RenderError> {
        if self.handles.is_empty() {
            return Ok(Vec::new());
        }
        let pending = self
            .host
            .pending_restarts()
            .map_err(|e| RenderError::PluginRestart {
                node: "host".to_owned(),
                message: e.to_string(),
            })?;
        Ok(self
            .handles
            .iter()
            .filter(|(_, handle)| pending.contains(handle))
            .map(|(&node, _)| node)
            .collect())
    }

    /// Drops `old` (the kernel holding `node`'s processor) and reactivates
    /// the plugin, returning its new kernel with a fresh, settled
    /// `latency_frames`.
    fn reactivate(
        &mut self,
        node: NodeId,
        old: Box<dyn AudioKernel>,
        spine: &FormSpine,
        path: &str,
        rate: u32,
    ) -> Result<Box<dyn AudioKernel>, RenderError> {
        let failed = |message: String| RenderError::PluginRestart {
            node: path.to_owned(),
            message,
        };
        let handle = *self
            .handles
            .get(&node)
            .ok_or_else(|| failed("not a hosted plugin".to_owned()))?;
        drop(old);
        let mut hosted = self
            .host
            .reactivate(handle)
            .map_err(|e| failed(e.to_string()))?;
        hosted.set_meter_map(spine);
        settle_latency(&mut hosted, rate);
        self.host
            .take_latency_changes()
            .map_err(|e| failed(e.to_string()))?;
        Ok(Box::new(hosted))
    }
}

/// A piece ready to render.
pub struct PreparedRender {
    pub(crate) source: Arc<muz_score::SourceSnapshot>,
    pub(crate) resource_ids: BTreeMap<NodeId, u64>,
    pub(crate) vocal_cache: BTreeMap<String, muz_proto::CacheDecision>,
    pub(crate) device_origins: Arc<BTreeMap<NodeId, muz_score::lens::DeviceOrigin>>,
    /// Performance lowering plus schedule construction, before graph execution.
    pub performance_time: std::time::Duration,
    /// Portion of performance time spent resolving the track realizations.
    pub realization_time: std::time::Duration,
    /// Time checking the already performed parts against their instruments.
    pub coverage_time: std::time::Duration,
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
    /// Cache key label (`native:<type_id>:<snapshot_fingerprint>`) of each
    /// cacheable native instrument node.
    pub(crate) native_stem_labels: BTreeMap<NodeId, String>,
    /// Nodes served from the on-disk stem cache on the most recent render.
    pub(crate) last_stem_cache_hits: BTreeSet<NodeId>,
    /// Restart request flag of each active hosted plugin.
    pub(crate) restart_signals: BTreeMap<NodeId, Arc<AtomicBool>>,
    /// Failure state of each plugin hosted out of process.
    pub(crate) plugin_health: Vec<(NodeId, PluginHealth)>,
    /// Events each hosted plugin's blocks had no room for since last read.
    pub(crate) plugin_drops: Vec<(NodeId, Arc<AtomicU64>)>,
    /// Nodes playing synthesized (or previewed) vocals.
    pub vocal_nodes: BTreeSet<NodeId>,
    /// Each sampled instrument's count of the notes nothing in it answered, by
    /// device path.
    pub(crate) unanswered: Vec<(String, UnansweredNotes)>,
    /// Each instrument's keys struck after a keyswitch that selects none of
    /// its articulations, by device path, to name the keyswitch when those
    /// notes go unanswered.
    pub(crate) switched: BTreeMap<String, SwitchedKeys>,
}

fn plugin_reference_label(dev: &DeviceInstanceSpec) -> &str {
    dev.plugin_bundle_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| dev.asset_path.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&dev.spec.type_id)
}

/// Computes a deterministic stem-cache identity label for a freshly-reset
/// native instrument kernel, binding `type_id`, sample rate, snapshot format
/// magic/version, and initial calibrated state.
fn native_stem_cache_label(type_id: &str, kernel: &dyn AudioKernel, rate: u32) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"mz-native-stem-v2");
    hash.update(muz_graph::identity::DSP_ID);
    hash.update(type_id.as_bytes());
    hash.update(rate.to_le_bytes());
    let len = kernel.snapshot_byte_len();
    hash.update((len as u64).to_le_bytes());
    if len > 0 {
        let mut buf = vec![0u8; len];
        match kernel.write_snapshot(rate, &mut buf) {
            Ok(written) => {
                hash.update((written as u64).to_le_bytes());
                hash.update(&buf[..written]);
            }
            Err(_) => {
                hash.update(b"no-snapshot");
            }
        }
    }
    let digest = u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap());
    format!("native:{type_id}:{digest:016x}")
}

pub(crate) fn combine_digest(a: u64, b: u64) -> u64 {
    let mut h = a ^ 0x9e37_79b9_7f4a_7c15;
    h ^= b.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 30)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Synthesizes one part's vocal requests and mixes them to `total_frames`
/// at `sample_rate`, following `policy`.
/// The optional observer receives the cumulative number of completed phrases
/// across the part's voice requests, including cache hits.
#[allow(clippy::too_many_arguments)]
pub fn synthesize_vocal_part(
    part_id: &str,
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    has_lyrics: bool,
    policy: &VocalPolicy,
    sample_rate: u32,
    total_frames: u64,
    mut progress: Option<&mut dyn FnMut(usize)>,
) -> Result<(VocalRenderOutput, Vec<RenderWarning>), RenderError> {
    let mut warnings = Vec::new();
    let mut outputs = Vec::with_capacity(requests.len());
    let mut resolution = None;
    let vocal_error = |error| RenderError::Vocal {
        part: part_id.to_owned(),
        error,
    };
    let mut completed = 0;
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
        let outcome = if let Some(report) = progress.as_mut() {
            let previous = completed;
            muz_plugins::vocal_runner::synthesize_vocals_for_piece_monitored(
                req,
                piece_root,
                None,
                policy.fresh,
                allow,
                &mut |done, _| {
                    completed = previous + done;
                    report(completed);
                },
            )
        } else {
            synthesize_vocals_for_piece(req, piece_root, None, policy.fresh, allow)
        }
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
    /// Performs every part of `topology` (a topology from
    /// [`crate::ensure_renderable_topology`], possibly adjusted by the
    /// caller), builds every kernel and compiles the graph.
    pub fn prepare(
        ws: &CompiledWorkspace,
        topology: SessionTopology,
        options: &PrepareOptions,
    ) -> Result<Self, RenderError> {
        Self::prepare_planned(PerformancePlan::owned(ws, topology), options)
    }

    /// Reuse the decisions already inspected by diagnostics and score gates.
    pub fn prepare_planned(
        plan: PerformancePlan<'_>,
        options: &PrepareOptions,
    ) -> Result<Self, RenderError> {
        let ws = plan.workspace();
        let topology = plan.topology();
        let rate = options.sample_rate;
        let mut warnings = Vec::new();
        if ws.topology.tracks.is_empty() && !ws.parts.is_empty() {
            warnings.push(RenderWarning::AutoInstrumented {
                parts: ws.parts.keys().cloned().collect(),
            });
        }

        let start = std::time::Instant::now();
        let mut performed = BTreeMap::new();
        for tr in &topology.tracks {
            if let (Some(part_id), Some(node)) = (&tr.part_id, tr.instrument_node)
                && let Some(realization) = plan.track(&tr.track_id)
            {
                match realization.performed() {
                    Ok(part_performed) => {
                        performed.insert(node, part_performed);
                    }
                    Err(error) if options.perform_failures == PerformFailures::Skip => {
                        warnings.push(RenderWarning::PartNotPerformed {
                            part: part_id.clone(),
                            track: tr.track_id.clone(),
                            error: error.clone(),
                        });
                    }
                    Err(error) => {
                        return Err(RenderError::Perform {
                            part: part_id.clone(),
                            error: error.clone(),
                        });
                    }
                }
            }
        }

        let realization_time = start.elapsed();
        let mut performance_time = realization_time;

        // Nothing stands in for an external plugin that cannot be used.
        let plugin_error = |dev: &DeviceInstanceSpec, failure| RenderError::Plugin {
            node: dev.path.clone(),
            reference: plugin_reference_label(dev).to_owned(),
            failure,
        };
        let activation = ActivationConfig {
            sample_rate: rate,
            max_block_frames: 256,
            offline: options.offline,
        };
        let mut plugins = PluginSession {
            host: MainThreadHost::new(),
            handles: BTreeMap::new(),
        };
        let mut isolated: BTreeMap<NodeId, IsolatedPluginKernel> = BTreeMap::new();
        let mut plugin_labels = BTreeMap::new();
        let mut native_stem_labels = BTreeMap::new();
        let mut resolved_devs: BTreeMap<NodeId, DeviceInstanceSpec> = BTreeMap::new();
        // External plugins load first so their parameter tables exist before
        // automation targets on them are resolved.
        for dev in &topology.devices {
            let resolved = muz_score::resolve_device_paths(dev, &ws.source.root_dir);
            if resolved.is_external_plugin() {
                plugin_labels.insert(dev.node_id, plugin_reference_label(&resolved).to_owned());
                let supplied = options.plugin_loader.and_then(|load| load(&resolved));
                match (supplied, options.plugin_hosting) {
                    (Some(controller), _) => {
                        let handle = plugins
                            .host
                            .attach(controller)
                            .map_err(|e| plugin_error(dev, PluginFailure::Load(e.into())))?;
                        plugins.handles.insert(dev.node_id, handle);
                    }
                    (None, PluginHosting::InProcess) => {
                        let handle = plugins
                            .host
                            .load_device(&resolved)
                            .map_err(|e| plugin_error(dev, PluginFailure::Load(e)))?;
                        plugins.handles.insert(dev.node_id, handle);
                    }
                    (None, PluginHosting::Isolated(command)) => {
                        // A plugin that is not installed is named as such
                        // before any host process starts.
                        locate_device_plugin(&resolved)
                            .map_err(|e| plugin_error(dev, PluginFailure::Load(e)))?;
                        let command = command().map_err(|e| {
                            plugin_error(dev, PluginFailure::HostCommand(Arc::new(e)))
                        })?;
                        let kernel = IsolatedPluginKernel::spawn_command(
                            command,
                            &resolved,
                            activation,
                            dev.node_id,
                            0,
                        )
                        .map_err(|e| plugin_error(dev, PluginFailure::Isolated(Arc::new(e))))?;
                        isolated.insert(dev.node_id, kernel);
                    }
                }
            }
            resolved_devs.insert(dev.node_id, resolved);
        }
        let (host, handles) = (&mut plugins.host, &plugins.handles);
        // Host parameter IDs belong to scheduling. Fork the lane data only
        // for a session that actually has unresolved plugin controls.
        let mut automations = std::borrow::Cow::Borrowed(topology.automations.as_slice());
        if automations
            .iter()
            .any(|a| a.param == muz_types::UNRESOLVED_EXTERNAL_PARAM)
        {
            for message in resolve_external_automations(automations.to_mut(), |node, key| {
                match handles.get(&node) {
                    Some(&handle) => Some(host.resolve_param(handle, key)),
                    None => isolated.get(&node).map(|kernel| kernel.resolve_param(key)),
                }
            }) {
                warnings.push(RenderWarning::PluginAutomation { message });
            }
        }

        let start = std::time::Instant::now();
        let mut schedule = GestureSchedule::new(&automations, &topology.spine, rate);
        for (&node, part) in &performed {
            let target = resolved_devs.get(&node);
            let plugin = target.filter(|d| d.is_external_plugin());
            let lanes = match target.map(|d| d.spec.type_id.as_str()) {
                _ if plugin.is_some() => HostedPluginKernel::RAMP_LANES,
                Some(SampleZoneKernel::DEVICE_ID) => SampleZoneKernel::RAMP_LANES,
                Some(muz_types::devices::param::synth_woodwind::TYPE_ID) => {
                    muz_kernels::woodwind::RAMP_LANES
                }
                _ => &[],
            };
            schedule.add_part_with_ramps(node, part, lanes);
            let Some(plugin) = plugin else {
                continue;
            };
            // Legato notes jump to their pitch, so there is no glide to resume.
            if !plugin.extra.as_ref().is_some_and(|e| e.plugin_legato_notes) {
                schedule.resume_glides(node);
            }
            let mut lanes = match handles.get(&node) {
                Some(&handle) => host
                    .unheard_lanes(handle)
                    .map_err(|e| plugin_error(plugin, PluginFailure::Load(e.into())))?,
                None => isolated
                    .get(&node)
                    .map_or_else(Vec::new, |kernel| kernel.unheard_lanes().to_vec()),
            };
            lanes.retain(|&lane| {
                part.tone_meta
                    .values()
                    .flat_map(|meta| meta.express.keys())
                    .any(|name| muz_score::expression_lane_slot(name) == Some(lane))
            });
            if !lanes.is_empty()
                && let Some(track) = topology
                    .tracks
                    .iter()
                    .find(|t| t.instrument_node == Some(node))
            {
                warnings.push(RenderWarning::Coverage(CoverageIssue {
                    track: track.track_id.clone(),
                    part: track.part_id.clone().unwrap_or_default(),
                    node,
                    device: plugin.path.clone(),
                    type_id: plugin.spec.type_id.clone(),
                    kind: CoverageKind::UnconsumedLanes { lanes },
                }));
            }
        }

        performance_time += start.elapsed();

        // Non-event inputs are shared by whole-piece stems and prefix checkpoints.
        // Bind scheduled events separately so later notes can leave earlier state reusable.
        let mut resource_ids = BTreeMap::new();
        let mut vocal_cache = BTreeMap::new();
        let mut source_digests: BTreeMap<NodeId, u64> = BTreeMap::new();
        for dev in &topology.devices {
            let resolved = &resolved_devs[&dev.node_id];
            let digest = if resolved.is_external_plugin() {
                let fingerprint = plugin_input_fingerprint(resolved, rate, options.offline);
                resource_ids.insert(dev.node_id, fingerprint);
                fingerprint
            } else {
                asset_source_digest(resolved)
            };
            source_digests.insert(dev.node_id, digest);
        }

        let track_by_inst: BTreeMap<NodeId, &TrackBinding> = topology
            .tracks
            .iter()
            .filter_map(|t| t.instrument_node.map(|n| (n, t)))
            .collect();
        let vocal_total_frames = vocal_piece_frames(topology, CANONICAL_VOCAL_SAMPLE_RATE);
        let mut plugin_modes = Vec::new();
        let mut restart_signals = BTreeMap::new();
        let mut plugin_health = Vec::new();
        let mut plugin_drops = Vec::new();
        let mut vocal_nodes = BTreeSet::new();
        let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
        let mut unanswered = Vec::new();
        for dev in &topology.devices {
            let resolved = &resolved_devs[&dev.node_id];
            if resolved.is_external_plugin() {
                if let Some(mut kernel) = isolated.remove(&dev.node_id) {
                    kernel.set_meter_map(&topology.spine);
                    #[cfg(any(test, feature = "testing"))]
                    if let Some(timeout) = crate::testing::take_host_timeout() {
                        kernel.set_block_timeout(timeout);
                    }
                    // Its host process reports the latency with the block.
                    settle_latency(&mut kernel, rate);
                    let health = kernel.health();
                    health
                        .check()
                        .map_err(|e| plugin_error(dev, PluginFailure::Isolated(e)))?;
                    plugin_health.push((dev.node_id, health));
                    plugin_drops.push((dev.node_id, kernel.dropped_event_count()));
                    plugin_modes.push((dev.node_id, kernel.render_mode()));
                    kernels.insert(dev.node_id, Box::new(kernel));
                    continue;
                }
                // Every external plugin was loaded above or failed preparing.
                let handle = plugins.handles[&dev.node_id];
                let mut hosted = plugins
                    .host
                    .activate_in_mode(handle, activation, dev.node_id, 0)
                    .map_err(|e| plugin_error(dev, PluginFailure::Activate(e)))?;
                plugin_modes.push((dev.node_id, plugins.host.render_mode(handle).ok().flatten()));
                hosted.set_meter_map(&topology.spine);
                settle_latency(&mut hosted, rate);
                plugins
                    .host
                    .take_latency_changes()
                    .map_err(|e| plugin_error(dev, PluginFailure::Activate(e)))?;
                plugin_drops.push((dev.node_id, hosted.dropped_event_count()));
                if let Some(flag) = hosted.restart_signal() {
                    restart_signals.insert(dev.node_id, flag);
                }
                kernels.insert(dev.node_id, Box::new(hosted));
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
                        .is_some_and(|p| !p.score.syllables.is_empty());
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
                });
                let output = if options.vocals.preview {
                    match requests.and_then(|requests| {
                        preview_vocal_part(
                            part_id,
                            Some(&ws.source.root_dir),
                            &requests,
                            vocal_total_frames,
                            rate,
                        )
                    }) {
                        Ok((buffer, source)) => {
                            if source != muz_plugins::VocalSource::ExternalBackend {
                                warnings.push(RenderWarning::VocalBuiltin {
                                    part: part_id.to_owned(),
                                    reason: muz_plugins::VocalFallbackReason::Preview {
                                        mixed: source == muz_plugins::VocalSource::Mixed,
                                    },
                                });
                            }
                            Some(buffer)
                        }
                        Err(error) => {
                            warnings.push(RenderWarning::VocalPreviewUnavailable {
                                part: part_id.to_owned(),
                                message: error.to_string(),
                            });
                            None
                        }
                    }
                } else {
                    let (output, vocal_warnings) = synthesize_vocal_part(
                        part_id,
                        Some(&ws.source.root_dir),
                        &requests?,
                        has_lyrics,
                        &options.vocals,
                        CANONICAL_VOCAL_SAMPLE_RATE,
                        vocal_total_frames,
                        None,
                    )?;
                    warnings.extend(vocal_warnings);
                    for (index, phrase) in output.phrases.iter().enumerate() {
                        vocal_cache.insert(
                            format!("{}#{}", dev.path, index + 1),
                            muz_proto::CacheDecision {
                                pcm_sha256: None,
                                kind: "vocal_phrase".into(),
                                key: phrase.digest.clone(),
                                lookup: if options.vocals.fresh {
                                    "fresh"
                                } else if phrase.cache_hit {
                                    "hit"
                                } else {
                                    "miss"
                                }
                                .into(),
                                action: if phrase.cache_hit {
                                    "play"
                                } else {
                                    "synthesize"
                                }
                                .into(),
                            },
                        );
                    }
                    if output.phrases.is_empty() {
                        vocal_cache.insert(
                            dev.path.clone(),
                            muz_proto::CacheDecision {
                                pcm_sha256: None,
                                kind: "builtin_vocal".into(),
                                key: String::new(),
                                lookup: if options.vocals.fresh {
                                    "fresh"
                                } else if output.cache_hit {
                                    "hit"
                                } else {
                                    "miss"
                                }
                                .into(),
                                action: if output.cache_hit {
                                    "play"
                                } else {
                                    "synthesize"
                                }
                                .into(),
                            },
                        );
                    }
                    Some(
                        VocalAudioBuffer::from_render_resampled(output, rate).map_err(|error| {
                            RenderError::Vocal {
                                part: part_id.to_owned(),
                                error,
                            }
                        })?,
                    )
                };
                if let Some(buffer) = output {
                    let mut kernel =
                        Box::new(VocalPlaybackKernel::new(dev.node_id, Arc::new(buffer)));
                    kernel.reset(rate);
                    // Stems and checkpoints downstream must change with the audio.
                    let source = source_digests.entry(dev.node_id).or_default();
                    let id = kernel.content_id();
                    resource_ids.insert(dev.node_id, id);
                    if let Some(decision) = vocal_cache.get_mut(&dev.path) {
                        decision.key = format!("{id:016x}");
                    }
                    *source = combine_digest(*source, id);
                    kernels.insert(dev.node_id, kernel);
                    vocal_nodes.insert(dev.node_id);
                    continue;
                }
            }

            let built = instantiate_on_timeline(resolved, rate, Some(&schedule.tempo))?;
            if let Some(notes) = built.unanswered_notes {
                unanswered.push((dev.path.clone(), notes));
            }
            let mut kernel = built.kernel;
            kernel.reset(rate);
            if muz_graph::is_cacheable_native_stem_type(&dev.spec.type_id) {
                native_stem_labels.insert(
                    dev.node_id,
                    native_stem_cache_label(&dev.spec.type_id, &*kernel, rate),
                );
            }
            kernels.insert(dev.node_id, kernel);
        }

        // What each instrument does not do with what its part sends it. Keys
        // nothing answers are left to the render's own count of the notes it
        // played into silence (W0369), which covers the rendered window only
        // and would otherwise say the same thing twice.
        let start = std::time::Instant::now();
        let coverage = crate::coverage::coverage(&plan);
        let coverage_time = start.elapsed();
        warnings.extend(
            coverage
                .issues
                .into_iter()
                .filter(|issue| !matches!(issue.kind, CoverageKind::UnansweredKeys { .. }))
                .map(RenderWarning::Coverage),
        );

        let resolved = match automations {
            std::borrow::Cow::Owned(lanes) => Some(lanes),
            std::borrow::Cow::Borrowed(_) => None,
        };
        let mut topology = plan.into_topology();
        if let Some(lanes) = resolved {
            topology.automations = lanes;
        }
        let audition = options.audition.then(|| {
            AuditionCache::attach(
                &topology,
                &mut kernels,
                &schedule,
                total_piece_frames(&topology, rate) as usize,
                rate,
            )
        });
        // The requested policy is in the plugin fingerprint. Also bind
        // the mode the host actually accepted, including isolated hosts.
        for &(id, mode) in &plugin_modes {
            let tag = match mode {
                None => 0,
                Some(RenderMode::Realtime) => 1,
                Some(RenderMode::Offline) => 2,
                Some(RenderMode::RealtimeRequired) => 3,
            };
            let source = source_digests.entry(id).or_default();
            *source = combine_digest(*source, tag);
        }
        let mut executor =
            GraphExecutor::with_scheduled_sources(&topology, kernels, &source_digests, &schedule)
                .map_err(RenderError::Graph)?;
        executor.reserve_gestures(&schedule);
        Ok(Self {
            source: ws.source.clone(),
            resource_ids,
            vocal_cache,
            device_origins: ws.device_origins.clone(),
            performance_time,
            realization_time,
            coverage_time,
            executor,
            plugins,
            topology,
            schedule,
            audition,
            sample_rate: rate,
            warnings,
            plugin_modes,
            plugin_labels,
            native_stem_labels,
            last_stem_cache_hits: BTreeSet::new(),
            restart_signals,
            plugin_health,
            plugin_drops,
            vocal_nodes,
            unanswered,
            switched: coverage.switched,
        })
    }

    /// The first plugin hosted out of process that has failed, as the
    /// render's error.
    pub fn plugin_failure(&self) -> Option<RenderError> {
        self.plugin_health.iter().find_map(|(node, health)| {
            let failure = health.failure()?;
            Some(RenderError::Plugin {
                node: self.node_path(*node),
                reference: self.plugin_labels.get(node).cloned().unwrap_or_default(),
                failure: PluginFailure::Isolated(failure),
            })
        })
    }

    /// Nodes whose outputs were replayed from the on-disk stem cache during the
    /// most recent render call.
    pub fn last_stem_cache_hits(&self) -> &BTreeSet<NodeId> {
        &self.last_stem_cache_hits
    }

    /// Device path of `node`, or its number when it has none.
    pub fn node_path(&self, node: NodeId) -> String {
        self.topology
            .devices
            .iter()
            .find(|d| d.node_id == node)
            .map_or_else(|| format!("node {}", node.0), |d| d.path.clone())
    }

    /// Whether a hosted plugin has asked to be restarted (a lock-free check).
    pub fn restart_requested(&self) -> bool {
        self.restart_signals
            .values()
            .any(|flag| flag.load(Ordering::Acquire))
    }

    /// Reads the latency of every hosted plugin that announced a new one
    /// while running, reactivates every hosted plugin that asked to be
    /// restarted, and recompensates the graph for the new latencies. Returns
    /// the nodes served, those that announced a latency first.
    /// [`Self::render`] calls this whenever it sees a request.
    pub fn restart_pending_plugins(&mut self) -> Result<Vec<NodeId>, RenderError> {
        // A plugin that announced its latency runs with it already, and
        // reactivating it could put the old one back, so it is left active.
        let mut served = self.plugins.take_latency_changes()?;
        let pending = self.plugins.pending()?;
        for &node in &pending {
            let path = self.node_path(node);
            let failed = |message: String| RenderError::PluginRestart {
                node: path.clone(),
                message,
            };
            // The old kernel holds the processor: swap in a placeholder; the
            // session drops it before reactivating the plugin.
            let old = self
                .executor
                .replace_kernel(node, Box::new(GainKernel::new(node, 1.0)))
                .map_err(|e| failed(format!("{e:?}")))?;
            let new = self.plugins.reactivate(
                node,
                old,
                &self.topology.spine,
                &path,
                self.sample_rate,
            )?;
            self.executor
                .replace_kernel(node, new)
                .map_err(|e| failed(format!("{e:?}")))?;
        }
        served.extend(pending);
        if !served.is_empty() {
            self.executor.refresh_latency();
        }
        Ok(served)
    }

    /// Splits the render for a real-time block loop on another thread: the
    /// executor and its schedule move; the hosted plugins stay with the
    /// returned [`LivePlugins`] on this thread.
    pub fn into_live(self) -> (LiveRender, LivePlugins) {
        let paths = self
            .topology
            .devices
            .iter()
            .filter(|d| self.plugins.handles.contains_key(&d.node_id))
            .map(|d| (d.node_id, d.path.clone()))
            .collect();
        let restart_signals = self.restart_signals.into_iter().collect();
        let plugins = LivePlugins {
            spine: self.topology.spine.clone(),
            paths,
            drops: self.plugin_drops,
            session: self.plugins,
            dirty: BTreeSet::new(),
            sample_rate: self.sample_rate,
        };
        (
            LiveRender {
                executor: self.executor,
                topology: self.topology,
                schedule: self.schedule,
                audition: self.audition,
                sample_rate: self.sample_rate,
                warnings: self.warnings,
                restart_signals,
                vocal_nodes: self.vocal_nodes,
            },
            plugins,
        )
    }
}

/// Cached phrases and a quick preview of the rest, mixed and resampled.
fn preview_vocal_part(
    part_id: &str,
    piece_root: Option<&Path>,
    requests: &[VocalSynthRequest],
    total_frames: u64,
    sample_rate: u32,
) -> Result<(VocalAudioBuffer, muz_plugins::VocalSource), RenderError> {
    let vocal_error = |error| RenderError::Vocal {
        part: part_id.to_owned(),
        error,
    };
    let outputs = requests
        .iter()
        .map(|req| synthesize_vocals_cached_or_preview_for_piece(req, piece_root, None))
        .collect::<Result<Vec<_>, _>>()
        .map_err(vocal_error)?;
    let mixed = mix_vocal_renders(outputs, CANONICAL_VOCAL_SAMPLE_RATE, total_frames);
    let source = mixed.source;
    let buffer =
        VocalAudioBuffer::from_render_resampled(mixed, sample_rate).map_err(vocal_error)?;
    Ok((buffer, source))
}

/// A prepared render for a real-time block loop (see
/// [`PreparedRender::into_live`]). Everything here may move to the audio
/// thread.
pub struct LiveRender {
    pub executor: GraphExecutor,
    pub topology: SessionTopology,
    pub schedule: GestureSchedule,
    pub audition: Option<AuditionCache>,
    pub sample_rate: u32,
    pub warnings: Vec<RenderWarning>,
    /// Each hosted plugin's flag for a restart request or an announced
    /// latency. Poll these (lock-free) at block boundaries; for a raised flag
    /// take the node's kernel out of the graph, hand it to
    /// [`LivePlugins::restart`] on the plugins' thread, put the returned
    /// kernel back and call `GraphExecutor::refresh_latency`.
    pub restart_signals: Vec<(NodeId, Arc<AtomicBool>)>,
    pub vocal_nodes: BTreeSet<NodeId>,
}

/// The hosted plugins of a [`LiveRender`]. Plugin main-thread calls are
/// checked, so this stays on the thread that prepared it; drop it only after
/// the executor holding the plugins' kernels.
pub struct LivePlugins {
    dirty: BTreeSet<NodeId>,
    session: PluginSession,
    spine: FormSpine,
    paths: BTreeMap<NodeId, String>,
    drops: Vec<(NodeId, Arc<AtomicU64>)>,
    sample_rate: u32,
}

impl LivePlugins {
    pub fn is_empty(&self) -> bool {
        self.session.handles.is_empty()
    }

    fn handle(&self, node: NodeId) -> Result<PluginHandle, HostError> {
        self.session
            .handles
            .get(&node)
            .copied()
            .ok_or(HostError::UnknownHandle)
    }

    /// The path of each plugin that lost events since the last call, and how many.
    pub fn take_lost_events(&self) -> Vec<(String, u64)> {
        self.drops
            .iter()
            .map(|(node, dropped)| (node, dropped.swap(0, Ordering::Relaxed)))
            .filter(|&(_, count)| count > 0)
            .map(|(node, count)| {
                let path = self.paths.get(node).cloned();
                (path.unwrap_or_else(|| format!("node {}", node.0)), count)
            })
            .collect()
    }

    /// Service UI callbacks on the same thread that owns the controllers.
    pub fn idle(&mut self) -> Result<&BTreeSet<NodeId>, HostError> {
        self.session.host.idle()?;
        for (&node, &handle) in &self.session.handles {
            if self.session.host.take_state_dirty(handle)? {
                self.dirty.insert(node);
            }
            self.session.host.drain_output_params(handle, |_| {})?;
        }
        Ok(&self.dirty)
    }

    /// Reconcile windows closed from the plugin UI as well as by Desk.
    pub fn open_editors(&mut self) -> Result<BTreeSet<NodeId>, HostError> {
        let mut open = BTreeSet::new();
        for (&node, &handle) in &self.session.handles {
            if self.session.host.editor_open(handle)? {
                open.insert(node);
            }
        }
        Ok(open)
    }

    pub fn editor(&mut self, node: NodeId, open: bool) -> Result<(), HostError> {
        let handle = self.handle(node)?;
        self.session.host.set_floating_editor(handle, open)?;
        if open {
            self.dirty.insert(node);
        }
        Ok(())
    }

    fn closed_handle(&mut self, node: NodeId) -> Result<PluginHandle, HostError> {
        let handle = self.handle(node)?;
        if self.session.host.editor_open(handle)? {
            return Err(HostError::EditorAlreadyOpen);
        }
        self.idle()?;
        Ok(handle)
    }

    /// The block loop must stay quiescent throughout this call.
    pub fn capture(&mut self, node: NodeId) -> Result<Vec<u8>, HostError> {
        let handle = self.closed_handle(node)?;
        let bytes = self.session.host.capture_live_state(handle)?;
        self.dirty.remove(&node);
        Ok(bytes)
    }

    /// Restore a complete capture on a stopped graph before resuming it.
    pub fn restore(&mut self, node: NodeId, bytes: &[u8]) -> Result<(), HostError> {
        let handle = self.closed_handle(node)?;
        self.session.host.restore_live_state(handle, bytes)?;
        self.dirty.remove(&node);
        Ok(())
    }

    /// Restarts `node`'s plugin. `old` is the kernel the block loop took out
    /// of the graph for it. When the host confirms the plugin's request
    /// (`MainThreadHost::pending_restarts`), `old` is dropped and the plugin
    /// reactivated, and the new kernel (with its new `latency_frames`) is
    /// returned; otherwise `old` comes back, reporting the plugin's new
    /// latency if all the plugin did was announce one.
    pub fn restart(
        &mut self,
        node: NodeId,
        old: Box<dyn AudioKernel>,
    ) -> Result<Box<dyn AudioKernel>, RenderError> {
        self.session.take_latency_changes()?;
        if !self.session.pending()?.contains(&node) {
            return Ok(old);
        }
        let path = self
            .paths
            .get(&node)
            .cloned()
            .unwrap_or_else(|| format!("node {}", node.0));
        self.session
            .reactivate(node, old, &self.spine, &path, self.sample_rate)
    }
}
