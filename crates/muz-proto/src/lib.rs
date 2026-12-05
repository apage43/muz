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

fn default_vocal_velocity() -> f32 {
    1.0
}

/// JSON-stdio request sent to external GPU vocal synthesis backends (`mz vocals`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalSynthRequest {
    pub request_digest: String,
    pub voice_id: String,
    pub sample_rate: u32,
    pub total_frames: u64,
    pub notes: Vec<VocalNoteSegment>,
    #[serde(default)]
    pub prompt_wav: Option<String>,
    #[serde(default)]
    pub prompt_text: Option<String>,
    #[serde(default)]
    pub control_mode: Option<String>,
    #[serde(default)]
    pub cfg: Option<f32>,
    #[serde(default)]
    pub steps: Option<u32>,
    #[serde(default)]
    pub seed: Option<u64>,
    #[serde(default)]
    pub phrase_gap_s: Option<f64>,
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
    #[serde(default = "default_vocal_velocity")]
    pub velocity: f32,
    #[serde(default)]
    pub lyric: String,
    #[serde(default)]
    pub slur: bool,
    #[serde(default)]
    pub scoop_cents: f32,
    #[serde(default)]
    pub fall_cents: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalSynthResponse {
    pub ok: bool,
    pub audio_path: Option<String>,
    pub error: Option<String>,
}

/// Fixed-layout shared-memory telemetry snapshot at `$XDG_RUNTIME_DIR/mz/telemetry.shm`.
/// The process running the audio engine (`mz desk`) publishes it while it runs; `mz-daemon`
/// publishes an idle frame when no engine owns the region. See `muz_workspace::shm`.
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

/// Version of the `DaemonRequest`/`DaemonResponse` wire protocol spoken over `daemon.sock`.
/// A client states it in `DaemonRequest::Hello`; a daemon speaking another version refuses.
pub const DAEMON_PROTOCOL_VERSION: u32 = 1;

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
    /// Binds `client_id` to the sending connection and checks the protocol version.
    /// The binding (and every lease it holds) ends when the connection closes.
    Hello { client_id: u64, protocol: u32 },
    ReleaseTransportLease { client_id: u64, lease_epoch: u64 },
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
    /// Answer to `Hello`: `lease_epoch` is the edit-lease epoch that fences commands, and
    /// `root` is the canonical project directory this daemon serves.
    Welcome {
        client_id: u64,
        protocol: u32,
        lease_epoch: u64,
        revision: u64,
        root: String,
    },
    TransportLeaseReleased,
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

    #[test]
    fn vocal_and_spine_serde_backwards_compatibility() {
        let legacy_vocal_json = r#"{
            "request_digest": "abc123",
            "voice_id": "alto",
            "sample_rate": 48000,
            "total_frames": 48000,
            "notes": [{
                "onset_s": 0.1,
                "release_s": 0.6,
                "pitch_midi": 64.0,
                "glide_from_midi": null,
                "glide_s": 0.0,
                "phones": ["AH1"],
                "vibrato_rate_hz": 5.5,
                "vibrato_depth_cents": 20.0,
                "vibrato_delay_s": 0.15
            }]
        }"#;
        let parsed: VocalSynthRequest = serde_json::from_str(legacy_vocal_json).unwrap();
        assert_eq!(parsed.prompt_wav, None);
        assert_eq!(parsed.control_mode, None);
        assert_eq!(parsed.notes[0].velocity, 1.0);
        assert_eq!(parsed.notes[0].lyric, "");
        assert!(!parsed.notes[0].slur);

        let legacy_patch_json = r#"{
            "name": "lead",
            "state_f32_slots": 2,
            "delay_line_slots": 0,
            "ops": ["NoteFreq", "SongBeats", "SongSeconds"],
            "out_left": 0,
            "out_right": 0
        }"#;
        let patch: muz_types::PatchProgram = serde_json::from_str(legacy_patch_json).unwrap();
        assert!(!patch.is_fx);
        assert_eq!(patch.oversample, 0);
        assert!(patch.feedback_edges.is_empty());
        assert!(patch.sample_zones.is_empty());

        let kit = muz_types::KitSpec {
            voices: vec![muz_types::KitVoiceSpec {
                name: "kick".into(),
                midi_note: 36,
                source: muz_types::KitVoiceSource::Patch(Box::new(patch.clone())),
                gain_db: 0.0,
                pan_bias: 0.0,
                choke_group: None,
            }],
        };
        let extra = muz_types::DeviceExtraSpec {
            kit: Some(kit),
            ..Default::default()
        };
        let roundtrip: muz_types::DeviceExtraSpec =
            serde_json::from_str(&serde_json::to_string(&extra).unwrap()).unwrap();
        assert_eq!(roundtrip, extra);

        let check_rule = muz_types::CheckRule::Monophonic {
            max_overlap_ticks: 1200,
        };
        let check_rt: muz_types::GateRule =
            serde_json::from_str(&serde_json::to_string(&check_rule).unwrap()).unwrap();
        assert_eq!(check_rt, check_rule);
    }
}
