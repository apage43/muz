use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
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
    key: String,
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
    let routing_key = format!("{node:?}{routes:?}");
    Ok(FreezeCut {
        target,
        node,
        upstream: Arc::new(upstream),
        captured_inputs,
        routing_key,
    })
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
        freeze_cut(&self.topology, target)
    }

    fn freeze_key(&self, cut: &FreezeCut, mix: &OfflineMix, rate: u32) -> String {
        audio_cache::key(&[
            b"freeze",
            self.audio_backend.source.key.as_bytes(),
            cut.target.id().as_bytes(),
            format!("{:?}", cut.target).as_bytes(),
            cut.routing_key.as_bytes(),
            mix.signature().as_bytes(),
            &rate.to_le_bytes(),
        ])
    }

    pub(super) fn freeze_path(&self, strip: &str) -> Option<PathBuf> {
        Some(audio_cache::freeze_manifest(
            self.project_root.as_deref()?,
            self.compile_target_path.as_deref()?,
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
        let mix = self.offline_mix(&self.topology, Some(&cut));
        let key = self.freeze_key(&cut, &mix, rate);
        let path = self.freeze_path(&id);
        let artifact = path
            .as_ref()
            .map(|path| path.with_file_name(format!("freeze-{key}.toml")));
        let (ws, mut topo, daemon) = (
            self.workspace.clone(),
            self.topology.clone(),
            self.services.daemon.clone(),
        );
        let job = self.register_bg_job(BgJobKind::Freeze(id.clone()), id.clone());
        self.freeze_states.insert(id, FreezeStatus::Queued);
        let result_cut = cut.clone();
        self.spawn_bg_job(
            job,
            "mz-freeze",
            move |entry| {
                let run = || -> Result<_> {
                    if let Some(path) = &artifact
                        && let Ok(audio) = audio_cache::load(path, &key, rate, 0)
                    {
                        return Ok((audio, key, artifact));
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
                    let mut output = render_desk_audio(
                        &ws,
                        topo,
                        mix,
                        direct.is_some(),
                        daemon.as_ref(),
                        &request,
                        rate,
                        entry,
                    )?;
                    let pcm = output.nodes.remove(&capture).unwrap_or_default();
                    let audio = audio_cache::publish(
                        artifact.as_deref(),
                        &key,
                        rate,
                        0,
                        pcm,
                        &entry.cancel,
                    )?;
                    Ok((audio, key, artifact))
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
        result: Result<(CachedAudio, String, Option<PathBuf>), String>,
    ) {
        let Some(entry) = self.finish_bg_job(&stamp) else {
            return;
        };
        let id = cut.target.id().to_owned();
        let result = result.and_then(|(audio, key, artifact)| {
            let current = self.offline_mix(&self.topology, Some(&cut));
            if self.freeze_key(&cut, &current, self.audio_sample_rate()) != key {
                self.freeze_states
                    .insert(id.clone(), FreezeStatus::OutOfDate);
                return Ok(());
            }
            if let (Some(path), Some(artifact)) = (self.freeze_path(&id), artifact) {
                audio_cache::activate_freeze(&path, &artifact).map_err(|err| err.to_string())?;
            }
            self.install_frozen(cut, audio, key);
            Ok(())
        });
        if let Err(err) = result {
            self.freeze_states
                .insert(id, FreezeStatus::Failed(err.clone()));
            self.report_bg_job_error(Some(stamp), entry.kind, err);
        }
    }

    fn install_frozen(&mut self, cut: FreezeCut, audio: CachedAudio, key: String) {
        let id = cut.target.id().to_owned();
        let input = FrozenInput {
            pcm: audio.pcm,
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
                key,
            },
        );
    }

    pub(in crate::state) fn frozen_inputs(&self) -> BTreeMap<NodeId, FrozenInput> {
        self.frozen_strips
            .values()
            .map(|strip| (strip.cut.node, strip.input.clone()))
            .collect()
    }

    pub(in crate::state) fn restore_freeze_cache(&mut self) {
        self.frozen_strips.clear();
        let rate = self.audio_sample_rate();
        let targets: Vec<_> = self
            .strips
            .iter()
            .filter_map(|strip| {
                if strip.id == "master" {
                    return None;
                }
                Some(if strip.is_bus {
                    FreezeTarget::Bus(strip.id.clone())
                } else {
                    FreezeTarget::Track(strip.id.clone())
                })
            })
            .collect();
        for target in targets {
            let id = target.id().to_owned();
            let Some(path) = self.freeze_path(&id).filter(|path| path.exists()) else {
                continue;
            };
            let cached = freeze_cut(&self.topology, target).ok().and_then(|cut| {
                let mix = self.offline_mix(&self.topology, Some(&cut));
                let key = self.freeze_key(&cut, &mix, rate);
                let audio = audio_cache::load(&path, &key, rate, 0).ok()?;
                Some((cut, audio, key))
            });
            if let Some((cut, audio, key)) = cached {
                let input = FrozenInput {
                    pcm: audio.pcm,
                    captured: cut.upstream.clone(),
                };
                self.freeze_states.insert(id.clone(), FreezeStatus::Frozen);
                self.frozen_strips.insert(
                    id,
                    FrozenStrip {
                        captured_inputs: cut.captured_inputs.clone(),
                        cut,
                        input,
                        key,
                    },
                );
            } else {
                self.freeze_states.insert(id, FreezeStatus::OutOfDate);
            }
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
        if self.render_play_active {
            self.bounce_mix_stale = true;
        }
        self.cancel_bg_job_kind(&BgJobKind::Bounce);
        let outdated: Vec<_> = self
            .frozen_strips
            .iter()
            .filter_map(|(id, strip)| {
                let mix = self.offline_mix(&self.topology, Some(&strip.cut));
                (self.freeze_key(&strip.cut, &mix, self.audio_sample_rate()) != strip.key)
                    .then(|| id.clone())
            })
            .collect();
        for id in outdated {
            self.detach_frozen(&id, FreezeStatus::OutOfDate);
        }
    }

    pub(crate) fn frozen_inputs_for_audition(
        &mut self,
        topology: &SessionTopology,
        edits: bool,
    ) -> BTreeMap<NodeId, FrozenInput> {
        self.cancel_bg_job_kind(&BgJobKind::Bounce);
        if self.render_play_active {
            self.bounce_mix_stale = true;
        }
        if !edits {
            self.restore_freeze_cache();
            return self.frozen_inputs();
        }
        let edited_parts: BTreeSet<_> = self
            .changes
            .iter()
            .flat_map(|card| &card.record.mutations)
            .filter_map(|change| match change {
                ChangeMutation::Score(score) => Some(score.part_id.as_str()),
                ChangeMutation::Param(_) => None,
            })
            .collect();
        let changed: Vec<_> = self
            .frozen_strips
            .iter()
            .filter_map(|(id, strip)| {
                let upstream = &strip.cut.upstream;
                let source_devices = self
                    .topology
                    .devices
                    .iter()
                    .filter(|device| upstream.contains(&device.node_id));
                let devices = topology
                    .devices
                    .iter()
                    .filter(|device| upstream.contains(&device.node_id));
                let writes_score = topology.tracks.iter().any(|track| {
                    track
                        .instrument_node
                        .is_some_and(|node| upstream.contains(&node))
                        && track
                            .part_id
                            .as_deref()
                            .is_some_and(|part| edited_parts.contains(part))
                });
                let same_cut = freeze_cut(topology, strip.cut.target.clone())
                    .is_ok_and(|cut| cut.routing_key == strip.cut.routing_key);
                (writes_score || !same_cut || !source_devices.eq(devices)).then(|| id.clone())
            })
            .collect();
        for id in changed {
            self.detach_frozen(&id, FreezeStatus::OutOfDate);
        }
        self.frozen_inputs()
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
