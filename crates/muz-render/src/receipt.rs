//! Recording provenance is collected off the processing thread, on request.
use crate::{Checkpoints, Exactness, PreparedRender, RenderOutput, RenderRequest, RenderScope};
use muz_graph::identity::{AUDIO_BUILD_ID, DSP_ID, audio_digest};
use muz_proto::{CacheDecision, JobExactness, RecordingIdentity, RecordingReceipt, Resource};
use muz_score::{SourceRole, SourceSnapshot};
use muz_types::{FormSpine, NodeId};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(&mut s, "{b:02x}").unwrap();
        s
    })
}

/// Use project-relative names and content for portable review evidence.
/// A resolved library outside the project retains its leaf name and hash.
pub fn recording_identity(snapshot: &SourceSnapshot, spine: &FormSpine) -> RecordingIdentity {
    let mut source = Vec::new();
    let mut imports = Vec::new();
    for file in &snapshot.membership.files {
        let path = file
            .path
            .strip_prefix(&snapshot.root_dir)
            .unwrap_or_else(|_| file.path.file_name().map(Path::new).unwrap_or(&file.path));
        let content = snapshot
            .files
            .get(&file.path)
            .map(|s| format!("{:x}", Sha256::digest(s.as_bytes())));
        let row = (path.as_os_str().as_encoded_bytes(), content);
        match file.role {
            SourceRole::Import
            | SourceRole::Library
            | SourceRole::EmbeddedLibrary
            | SourceRole::ExternalSpine => imports.push(row),
            _ => source.push(row),
        }
    }
    source.sort();
    imports.sort();
    RecordingIdentity {
        source_sha256: hex(&audio_digest("recording-source", &source)),
        imports_sha256: hex(&audio_digest("recording-imports", &imports)),
        timeline_sha256: hex(&audio_digest("recording-timeline", spine)),
        audio_build: AUDIO_BUILD_ID.into(),
        dsp: DSP_ID.into(),
    }
}

pub(crate) fn hash_frames(hash: &mut Sha256, left: &[f32], right: &[f32]) {
    for (&l, &r) in left.iter().zip(right) {
        hash.update(l.to_le_bytes());
        hash.update(r.to_le_bytes());
    }
}

impl PreparedRender {
    fn resources(&self) -> Vec<Resource> {
        let mut rows = Vec::new();
        for dev in &self.topology.devices {
            let device = muz_score::resolve_device_paths(dev, &self.source.root_dir);
            for file in muz_kernels::device_asset_files(&device) {
                rows.push(Resource {
                    device: dev.path.clone(),
                    kind: dev.spec.type_id.clone(),
                    name: file
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    fingerprint: file_sha256(&file).ok(),
                });
            }
            if let Some(&digest) = self.resource_ids.get(&dev.node_id) {
                rows.push(Resource {
                    device: dev.path.clone(),
                    kind: if dev.is_external_plugin() {
                        "plugin_and_state"
                    } else {
                        "vocal_audio"
                    }
                    .into(),
                    name: dev
                        .plugin_bundle_id
                        .clone()
                        .unwrap_or_else(|| dev.spec.type_id.clone()),
                    fingerprint: Some(format!("{digest:016x}")),
                });
            }
        }
        rows
    }

    pub(crate) fn receipt(
        &self,
        request: &RenderRequest,
        output: &RenderOutput,
        decisions: BTreeMap<NodeId, CacheDecision>,
        pcm_sha256: String,
        requested_prefix: Option<u64>,
    ) -> RecordingReceipt {
        let exactness = match output.exactness {
            Exactness::Exact { from_checkpoint } => JobExactness::Exact { from_checkpoint },
            Exactness::Preview { from_frame } => JobExactness::Preview { from_frame },
        };
        let checkpoint = match (&request.scope, &request.checkpoints, exactness) {
            (RenderScope::Full, _, _) => "full_render",
            (_, _, JobExactness::Preview { .. }) => "preview",
            (_, Checkpoints::Off, _) => "disabled",
            (
                _,
                _,
                JobExactness::Exact {
                    from_checkpoint: Some(_),
                },
            ) => "restored",
            _ if output
                .warnings
                .iter()
                .any(|w| w.code() == muz_types::DiagCode::W0366) =>
            {
                "fallback"
            }
            _ => "no_matching_prefix",
        };
        let mut cache = self.vocal_cache.clone();
        for (node, decision) in decisions {
            cache.insert(self.node_path(node), decision);
        }
        let realized: BTreeMap<_, _> = self
            .topology
            .devices
            .iter()
            .map(|dev| (&dev.path, self.schedule.node_event_digest(dev.node_id)))
            .collect();
        RecordingReceipt {
            version: 1,
            identity: recording_identity(&self.source, &self.topology.spine),
            sample_rate: self.sample_rate,
            block_frames: self.executor.block_frames() as u64,
            start_frame: output.start_frame,
            end_frame: output.end_frame,
            tail_frames: output.tail_frames,
            exactness,
            checkpoints_written: output.checkpoints_written as u64,
            checkpoint: checkpoint.into(),
            requested_prefix: requested_prefix.map(|key| format!("{key:016x}")),
            realization_sha256: hex(&audio_digest("recording-performance", &realized)),
            resources: self.resources(),
            cache,
            overrides: request.overrides.clone(),
            warnings: self
                .warnings
                .iter()
                .chain(&output.warnings)
                .map(|w| format!("{} {}", w.code(), w))
                .collect(),
            pcm_sha256,
            file_sha256: None,
        }
    }
}
