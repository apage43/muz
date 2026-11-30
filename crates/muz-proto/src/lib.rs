//! Single typed protocol shared across in-process `mz` CLI execution,
//! `$XDG_RUNTIME_DIR/mz/daemon.sock`, `mz desk`, and `.muzdesk/` ULID event files.

use muz_types::{
    BoundaryPolicy, FencedCommand, FidelityIssue, GateMetric, OccurrencePath, ParamIdx, ScoreTick,
    SemanticHash, TickSpan,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SketchCoordinateSpace {
    Chromatic,
    ScaleDegree,
    ChordDegree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScoreOverrideMode {
    QuantizedScore,
    AssetMidiTake,
    AssetAudioTake,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamOverrideOp {
    pub node_path: String,
    pub param: ParamIdx,
    pub param_id: String,
    pub from_value: f32,
    pub to_value: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SketchNoteAtom {
    pub at: ScoreTick,
    pub dur: ScoreTick,
    pub coordinate: i16,
    pub accidental_semitones: i8,
    pub octave: i8,
    pub velocity: f32,
    pub origin_hash: Option<SemanticHash>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreOverrideOp {
    pub part_id: String,
    pub occurrence: OccurrencePath,
    pub span: TickSpan,
    pub space: SketchCoordinateSpace,
    pub mode: ScoreOverrideMode,
    pub boundary_policy: BoundaryPolicy,
    pub notes: Vec<SketchNoteAtom>,
    pub asset_rel_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ChangeMutation {
    Param(ParamOverrideOp),
    Score(ScoreOverrideOp),
}

/// Unified staged `Change` record persisted at `.muzdesk/changes/<ulid>.toml`.
/// Evaluated through the exact same compilation pipeline during live `mz desk`
/// audition, A/B offline renders, and CAS-guarded `mz apply`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub ulid: String,
    pub base_revision: u64,
    pub base_tree_digest: String,
    pub summary: String,
    pub mutations: Vec<ChangeMutation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NoteRecord {
    pub ulid: String,
    pub base_revision: u64,
    pub section: Option<String>,
    pub span: Option<TickSpan>,
    pub part_id: Option<String>,
    pub body: String,
    pub attached_changes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestCandidate {
    pub id: String,
    pub label: String,
    pub audio_path: Option<String>,
    pub recommended: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestRecord {
    pub ulid: String,
    pub base_revision: u64,
    pub prompt: String,
    pub candidates: Vec<RequestCandidate>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnswerRecord {
    pub ulid: String,
    pub request_ulid: String,
    pub chosen_candidate_id: Option<String>,
    pub comment: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum FenceError {
    #[error("command rejected: stale lease epoch (expected {active}, got {received})")]
    StaleLeaseEpoch { active: u64, received: u64 },
    #[error("command rejected: stale workspace revision (expected {current}, got {received})")]
    StaleRevision { current: u64, received: u64 },
    #[error("apply refused: active agent edit lease held by client {holder_client_id}")]
    ActiveAgentLease { holder_client_id: u64 },
    #[error("apply refused: target `.mz` tree modified since change base digest")]
    DirtySourceTreeMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FenceVerdict {
    Accepted,
    IdempotentDuplicateIgnored,
}

pub fn validate_fenced_command(
    cmd: FencedCommand,
    active_lease_epoch: u64,
    current_revision: u64,
    retired_ops: &[u64],
) -> Result<FenceVerdict, FenceError> {
    if retired_ops.contains(&cmd.op_id) {
        return Ok(FenceVerdict::IdempotentDuplicateIgnored);
    }
    if cmd.lease_epoch != active_lease_epoch {
        return Err(FenceError::StaleLeaseEpoch {
            active: active_lease_epoch,
            received: cmd.lease_epoch,
        });
    }
    if cmd.expected_revision != current_revision {
        return Err(FenceError::StaleRevision {
            current: current_revision,
            received: cmd.expected_revision,
        });
    }
    Ok(FenceVerdict::Accepted)
}

/// JSON-stdio request sent to external GPU vocal synthesis backends (`mz vocals`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalSynthRequest {
    pub request_digest: String,
    pub voice_id: String,
    pub sample_rate: u32,
    pub total_frames: u64,
    pub notes: Vec<VocalNoteSegment>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalNoteSegment {
    pub onset_s: f64,
    pub release_s: f64,
    pub pitch_midi: f64,
    pub glide_from_midi: Option<f64>,
    pub glide_s: f64,
    pub phones: Vec<String>,
    pub vibrato_rate_hz: f32,
    pub vibrato_depth_cents: f32,
    pub vibrato_delay_s: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalSynthResponse {
    pub ok: bool,
    pub audio_path: Option<String>,
    pub error: Option<String>,
}

/// Fixed-layout shared-memory telemetry snapshot published by `mz-daemon` for `mz desk`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShmTelemetrySnapshot {
    pub magic: u64,
    pub sequence: u64,
    pub playing: u32,
    pub sample_rate: u32,
    pub current_frame: u64,
    pub current_tick: i64,
    pub underrun_count: u64,
    pub cpu_load_permille: u32,
    pub active_strips: u32,
    pub strip_peak_l: [f32; 64],
    pub strip_peak_r: [f32; 64],
    pub master_peak_l: f32,
    pub master_peak_r: f32,
}

pub const SHM_TELEMETRY_MAGIC: u64 = 0x4D55_5A32_5445_4C4D; // "MUZ2TELM"

impl Default for ShmTelemetrySnapshot {
    fn default() -> Self {
        Self {
            magic: SHM_TELEMETRY_MAGIC,
            sequence: 0,
            playing: 0,
            sample_rate: 48_000,
            current_frame: 0,
            current_tick: 0,
            underrun_count: 0,
            cpu_load_permille: 0,
            active_strips: 0,
            strip_peak_l: [0.0; 64],
            strip_peak_r: [0.0; 64],
            master_peak_l: 0.0,
            master_peak_r: 0.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    AcquireTransportLease { client_id: u64 },
    AcquireEditLease { client_id: u64 },
    ReleaseEditLease { client_id: u64, lease_epoch: u64 },
    CheckTarget { path: String },
    RenderTarget {
        path: String,
        out_path: Option<String>,
        section: Option<String>,
        fresh: bool,
        preview: bool,
    },
    ScanPlugins { search_dirs: Vec<String> },
    StageChange {
        fence: FencedCommand,
        change: ChangeRecord,
    },
    ApplyChange {
        fence: FencedCommand,
        change_ulid: String,
    },
    RebaseChanges {
        fence: FencedCommand,
        new_tree_digest: String,
    },
    RecordNote { note: NoteRecord },
    RecordRequest { request: RequestRecord },
    RecordAnswer { answer: AnswerRecord },
    ListCollaborationRecords,
    RunGates {
        path: String,
        section: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DaemonResponse {
    Pong {
        revision: u64,
        lease_epoch: u64,
    },
    LeaseGranted {
        lease_epoch: u64,
        revision: u64,
    },
    LeaseReleased {
        revision: u64,
    },
    FenceOutcome(FenceVerdict),
    RenderCompleted {
        out_path: String,
        frames: u64,
        sample_rate: u32,
    },
    PluginScanCompleted {
        discovered_count: usize,
    },
    CollaborationSnapshot {
        notes: Vec<NoteRecord>,
        requests: Vec<RequestRecord>,
        answers: Vec<AnswerRecord>,
        changes: Vec<ChangeRecord>,
    },
    RebaseCompleted {
        rebased_ulids: Vec<String>,
        conflicted_ulids: Vec<String>,
    },
    GateReport {
        revision: u64,
        metrics: Vec<GateMetric>,
    },
    InterchangeReport {
        issues: Vec<FidelityIssue>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fenced_command_enforces_epoch_revision_and_idempotency() {
        let cmd = FencedCommand {
            client_id: 7,
            lease_epoch: 3,
            expected_revision: 12,
            op_id: 99,
        };
        assert_eq!(
            validate_fenced_command(cmd, 4, 12, &[]),
            Err(FenceError::StaleLeaseEpoch {
                active: 4,
                received: 3
            })
        );
        assert_eq!(
            validate_fenced_command(cmd, 4, 12, &[99]),
            Ok(FenceVerdict::IdempotentDuplicateIgnored)
        );
        assert_eq!(
            validate_fenced_command(cmd, 3, 12, &[]),
            Ok(FenceVerdict::Accepted)
        );
    }
}
