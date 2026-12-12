//! Live audition of pending edits through the `ChangeRecord` path.
//!
//! Moving a fader, pan or knob gives instant feedback by steering the running graph. Once
//! the move is staged as a `ChangeRecord`, the desk evaluates every pending record the way
//! `mz apply` will: through the store's anchor resolution
//! ([`CollaborationStore::preview_changes`]) when a project folder is open, or through
//! `apply_change_to_workspace` (the in-memory apply) when there is none, then recompiles.
//! The engine then plays that compiled result, so live audition, the A/B bounce (which uses
//! [`evaluate_changes`] too) and the applied source all come from one evaluation.
//!
//! A record the evaluation cannot apply, or that evaluates to a different value than the
//! one staged, is reported on its card and in the error banner, and its control returns to
//! the value the engine actually plays.

use crate::engine::{EngineCmd, SwapMode, ensure_renderable_topology};
use crate::state::{
    BgCompletion, DeskState, build_strips_from_topology, compile_mutated_workspace,
};
use muz_proto::ChangeRecord;
use muz_score::{CompiledWorkspace, apply_change_to_workspace};
use muz_types::SessionTopology;
use muz_workspace::CollaborationStore;
use std::collections::BTreeMap;
use std::path::Path;

const MAX_PENDING_LOADS: usize = 2;

/// The source plus every pending record that applied, compiled, and the records that did not.
#[derive(Debug)]
pub struct ChangeEvaluation {
    pub workspace: CompiledWorkspace,
    /// `(record ulid, reason)` for every record that could not be applied, in order.
    pub failures: Vec<(String, String)>,
}

/// Evaluate `changes` against `source` exactly as applying them would: through the project
/// store's resolution when `project_root` is a folder, else through the in-memory apply.
/// A record that fails is skipped and reported; a compile failure of the result is an error.
pub fn evaluate_changes(
    source: &CompiledWorkspace,
    changes: &[ChangeRecord],
    project_root: Option<&Path>,
) -> Result<ChangeEvaluation, String> {
    let mut ws = source.clone();
    let mut failures = Vec::new();
    match project_root.filter(|r| r.is_dir()) {
        Some(root) => {
            let store = CollaborationStore::open(root).map_err(|e| e.to_string())?;
            let preview = store.preview_changes(changes).map_err(|e| e.to_string())?;
            failures = preview.failures;
            let canon_root = root.canonicalize().ok();
            for (rel, contents) in preview.files {
                // A file the piece does not load cannot change it, after apply either.
                let key = [Some(root), canon_root.as_deref()]
                    .into_iter()
                    .flatten()
                    .map(|r| r.join(&rel))
                    .find(|p| ws.source.files.contains_key(p));
                if let Some(key) = key {
                    ws.set_source(key, contents);
                }
            }
        }
        None => {
            for rec in changes {
                let mut trial = ws.clone();
                match apply_change_to_workspace(&mut trial, rec) {
                    Ok(_) => ws = trial,
                    Err(e) => failures.push((rec.ulid.clone(), format!("{e:?}"))),
                }
            }
        }
    }
    let workspace = compile_mutated_workspace(&ws)?;
    Ok(ChangeEvaluation {
        workspace,
        failures,
    })
}

/// Inputs of one evaluation: the source it ran against and the pending records, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditionKey {
    pub source_generation: u64,
    pub ulids: Vec<String>,
}

/// Which compiled graph the engine plays.
#[derive(Clone, Debug, Default)]
pub enum AuditionGraph {
    /// The source as written (no pending records, or their evaluation failed to compile).
    #[default]
    Source,
    /// The source with the pending records applied; this is the graph's own topology.
    Edits(Box<SessionTopology>),
}

/// Live-audition state of a desk session.
#[derive(Clone, Debug, Default)]
pub struct LiveAudition {
    /// Inputs the engine should be playing.
    pub requested: Option<AuditionKey>,
    /// Inputs of the evaluation running on the worker thread.
    pub in_flight: Option<AuditionKey>,
    /// Graph the engine plays; live mix overrides are relative to its topology.
    pub playing: AuditionGraph,
    pending_loads: BTreeMap<u64, PendingAuditionLoad>,
    playing_source: Option<AuditionSource>,
    /// Records of the current evaluation that do not sound as staged, with the reason.
    pub failures: BTreeMap<String, String>,
    /// Compile failure of the current evaluation, when the edits could not be built at all.
    pub error: Option<String>,
    banner: Option<(String, Option<String>)>,
}

