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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    AcquireTransportLease { client_id: u64 },
    AcquireEditLease { client_id: u64 },
    ReleaseEditLease { client_id: u64, lease_epoch: u64 },
    CheckTarget { path: String },
    StageChange {
        fence: FencedCommand,
        change: ChangeRecord,
    },
    ApplyChange {
        fence: FencedCommand,
        change_ulid: String,
    },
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
    FenceOutcome(FenceVerdict),
    GateReport {
        revision: u64,
        metrics: Vec<GateMetric>,
    },
    InterchangeReport {
        issues: Vec<FidelityIssue>,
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
