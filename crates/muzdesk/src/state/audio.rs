use super::*;
use crate::audio_cache::{self, CachedAudio};
use crate::engine::{DeskAudio, FrozenInput, RenderOrigin, render_desk_audio};
use anyhow::{Result, ensure};
use muz_graph::LiveMixOverride;
use muz_render::{RenderRequest, SectionMode};
use std::time::Instant;

mod bounce;
mod freeze;
mod gates;
mod provenance;

use bounce::ActiveBounce;
pub use bounce::{
    BounceJobOutput, BounceRecord, BounceScope, BounceStatus, PlaybackSourceMode, ScoreSpan,
};
pub use freeze::{FreezeCut, FreezeJobOutput, FreezeRejectReason, FreezeTarget, FrozenStrip};
pub use gates::{DeskGateMetric, DeskGatesReport};
pub use provenance::ActiveSourceLocation;
pub(super) use provenance::PreparedAudioSource;

#[derive(Clone, Debug, Default)]
pub(super) struct AudioBackend {
    source: PreparedAudioSource,
    bounce_cache_dir: Option<PathBuf>,
    bounce: Option<ActiveBounce>,
    loading_bounce: Option<(BgJobId, u64)>,
    underruns_since: Option<Instant>,
    provenance_at: Option<Instant>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct OfflineMix {
    pub live: crate::mix::LiveMixState,
    pub params: BTreeMap<(NodeId, ParamIdx), f32>,
    pub score_muted: BTreeSet<String>,
}

impl OfflineMix {
    pub fn is_neutral(&self) -> bool {
        self.live.overrides.is_empty()
            && self.live.muted_edges.is_empty()
            && self.params.is_empty()
            && self.score_muted.is_empty()
    }

    fn recorded_overrides(&self, topo: &SessionTopology) -> BTreeMap<String, String> {
        let name = |id: NodeId| {
            topo.devices
                .iter()
                .find(|d| d.node_id == id)
                .map_or_else(|| id.0.to_string(), |d| d.path.clone())
        };
        let mut rows = BTreeMap::new();
        for (&id, value) in &self.live.overrides {
            rows.insert(
                format!("mix/{}", name(id)),
                format!(
                    "gain {} pan {} audible {}",
                    value.gain_scale, value.pan, value.audible
                ),
            );
        }
        for &(from, to) in &self.live.muted_edges {
            rows.insert(format!("edge/{}/{}", name(from), name(to)), "muted".into());
        }
        for (&(id, param), value) in &self.params {
            rows.insert(format!("param/{}/{}", name(id), param.0), value.to_string());
        }
        for id in &self.score_muted {
            rows.insert(format!("track/{id}"), "muted".into());
        }
        rows
    }

    fn signature(&self) -> String {
        let levels = self
            .live
            .overrides
            .iter()
            .map(|(node, mix)| {
                (
                    *node,
                    mix.gain_scale.to_bits(),
                    mix.pan.to_bits(),
                    mix.audible,
                )
            })
            .collect::<Vec<_>>();
        let params = self
            .params
            .iter()
            .map(|(key, v)| (*key, v.to_bits()))
            .collect::<Vec<_>>();
        let hash = muz_graph::identity::audio_digest(
            "desk-mix",
            &(levels, &self.live.muted_edges, params, &self.score_muted),
        );
        audio_cache::key(&[&hash])
    }
}

fn source_line(ws: &CompiledWorkspace, file: &str, byte: u32) -> Option<(PathBuf, usize)> {
    let path = Path::new(file);
    let (path, source) = ws.source.files.get_key_value(path).or_else(|| {
        ws.source
            .files
            .get_key_value(&ws.source.root_dir.join(path))
    })?;
    let prefix = source.get(..byte as usize)?;
    Some((
        path.clone(),
        1 + prefix.bytes().filter(|&b| b == b'\n').count(),
    ))
}

impl DeskState {
    fn audible_workspace_key(&self) -> &str {
        self.audition_source_key()
            .unwrap_or(&self.audio_backend.source.key)
    }