#[derive(Clone, Debug)]
struct PendingAuditionLoad {
    graph: AuditionGraph,
    source: Option<AuditionSource>,
}

#[derive(Clone, Debug)]
struct AuditionSource {
    workspace: Box<CompiledWorkspace>,
    key: String,
}

impl LiveAudition {
    /// `true` while an evaluation is requested but not yet playing.
    pub fn is_settling(&self) -> bool {
        self.in_flight.is_some() || self.has_pending_loads()
    }

    pub(crate) fn has_pending_loads(&self) -> bool {
        !self.pending_loads.is_empty()
    }

    pub(crate) fn worker_stopped(&mut self) {
        if !self.pending_loads.is_empty() || self.in_flight.is_some() {
            self.pending_loads.clear();
            self.requested = None;
        }
    }

    pub(crate) fn use_written_source(&mut self) {
        self.playing = AuditionGraph::Source;
        self.playing_source = None;
        self.pending_loads.clear();
    }
}

/// Relative tolerance for "the evaluated value is the staged value": the lens writes
/// three decimals in the written unit.
fn same_value(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-3 * a.abs().max(b.abs()).max(1.0)
}

impl DeskState {
    pub fn audible_workspace(&self) -> &CompiledWorkspace {
        self.edits
            .audition
            .playing_source
            .as_ref()
            .map_or(&self.document.workspace, |source| &*source.workspace)
    }

    pub(crate) fn audition_source_key(&self) -> Option<&str> {
        self.edits
            .audition
            .playing_source
            .as_ref()
            .map(|source| source.key.as_str())
    }

    /// Topology of the graph the engine plays, which live mix overrides are relative to.
    pub fn mix_reference_topology(&self) -> &SessionTopology {
        match &self.edits.audition.playing {
            AuditionGraph::Source => &self.document.topology,
            AuditionGraph::Edits(topo) => topo,
        }
    }

    /// Why the pending record `ulid` does not sound as staged, if it does not.
    pub fn audition_failure(&self, ulid: &str) -> Option<&str> {
        self.edits.audition.failures.get(ulid).map(String::as_str)
    }

    /// Bring the engine's graph in line with the source and the pending records: nothing to
    /// do when it already matches, back to the source when nothing is pending, otherwise an
    /// evaluation on a worker thread (one at a time; a newer request waits for it).
    pub fn sync_audition(&mut self) {
        if self.live_swap_blocked()
            || self.loading_seq.is_some()
            || self.desk_worker_busy()
            || self.edits.audition.pending_loads.len() >= MAX_PENDING_LOADS
        {
            return;
        }
        let key = AuditionKey {
            source_generation: self.document.source_generation,
            ulids: self
                .edits
                .changes
                .iter()
                .map(|c| c.record.ulid.clone())
                .collect(),
        };
        if self.edits.audition.requested.as_ref() == Some(&key) {
            return;
        }
        self.clear_audition_banner();
        self.edits.audition.requested = Some(key.clone());
        if key.ulids.is_empty() {
            self.edits.audition.failures.clear();
            self.edits.audition.error = None;
            let latest_graph = self
                .edits
                .audition
                .pending_loads
                .last_key_value()
                .map_or(&self.edits.audition.playing, |(_, load)| &load.graph);
            let on_source = matches!(latest_graph, AuditionGraph::Source);
            if !on_source {
                self.load_audition_graph(self.document.workspace.clone(), AuditionGraph::Source);
            }
            return;
        }
        if self.edits.audition.in_flight.is_none() {
            self.spawn_audition(key);
        }
    }

