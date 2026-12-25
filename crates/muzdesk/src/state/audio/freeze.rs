use super::*;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub enum FreezeTarget {
    Track(String),
    Bus(String),
}

impl FreezeTarget {
    pub(super) fn id(&self) -> &str {
        match self {
            Self::Track(id) | Self::Bus(id) => id,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreezeRejectReason {
    UnknownStrip,
    MasterNotFreezable,
    EmptyBus,
    NoFreezeCut,
    ExternalSidechainTap {
        source_track: String,
        target_strip: String,
    },
    ExternalSendTap {
        source_track: String,
        target_bus: String,
    },
    CapturedByBus {
        bus_id: String,
    },
}

#[derive(Clone, Debug)]
pub struct FrozenStrip {
    pub captured_inputs: Vec<String>,
    cut: FreezeCut,
    pub(super) input: FrozenInput,
    mix_signature: String,
}

#[derive(Debug)]
pub struct FreezeJobOutput {
    audio: CachedAudio,
    artifact: Option<PathBuf>,
    mix_signature: String,
    sample_rate: u32,
}

#[derive(Clone, Debug)]
pub struct FreezeCut {
    pub(super) target: FreezeTarget,
    pub(super) node: NodeId,
    pub(super) upstream: Arc<BTreeSet<NodeId>>,
    captured_inputs: Vec<String>,
    routing_key: String,
}

fn freeze_cut(
    topo: &SessionTopology,
    target: FreezeTarget,
) -> Result<FreezeCut, FreezeRejectReason> {
    let id = target.id();
    if matches!(&target, FreezeTarget::Bus(id) if id == "master") {
        return Err(FreezeRejectReason::MasterNotFreezable);
    }
    let node = match &target {
        FreezeTarget::Track(_) => topo
            .tracks
            .iter()
            .find(|track| track.track_id == id)
            .ok_or(FreezeRejectReason::UnknownStrip)?
            .insert_nodes
            .last()
            .copied()
            .ok_or(FreezeRejectReason::NoFreezeCut)?,
        FreezeTarget::Bus(_) => {
            let bus = topo
                .buses
                .iter()
                .find(|bus| bus.bus_id == id)
                .ok_or(FreezeRejectReason::UnknownStrip)?;
            bus.insert_nodes.last().copied().unwrap_or(bus.node_id)
        }
    };
    let incoming: BTreeMap<_, Vec<_>> = {
        let mut incoming = BTreeMap::<_, Vec<_>>::new();
        for edge in &topo.edges {
            incoming.entry(edge.to).or_default().push(edge.from);
        }
        incoming
    };
    let mut upstream = BTreeSet::new();
    let mut todo: Vec<_> = incoming.get(&node).into_iter().flatten().copied().collect();
    while let Some(from) = todo.pop() {
        if upstream.insert(from) {
            todo.extend(incoming.get(&from).into_iter().flatten().copied());
        }
    }
    if upstream.is_empty() {
        return Err(if matches!(target, FreezeTarget::Bus(_)) {
            FreezeRejectReason::EmptyBus
        } else {
            FreezeRejectReason::NoFreezeCut
        });
    }

    let mut owners = BTreeMap::new();
    let mut faders = BTreeSet::new();
    for track in &topo.tracks {
        faders.extend(track.insert_nodes.last().copied());
        for nid in track
            .instrument_node
            .into_iter()
            .chain(track.insert_nodes.iter().copied())
        {
            owners.insert(nid, track.track_id.as_str());
        }
    }
    for bus in &topo.buses {
        faders.insert(muz_render::bus_output_node(bus));
        for nid in std::iter::once(bus.node_id).chain(bus.insert_nodes.iter().copied()) {
            owners.insert(nid, bus.bus_id.as_str());
        }
    }
    let mut captured_inputs = Vec::new();
    if matches!(target, FreezeTarget::Bus(_)) {
        let name = |nid| {
            owners
                .get(&nid)
                .copied()
                .or_else(|| {
                    topo.devices
                        .iter()
                        .find(|dev| dev.node_id == nid)
                        .map(|dev| dev.path.as_str())
                })
                .unwrap_or_default()
        };
        for edge in &topo.edges {
            if !upstream.contains(&edge.from) || upstream.contains(&edge.to) || edge.to == node {
                continue;
            }
            let source = name(edge.from);
            // Retain the bus's own sends and the other destinations of live faders.
            if !edge.is_sidechain && (source == id || faders.contains(&edge.from)) {
                continue;
            }
            let destination = name(edge.to);
            return Err(if edge.is_sidechain {
                FreezeRejectReason::ExternalSidechainTap {
                    source_track: source.into(),
                    target_strip: destination.into(),
                }
            } else {
                let target_bus = destination
                    .split_once(".send.")
                    .map_or(destination, |(_, bus)| bus);
                FreezeRejectReason::ExternalSendTap {
                    source_track: source.into(),
                    target_bus: target_bus.into(),
                }
            });
        }
        captured_inputs = upstream
            .iter()
            .filter_map(|node| owners.get(node).copied())
            .filter(|&owner| owner != id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect();
    }
    let routes: Vec<_> = topo
        .edges
        .iter()
        .filter(|edge| {
            upstream.contains(&edge.from) && (edge.to == node || upstream.contains(&edge.to))
        })
        .collect();
    let routing_key = audio_cache::key(&[&muz_graph::identity::audio_digest(
        "desk-routes",
        &(node, routes),
    )]);
    Ok(FreezeCut {
        target,
        node,
        upstream: Arc::new(upstream),
        captured_inputs,
        routing_key,
    })
}

fn freeze_key(
    workspace_key: &str,
    asset_key: &[u8; 32],
    cut: &FreezeCut,
    mix_signature: &str,
    rate: u32,
) -> String {
    audio_cache::key(&[
        b"freeze",
        workspace_key.as_bytes(),
        asset_key,
        &muz_graph::identity::audio_digest("desk-freeze", &cut.target),
        cut.routing_key.as_bytes(),
        mix_signature.as_bytes(),
        &rate.to_le_bytes(),
    ])
}

impl DeskState {
    pub fn freeze_eligibility(
        &self,
        target: FreezeTarget,
    ) -> Result<Vec<String>, FreezeRejectReason> {
        Ok(self.checked_freeze_cut(target)?.captured_inputs)
    }

    fn checked_freeze_cut(&self, target: FreezeTarget) -> Result<FreezeCut, FreezeRejectReason> {
        if let Some(bus) = self.frozen_bus_capturing_strip(target.id()) {
            return Err(FreezeRejectReason::CapturedByBus { bus_id: bus.into() });
        }
        freeze_cut(self.mix_reference_topology(), target)
    }

    pub(super) fn freeze_path(&self, strip: &str) -> Option<PathBuf> {
        Some(audio_cache::freeze_manifest(
            self.document.project_root.as_deref()?,
            self.document.compile_target_path.as_deref()?,
            strip,
        ))
    }

    pub fn start_freeze(&mut self, target: FreezeTarget) -> Result<(), FreezeRejectReason> {
        let cut = self.checked_freeze_cut(target)?;
        let id = cut.target.id().to_owned();
        if self.frozen_strips.contains_key(&id) {
            return Ok(());
        }
        let rate = self.audio_sample_rate();
        let mut topo = self.mix_reference_topology().clone();
        let mix = self.offline_mix(&topo, Some(&cut));
        let mix_signature = mix.signature();
        let workspace_key = self.audible_workspace_key().to_owned();
        let path = self.freeze_path(&id);
        let ws = self.audible_workspace().clone();
        let daemon = self.services.daemon.clone();
        let job = self.register_bg_job(BgJobKind::Freeze(id.clone()), id.clone());
        self.freeze_states.insert(id, FreezeStatus::Queued);
        let result_cut = cut.clone();
        self.spawn_bg_job(
            job,
            "mz-freeze",
            move |entry| {
                let run = || -> Result<_> {
                    let key = freeze_key(
                        &workspace_key,
                        &audio_cache::asset_key(&ws, &topo, rate),
                        &cut,
                        &mix_signature,
                        rate,
                    );
                    let artifact = path
                        .as_ref()
                        .map(|path| path.with_file_name(format!("freeze-{key}.toml")));
                    if let Some(path) = &artifact
                        && let Ok(audio) = audio_cache::load(path, &key, rate, 0, &entry.cancel)
                    {
                        return Ok(FreezeJobOutput {
                            audio,
                            artifact,
                            mix_signature,
                            sample_rate: rate,
                        });
                    }
                    let inputs: Vec<_> = topo
                        .edges
                        .iter()
                        .filter(|edge| edge.to == cut.node)
                        .collect();
                    let direct = match inputs.as_slice() {
                        [edge]
                            if !edge.is_sidechain
                                && edge.gain_db == 0.0
                                && !mix.live.muted_edges.contains(&(edge.from, edge.to)) =>
                        {
                            Some(edge.from)
                        }
                        _ => None,
                    };
                    let capture = direct.unwrap_or(cut.node);
                    if direct.is_none() {
                        if let Some(fader) = topo
                            .devices
                            .iter_mut()
                            .find(|device| device.node_id == cut.node)
                        {
                            fader.param_values = vec![(ParamIdx(0), 0.0), (ParamIdx(1), 0.0)];
                        }
                        topo.automations.retain(|lane| lane.target_node != cut.node);
                    }
                    let request = RenderRequest::full().nodes(vec![capture]);
                    let DeskAudio { mut output, damage } = render_desk_audio(
                        &ws,
                        topo,
                        mix,
                        if direct.is_some() {
                            RenderOrigin::Score(daemon.as_ref())
                        } else {
                            RenderOrigin::Modified
                        },
                        &request,
                        rate,
                        entry,
                    )?;
                    if let Some(damage) = damage {
                        anyhow::bail!("Freeze was not saved: {damage}");
                    }
                    let pcm = output.nodes.remove(&capture).unwrap_or_default();
                    let audio = audio_cache::publish(
                        artifact.as_deref(),
                        &key,
                        rate,
                        0,
                        pcm,
                        None,
                        &entry.cancel,
                    )?;
                    anyhow::ensure!(
                        artifact.is_none() || audio.path.is_some(),
                        "Freeze could not be saved. Check the project directory and cache space."
                    );
                    Ok(FreezeJobOutput {
                        audio,
                        artifact,
                        mix_signature,
                        sample_rate: rate,
                    })
                };
                run().map_err(|err| err.to_string())
            },
            move |job, result| BgCompletion::FreezeCacheDone {
                job,
                cut: result_cut,
                result,
            },
        );
        Ok(())
    }

    pub(in crate::state) fn complete_freeze(
        &mut self,
        stamp: BgJobStamp,
        cut: FreezeCut,
        result: Result<FreezeJobOutput, String>,
    ) {
        let Some(entry) = self.finish_bg_job(&stamp) else {
            return;
        };
        let id = cut.target.id().to_owned();
        if let Err(err) = result.and_then(|output| self.accept_freeze(cut, output)) {
            self.freeze_states
                .insert(id, FreezeStatus::Failed(err.clone()));
            self.report_bg_job_error(Some(stamp), entry.kind, err);
        }
    }

    pub(in crate::state) fn complete_restored_freeze(
        &mut self,
        job: BgJobStamp,
        cut: FreezeCut,
        result: Result<Option<FreezeJobOutput>, String>,
    ) {
        let Some(entry) = self.finish_bg_job(&job) else {
            return;
        };
        let id = cut.target.id().to_owned();
        match result {
            Ok(Some(output)) => {
                if let Err(err) = self.accept_freeze(cut, output) {
                    self.freeze_states
                        .insert(id, FreezeStatus::Failed(err.clone()));
                    self.report_bg_job_error(Some(job), entry.kind, err);
                }
            }
            Ok(None) => {
                self.freeze_states.insert(id, FreezeStatus::OutOfDate);
            }
            Err(err) => {
                self.freeze_states
                    .insert(id, FreezeStatus::Failed(err.clone()));
                self.report_bg_job_error(Some(job), entry.kind, err);
            }
        }
    }

    fn accept_freeze(&mut self, cut: FreezeCut, output: FreezeJobOutput) -> Result<(), String> {
        let id = cut.target.id().to_owned();
        let mix = self.offline_mix(self.mix_reference_topology(), Some(&cut));
        if output.sample_rate != self.audio_sample_rate() || output.mix_signature != mix.signature()
        {
            self.freeze_states.insert(id, FreezeStatus::OutOfDate);
            return Ok(());
        }
        if let (Some(path), Some(artifact)) = (self.freeze_path(&id), output.artifact) {
            audio_cache::activate_freeze(&path, &artifact).map_err(|err| err.to_string())?;
        }
        let input = FrozenInput {
            pcm: output.audio.pcm,
            captured: cut.upstream.clone(),
        };
        if self.loading_seq.is_none()
            && let Some(engine) = &self.services.engine
        {
            engine.send(EngineCmd::SetFrozenInput(cut.node, Some(input.clone())));
        }
        self.freeze_states.insert(id.clone(), FreezeStatus::Frozen);
        self.frozen_strips.insert(
            id,
            FrozenStrip {
                captured_inputs: cut.captured_inputs.clone(),
                cut,
                input,
                mix_signature: output.mix_signature,
            },
        );
        Ok(())
    }

    pub(in crate::state) fn frozen_inputs(&self) -> BTreeMap<NodeId, FrozenInput> {
        self.frozen_strips
            .values()
            .map(|strip| (strip.cut.node, strip.input.clone()))
            .collect()
    }

    pub(crate) fn frozen_input_slots(&self) -> crate::engine::FrozenInputs {
        let mut slots = crate::engine::frozen_input_slots(self.mix_reference_topology());
        for strip in self.frozen_strips.values() {
            if let Some(slot) = slots.get_mut(strip.cut.node.0 as usize) {
                *slot = Some(strip.input.clone());
            }
        }
        slots
    }

    pub(in crate::state) fn restore_freeze_cache(&mut self) {
        let pending: Vec<_> = self
            .bg_jobs
            .values()
            .filter(|job| matches!(job.kind, BgJobKind::Freeze(_)))
            .map(|job| job.stamp.job_id)
            .collect();
        for id in pending {
            self.cancel_bg_job(id);
        }
        for id in std::mem::take(&mut self.frozen_strips).into_keys() {
            self.freeze_states.insert(id, FreezeStatus::OutOfDate);
        }
        let rate = self.audio_sample_rate();
        let targets: Vec<_> = self
            .strips
            .iter()
            .filter_map(|strip| {
                if strip.id == "master" {
                    return None;
                }
                let path = self.freeze_path(&strip.id).filter(|path| path.is_file())?;
                let target = if strip.is_bus {
                    FreezeTarget::Bus(strip.id.clone())
                } else {
                    FreezeTarget::Track(strip.id.clone())
                };
                Some((target, path))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let topo = Arc::new(self.mix_reference_topology().clone());
        let ws = Arc::new(self.audible_workspace().clone());
        let workspace_key = Arc::<str>::from(self.audible_workspace_key());
        let asset_key = Arc::new(std::sync::OnceLock::new());
        for (target, path) in targets {
            let id = target.id().to_owned();
            let Ok(cut) = freeze_cut(&topo, target) else {
                self.freeze_states.insert(id, FreezeStatus::OutOfDate);
                continue;
            };
            let mix_signature = self.offline_mix(&topo, Some(&cut)).signature();
            let topo = topo.clone();
            let ws = ws.clone();
            let workspace_key = workspace_key.clone();
            let asset_key = asset_key.clone();
            let result_cut = cut.clone();
            let job = self.register_bg_job(BgJobKind::Freeze(id.clone()), id.clone());
            self.freeze_states.insert(id, FreezeStatus::Queued);
            self.spawn_bg_job(
                job,
                "mz-freeze-restore",
                move |entry| {
                    let key = freeze_key(
                        &workspace_key,
                        asset_key.get_or_init(|| audio_cache::asset_key(&ws, &topo, rate)),
                        &cut,
                        &mix_signature,
                        rate,
                    );
                    Ok(audio_cache::load(&path, &key, rate, 0, &entry.cancel)
                        .ok()
                        .map(|audio| FreezeJobOutput {
                            audio,
                            artifact: None,
                            mix_signature,
                            sample_rate: rate,
                        }))
                },
                move |job, result| BgCompletion::FreezeRestored {
                    job,
                    cut: result_cut,
                    result,
                },
            );
        }
    }

    pub fn frozen_bus_capturing_strip(&self, strip_id: &str) -> Option<&str> {
        self.frozen_strips.iter().find_map(|(id, strip)| {
            strip
                .captured_inputs
                .iter()
                .any(|captured| captured == strip_id)
                .then_some(id.as_str())
        })
    }

    pub fn unfreeze(&mut self, strip_id: &str) -> std::io::Result<()> {
        if let Some(path) = self.freeze_path(strip_id) {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        self.cancel_bg_job_kind(&BgJobKind::Freeze(strip_id.into()));
        self.detach_frozen(strip_id, FreezeStatus::Live);
        Ok(())
    }

    pub fn unfreeze_and_apply_upstream_edit<T>(
        &mut self,
        strip_id: &str,
        edit: impl FnOnce(&mut Self) -> T,
    ) -> std::io::Result<T> {
        while let Some(bus) = self.frozen_bus_capturing_strip(strip_id).map(str::to_owned) {
            self.unfreeze(&bus)?;
        }
        Ok(edit(self))
    }

    fn detach_frozen(&mut self, strip_id: &str, status: FreezeStatus) {
        if let Some(strip) = self.frozen_strips.remove(strip_id)
            && let Some(engine) = &self.services.engine
        {
            engine.send(EngineCmd::SetFrozenInput(strip.cut.node, None));
        }
        self.freeze_states.insert(strip_id.into(), status);
    }

    pub(crate) fn audio_mix_changed(&mut self) {
        if self.active_bounce_record_id().is_some() {
            self.bounce_mix_stale = true;
        }
        if self
            .active_bg_job_of_kind(&BgJobKind::Bounce)
            .is_some_and(|job| {
                self.bounce_history
                    .iter()
                    .any(|record| record.id == job.stamp.job_id)
            })
        {
            self.cancel_bg_job_kind(&BgJobKind::Bounce);
        }
        let outdated: Vec<_> = self
            .frozen_strips
            .iter()
            .filter_map(|(id, strip)| {
                let mix = self.offline_mix(self.mix_reference_topology(), Some(&strip.cut));
                (mix.signature() != strip.mix_signature).then(|| id.clone())
            })
            .collect();
        for id in outdated {
            self.detach_frozen(&id, FreezeStatus::OutOfDate);
        }
    }

    pub(in crate::state) fn strip_captured(&self, strip_idx: usize) -> bool {
        self.strips
            .get(strip_idx)
            .is_some_and(|strip| self.frozen_bus_capturing_strip(&strip.id).is_some())
    }
}

#[cfg(test)]
impl FreezeCut {
    pub(in crate::state) fn test_cut(id: &str) -> Self {
        Self {
            target: FreezeTarget::Track(id.into()),
            node: NodeId(0),
            upstream: Default::default(),
            captured_inputs: Vec::new(),
            routing_key: String::new(),
        }
    }
}