    pub(crate) fn audible_workspace_changed(&mut self) {
        if self.bounce_artifact_job_id().is_none() {
            self.cancel_bg_job_kind(&BgJobKind::Bounce);
        }
        if self
            .audio_backend
            .bounce
            .as_ref()
            .is_some_and(|bounce| bounce.selected_from_history)
        {
            self.bounce_mix_stale = true;
        } else {
            self.clear_active_bounce();
        }
        self.restore_freeze_cache();
    }

    pub(super) fn audio_sample_rate(&self) -> u32 {
        self.services.engine.as_ref().map_or_else(
            || match self.telemetry.sample_rate {
                0 => DEFAULT_SAMPLE_RATE,
                rate => rate,
            },
            EngineHandle::sample_rate,
        )
    }

    fn offline_mix(&self, topo: &SessionTopology, cut: Option<&FreezeCut>) -> OfflineMix {
        let mut mix = if let Some(cut) = cut {
            let mut strips = self.strips.clone();
            if let Some(strip) = strips.iter_mut().find(|strip| strip.id == cut.target.id()) {
                strip.mute = false;
            }
            compute_live_mix_state(topo, &strips)
        } else {
            compute_live_mix_state(topo, &self.strips)
        };
        let relevant = |node: &NodeId| cut.is_none_or(|cut| cut.upstream.contains(node));
        mix.overrides
            .retain(|node, value| relevant(node) && *value != LiveMixOverride::default());
        mix.muted_edges.retain(|(from, to)| {
            relevant(from) && (relevant(to) || cut.is_some_and(|cut| cut.node == *to))
        });
        let params = self
            .strips
            .iter()
            .flat_map(|strip| &strip.params)
            .filter_map(|p| {
                let device = topo
                    .devices
                    .iter()
                    .find(|device| device.path == p.node_path)?;
                if !relevant(&device.node_id) {
                    return None;
                }
                let default = device
                    .param_values
                    .iter()
                    .find_map(|&(idx, value)| (idx == p.param_idx).then_some(value))
                    .or_else(|| {
                        device.spec.params.iter().find_map(|param| {
                            (param.index == p.param_idx).then_some(param.default_value)
                        })
                    })?;
                (p.value != default).then_some(((device.node_id, p.param_idx), p.value))
            })
            .collect();
        let score_muted = topo
            .tracks
            .iter()
            .filter(|tr| {
                self.score_muted_tracks.contains(&tr.track_id)
                    && tr.instrument_node.as_ref().is_some_and(relevant)
            })
            .map(|tr| tr.track_id.clone())
            .collect();
        OfflineMix {
            live: mix,
            params,
            score_muted,
        }
    }
}

impl DeskState {
    pub(super) fn reset_audio_source(&mut self, source: PreparedAudioSource, switching: bool) {
        self.audio_backend.source = source;
        if switching {
            self.clear_active_bounce();
        } else if self.audio_backend.bounce.is_some() {
            self.bounce_mix_stale = true;
        }
        let active = self.active_bounce_record_id();
        let loading = self.loading_bounce_record_id();
        for record in &mut self.bounce_history {
            if record.target == self.document.compile_target_path
                && Some(record.id) != active
                && Some(record.id) != loading
            {
                record.status = BounceStatus::Stale;
            }
        }
        if switching {
            self.gates_report = None;
            self.transport.playback_source_mode = PlaybackSourceMode::Auto;
            self.dismiss_bounce_prompt();
        }
        self.gates_stale = !switching;
        self.refresh_provenance(Instant::now(), true);
        self.restore_freeze_cache();
    }

    pub(super) fn init_audio_source(&mut self, source: PreparedAudioSource) {
        self.audio_backend.bounce_cache_dir =
            muz_workspace::xdg_cache_dir().map(|dir| dir.join("bounces"));
        self.audio_backend.source = source;
        self.restore_freeze_cache();
    }

    #[cfg(test)]
    pub(crate) fn set_bounce_cache_dir_for_test(&mut self, dir: PathBuf) {
        self.audio_backend.bounce_cache_dir = Some(dir);
    }
}

#[cfg(test)]
mod tests;