    fn spawn_audition(&mut self, key: AuditionKey) {
        self.edits.audition.in_flight = Some(key.clone());
        let source = self.document.workspace.clone();
        let records: Vec<ChangeRecord> = self
            .edits
            .changes
            .iter()
            .map(|c| c.record.clone())
            .collect();
        let root = self.document.project_root.clone();
        let tx = self.services.bg_jobs.sender();
        let waker = self.services.waker.0.clone();
        let spawned = std::thread::Builder::new()
            .name("mz-desk-audition".into())
            .spawn(move || {
                let result = evaluate_changes(&source, &records, root.as_deref()).map(Box::new);
                let _ = tx.send(BgCompletion::AuditionEvaluated { key, result });
                if let Some(w) = waker {
                    w();
                }
            });
        if let Err(e) = spawned {
            self.edits.audition.in_flight = None;
            self.set_audition_banner(format!("Could not evaluate pending edits: {e}"));
        }
    }

    /// Install a finished evaluation, or start the next one when the request moved on.
    pub(crate) fn install_audition(
        &mut self,
        key: AuditionKey,
        result: Result<Box<ChangeEvaluation>, String>,
    ) {
        self.edits.audition.in_flight = None;
        if self.live_swap_blocked()
            || self.loading_seq.is_some()
            || self.desk_worker_busy()
            || key.source_generation != self.document.source_generation
            || self.edits.audition.pending_loads.len() >= MAX_PENDING_LOADS
        {
            self.edits.audition.requested = None;
            self.sync_audition();
            return;
        }
        if self.edits.audition.requested.as_ref() != Some(&key) {
            if let Some(next) = self.edits.audition.requested.clone()
                && !next.ulids.is_empty()
            {
                self.spawn_audition(next);
            }
            return;
        }
        self.edits.audition.failures.clear();
        let (ws, graph) = match result {
            Ok(eval) => {
                self.edits.audition.error = None;
                self.edits.audition.failures = eval.failures.into_iter().collect();
                let topo = ensure_renderable_topology(&eval.workspace);
                (eval.workspace, AuditionGraph::Edits(Box::new(topo)))
            }
            Err(e) => {
                self.edits.audition.error = Some(e);
                (self.document.workspace.clone(), AuditionGraph::Source)
            }
        };
        self.load_audition_graph(ws, graph);
        if let Some(e) = &self.edits.audition.error {
            self.set_audition_banner(format!(
                "Pending edits do not compile, playing the source: {e}"
            ));
        } else if let Some((ulid, why)) = self.edits.audition.failures.iter().next() {
            let summary = self
                .edits
                .changes
                .iter()
                .find(|c| &c.record.ulid == ulid)
                .map_or(ulid.as_str(), |c| c.record.summary.as_str());
            self.set_audition_banner(format!(
                "{} pending edit(s) do not sound as staged; {summary}: {why}",
                self.edits.audition.failures.len()
            ));
        }
    }

    fn set_audition_banner(&mut self, message: String) {
        self.clear_audition_banner();
        let previous = self.error_banner.clone();
        self.set_error(message);
        if let Some(shown) = self.error_banner.clone() {
            self.edits.audition.banner = Some((shown, previous));
        }
    }

    pub(crate) fn clear_audition_banner(&mut self) {
        if let Some((banner, previous)) = self.edits.audition.banner.take()
            && self.error_banner.as_ref() == Some(&banner)
        {
            self.error_banner = previous;
        }
    }

    /// Set every control that has a pending parameter record to the value `engine_topo`
    /// gives it, and record a failure for each applied record whose evaluated value differs
    /// from its staged one. The running graph is steered to the same values at once.
    fn reconcile_controls_with(&mut self, engine_topo: &SessionTopology) {
        let evaluated = build_strips_from_topology(engine_topo);
        let mut mix_changed = false;
        let ops: Vec<(String, muz_proto::ParamOverrideOp)> = self
            .edits
            .changes
            .iter()
            .flat_map(|c| {
                c.record
                    .affected_controls()
                    .map(move |op| (c.record.ulid.clone(), op))
            })
            .collect();
        for (ulid, op) in ops {
            let value = evaluated.iter().find_map(|s| match op.param_id.as_str() {
                "gain_db" if s.id == op.node_path => Some(s.default_gain_db),
                "pan" if s.id == op.node_path => Some(s.default_pan),
                _ => s
                    .params
                    .iter()
                    .find(|p| p.node_path == op.node_path && p.param_id == op.param_id)
                    .map(|p| p.default_value),
            });
            // A record on a parameter the desk shows no control for (staged elsewhere under
            // another spelling) still sounds through the evaluated graph; there is no
            // control to set or compare.
            let Some(value) = value else {
                continue;
            };
            let applied = self.edits.audition.error.is_none()
                && !self.edits.audition.failures.contains_key(&ulid);
            if applied && !same_value(value, op.to_value) {
                self.edits.audition.failures.insert(
                    ulid.clone(),
                    format!("evaluates to {value:.3}, staged {:.3}", op.to_value),
                );
            }
            for strip in &mut self.strips {
                if strip.id == op.node_path && op.param_id == "gain_db" {
                    mix_changed |= strip.gain_db != value;
                    strip.gain_db = value;
                } else if strip.id == op.node_path && op.param_id == "pan" {
                    mix_changed |= strip.pan != value;
                    strip.pan = value;
                }
                for p in &mut strip.params {
                    if p.node_path == op.node_path && p.param_id == op.param_id {
                        mix_changed |= p.value != value;
                        if p.value != value
                            && let Some(eng) = &self.services.engine
                        {
                            eng.send(EngineCmd::SetDeviceParam {
                                node_id: p.node_id,
                                param: p.param_idx,
                                value,
                            });
                        }
                        p.value = value;
                        p.normalized = crate::mix::param_to_norm(value, p.scale);
                        p.formatted = crate::mix::format_param_value(value, p.scale, p.domain);
                    }
                }
            }
        }
        if mix_changed {
            self.audio_mix_changed();
            self.push_live_mix();
        }
    }

    /// Send `ws` to the engine; the mix reference switches to `graph` once the engine has
    /// swapped it in (at once when no engine runs).
    fn load_audition_graph(&mut self, ws: CompiledWorkspace, graph: AuditionGraph) {
        let topology = match &graph {
            AuditionGraph::Source => self.document.topology.clone(),
            AuditionGraph::Edits(topology) => (**topology).clone(),
        };
        let audition_source = matches!(graph, AuditionGraph::Edits(_)).then(|| AuditionSource {
            key: crate::audio_cache::workspace_key(&ws),
            workspace: Box::new(ws.clone()),
        });
        match &self.services.engine {
            Some(eng) => {
                let mix = crate::mix::compute_live_mix_state(&topology, &self.strips);
                let seq = eng.load_workspace_with_mix(Box::new(ws), SwapMode::Gapless, Some(mix));
                self.edits.audition.pending_loads.insert(
                    seq,
                    PendingAuditionLoad {
                        graph,
                        source: audition_source,
                    },
                );
            }
            None => {
                self.edits.audition.pending_loads.clear();
                self.install_audible_graph(graph, audition_source);
            }
        }
    }

    fn install_audible_graph(&mut self, graph: AuditionGraph, source: Option<AuditionSource>) {
        let changed =
            self.audition_source_key() != source.as_ref().map(|source| source.key.as_str());
        self.edits.audition.playing = graph;
        self.edits.audition.playing_source = source;
        let topology = self.mix_reference_topology().clone();
        self.reconcile_controls_with(&topology);
        if changed {
            self.audible_workspace_changed();
        } else if let Some(engine) = &self.services.engine {
            engine.send(EngineCmd::SetFrozenInputs(self.frozen_input_slots()));
        }
        self.push_live_mix();
    }

    pub fn poll_audition_load(&mut self) -> bool {
        if self.recovery.status.stopped() {
            return false;
        }
        let Some(engine) = &self.services.engine else {
            return false;
        };
        if !self.edits.audition.has_pending_loads() {
            return false;
        }
        let latest = engine.latest_load_seq();
        let pending = engine.is_load_pending();
        let failed = engine.failed_load_seq();
        let completed = engine.loaded_seq();
        let loads = &mut self.edits.audition.pending_loads;
        let before = loads.len();
        let installed = loads.remove(&completed);
        // A superseded request may already have passed the engine's swap fence.
        loads.retain(|&seq, _| seq > completed && seq != failed && (pending || seq >= latest));
        let changed = loads.len() != before;
        if let Some(load) = installed {
            self.install_audible_graph(load.graph, load.source);
        }
        changed
    }
}
