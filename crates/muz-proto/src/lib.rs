//! Single typed protocol shared across in-process `mz` CLI execution,
//! `$XDG_RUNTIME_DIR/mz/daemon.sock`, `mz desk`, and `.muzdesk/` ULID event files.

pub mod clap_preset;
pub mod live;
mod recording;
pub use recording::{CacheDecision, RecordingIdentity, RecordingReceipt, Resource};

use muz_types::{
    BoundaryPolicy, DiagCode, Diagnostic, FencedCommand, GateMetric, NodeId, OccurrencePath,
    ParamIdx, ScoreTick, SemanticHash, TickSpan,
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
    /// Unscoped records can only move the targeted control. Local overrides
    /// detach its reference. Linked edits pin the entire evaluated change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ParamScope>,
    pub node_path: String,
    pub param: ParamIdx,
    pub param_id: String,
    pub from_value: f32,
    pub to_value: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ParamScope {
    Local,
    Linked(Box<ParamImpact>),
}

/// One source edit and the controls it moves, ordered by path and parameter.
/// Downstream signals that pass through a control are not additional edits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamImpact {
    pub file: String,
    pub source: String,
    pub controls: Vec<ControlChange>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlChange {
    pub node_path: String,
    pub param_id: String,
    pub device_type: String,
    pub param: ParamIdx,
    pub from_value: f32,
    pub to_value: f32,
}

impl std::fmt::Display for ParamImpact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} · {}", self.file, self.source)?;
        for c in &self.controls {
            write!(
                f,
                "\n  {}.{}  {} → {}",
                c.node_path, c.param_id, c.from_value, c.to_value
            )?;
        }
        Ok(())
    }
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
    /// Digest of the `.mz` files the record's `target_file` piece loads, including
    /// transitive imports (every `.mz` file under the root when there is no target), as
    /// `CollaborationStore::base_digest` computes it. Apply is refused once it differs.
    pub base_tree_digest: String,
    pub summary: String,
    /// What the record was staged against, relative to the collaboration root (`/`-separated):
    /// an entry `.mz` file, or a directory compiled as one project (`.` for the root itself).
    /// Apply compiles it and resolves anchors only among the files it loads, so two pieces in
    /// one directory cannot collide. Score mutations are checked against exactly this compile
    /// (their `origin_hash`es come from it); parameter mutations of a file in a directory
    /// holding a `spine.mz` are checked against that whole directory, so the shared-bus guard
    /// sees every feeding track. `None` (older records) resolves anchors across every `.mz` file
    /// under the root and compiles the declaring file's piece.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    /// Bus ids whose controls this record may change even though more than one track feeds
    /// them. Apply refuses an edit to a shared bus that is not listed here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acknowledged_shared_buses: Vec<String>,
    // Kept last: TOML writes plain values before arrays of tables.
    pub mutations: Vec<ChangeMutation>,
}

impl ChangeRecord {
    /// Values the mixer must reconcile, including indirect consumers of
    /// a linked binding. Only the original mutation is ever written.
    pub fn affected_controls(&self) -> impl Iterator<Item = ParamOverrideOp> + '_ {
        self.mutations.iter().flat_map(|mutation| {
            let ChangeMutation::Param(op) = mutation else {
                return Vec::new();
            };
            match &op.scope {
                Some(ParamScope::Linked(impact)) => impact
                    .controls
                    .iter()
                    .map(|c| ParamOverrideOp {
                        scope: None,
                        node_path: c.node_path.clone(),
                        param: c.param,
                        param_id: c.param_id.clone(),
                        from_value: c.from_value,
                        to_value: c.to_value,
                    })
                    .collect(),
                _ => vec![op.clone()],
            }
        })
    }

    /// A record with no target file and no shared-bus acknowledgements.
    pub fn new(
        ulid: impl Into<String>,
        base_revision: u64,
        base_tree_digest: impl Into<String>,
        summary: impl Into<String>,
        mutations: Vec<ChangeMutation>,
    ) -> Self {
        Self {
            ulid: ulid.into(),
            base_revision,
            base_tree_digest: base_tree_digest.into(),
            summary: summary.into(),
            mutations,
            target_file: None,
            acknowledged_shared_buses: Vec::new(),
        }
    }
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
    /// Hide endorsements while the listener chooses a preference.
    #[serde(default)]
    pub blind: bool,
    pub ulid: String,
    pub base_revision: u64,
    pub prompt: String,
    pub candidates: Vec<RequestCandidate>,
}

impl RequestRecord {
    /// Historical requests can contain conflicting flags. Preserve the
    /// record verbatim and show an endorsement only when unambiguous.
    pub fn visible_recommendation(&self) -> Option<&str> {
        if self.blind {
            return None;
        }
        let mut flagged = self.candidates.iter().filter(|c| c.recommended);
        let first = flagged.next()?;
        flagged.next().is_none().then_some(first.id.as_str())
    }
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
    /// Files the voice declares its audio depends on (`depends`). Cache keys
    /// hold their content instead of these paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalNoteSegment {
    /// Local provenance only. A different written occurrence of the same
    /// phrase can reuse the take and its phrase-relative alignment.
    #[serde(skip)]
    pub tone_id: Option<u64>,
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
    /// Which performance of the same words and notes this is. Phrases that
    /// differ only in it are synthesized and cached separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub take: Option<u32>,
}

/// Model input after word joining, melisma coda placement and onset adjustment.
/// The zero-based note and syllable indices are local to this phrase. Times
/// include the leading padding. No prompt text or machine paths travel here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocalAlignment {
    pub model_sha256: Option<String>,
    pub prompt_sha256: Option<String>,
    pub control: SingingControl,
    pub fallback: Option<ControlFallback>,
    pub notes: Vec<AlignedVocalNote>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SingingControl {
    Score,
    Melody,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlFallback {
    UnknownControl,
    ScoreUnsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneSelection {
    G2p,
    Override,
    Slur,
}

impl VocalNoteSegment {
    /// Intervening slurs still belong to the preceding lyric.
    pub fn continues_word(&self, previous: &[impl std::borrow::Borrow<Self>]) -> bool {
        self.slur
            || previous
                .iter()
                .rev()
                .map(std::borrow::Borrow::borrow)
                .find(|n| !n.slur)
                .is_some_and(|n| n.lyric.trim_end().ends_with('-'))
    }

    /// Dictionary vowels carry stress too. Only a digit in the written
    /// syllable asks the worker to use the scored pronunciation.
    pub fn has_written_stress(&self) -> bool {
        self.lyric.contains(['0', '1', '2'])
    }
}

impl VocalSynthRequest {
    /// Select pronunciation by whole word for a time-ordered phrase. G2P
    /// cannot reconstruct a word from isolated hyphenated fragments. Include
    /// slurs because the performance layer has already moved their codas.
    pub fn note_selections(&self) -> impl Iterator<Item = (&VocalNoteSegment, PhoneSelection)> {
        let mut rest = self.notes.as_slice();
        std::iter::from_fn(move || {
            rest.first()?;
            let end = (1..rest.len())
                .find(|&i| !rest[i].continues_word(&rest[..i]))
                .unwrap_or(rest.len());
            let (word, remaining) = rest.split_at(end);
            rest = remaining;
            Some(word)
        })
        .flat_map(|word| {
            let scored = word.iter().any(VocalNoteSegment::has_written_stress);
            word.iter().map(move |note| {
                let selection = if !note.phones.is_empty()
                    && (scored || (!note.slur && note.lyric.trim().is_empty()))
                {
                    PhoneSelection::Override
                } else if note.slur {
                    PhoneSelection::Slur
                } else {
                    PhoneSelection::G2p
                };
                (note, selection)
            })
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlignedVocalNote {
    pub note: usize,
    pub start_us: u64,
    pub end_us: u64,
    pub phones: Vec<String>,
    /// One owner per phone. A slur can carry a syllable across notes.
    pub syllables: Vec<usize>,
    pub selection: PhoneSelection,
    pub default_vowel: bool,
}

impl VocalAlignment {
    /// Validate correspondence and the only text fields before admitting
    /// worker data to caches or user-facing reports.
    pub fn matches(&self, request: &VocalSynthRequest) -> bool {
        let valid_hash = |s: &String| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if !self.model_sha256.as_ref().is_none_or(valid_hash)
            || !self.prompt_sha256.as_ref().is_none_or(valid_hash)
            || self.notes.len() != request.notes.len()
        {
            return false;
        }
        let mut previous = None;
        let mut end = 0;
        for (i, (row, (segment, expected))) in
            self.notes.iter().zip(request.note_selections()).enumerate()
        {
            if row.note != i
                || row.selection != expected
                || row.start_us < end
                || row.start_us >= row.end_us
                || row.phones.is_empty()
                || row.phones.len() != row.syllables.len()
                || row.phones.iter().any(|p| {
                    p.is_empty()
                        || p.len() > 8
                        || !p
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || matches!(b, b'0'..=b'2'))
                })
            {
                return false;
            }
            end = row.end_us;
            let first = previous.map_or(0usize, |last| last + usize::from(!segment.slur));
            if row.syllables[0] != first
                || row
                    .syllables
                    .windows(2)
                    .any(|p| p[1] < p[0] || p[1] - p[0] > 1)
            {
                return false;
            }
            previous = row.syllables.last().copied();
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VocalSynthResponse {
    /// Optional for protocol 3 backends. Keys are phrase content digests.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alignments: std::collections::BTreeMap<String, VocalAlignment>,
    pub ok: bool,
    pub audio_path: Option<String>,
    pub error: Option<String>,
}

/// Fixed-layout shared-memory telemetry snapshot at `$XDG_RUNTIME_DIR/mz/telemetry.shm`.
/// The live engine worker publishes it while it runs; `mz-daemon`
/// publishes an idle frame when no engine owns the region. See `muz_workspace::shm`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShmTelemetrySnapshot {
    pub magic: u64,
    pub sequence: u64,
    /// Live worker lifetime. Zero for unowned frames and offline jobs.
    pub generation: u64,
    pub playing: u32,
    pub sample_rate: u32,
    pub current_frame: u64,
    pub current_tick: i64,
    /// Output periods with any shortfall, since sink startup.
    pub underrun_count: u64,
    /// Frames replaced with silence in those periods.
    pub missing_frames: u64,
    /// The last block's render time as a share of its duration.
    pub cpu_load_permille: u32,
    /// The highest `cpu_load_permille` of the last couple of seconds: a single block that
    /// took too long, which the last block's load hides almost at once.
    pub peak_load_permille: u32,
    /// Live seek checkpoints given up because the output ring could not cover their save.
    pub skipped_checkpoints: u32,
    pub active_strips: u32,
    #[serde(with = "meter_peaks")]
    pub strip_peak_l: [f32; 64],
    #[serde(with = "meter_peaks")]
    pub strip_peak_r: [f32; 64],
    pub master_peak_l: f32,
    pub master_peak_r: f32,
}

pub const SHM_TELEMETRY_MAGIC: u64 = 0x4D55_5A32_5445_4C33; // "MUZ2TEL3"

// Serde derives only cover arrays through length 32. A worker without
// the shared region can send its meter inline on the control channel.
mod meter_peaks {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(values: &[f32; 64], serializer: S) -> Result<S::Ok, S::Error> {
        values.as_slice().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[f32; 64], D::Error> {
        Vec::<f32>::deserialize(deserializer)?
            .try_into()
            .map_err(|_| serde::de::Error::custom("expected 64 strip peaks"))
    }
}

impl Default for ShmTelemetrySnapshot {
    fn default() -> Self {
        Self {
            magic: SHM_TELEMETRY_MAGIC,
            sequence: 0,
            generation: 0,
            playing: 0,
            sample_rate: 48_000,
            current_frame: 0,
            current_tick: 0,
            underrun_count: 0,
            missing_frames: 0,
            cpu_load_permille: 0,
            peak_load_permille: 0,
            skipped_checkpoints: 0,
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
pub const DAEMON_PROTOCOL_VERSION: u32 = 8;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    AcquireTransportLease {
        client_id: u64,
    },
    /// Consume the lease owner's connection as the dedicated live control channel.
    /// No pipelining. The client waits for LiveStarted before sending worker bytes.
    LaunchLive {
        client_id: u64,
        lease_epoch: u64,
    },
    AcquireEditLease {
        client_id: u64,
    },
    ReleaseEditLease {
        client_id: u64,
        lease_epoch: u64,
    },
    CheckTarget {
        path: String,
    },
    RenderTarget {
        path: String,
        out_path: Option<String>,
        section: Option<String>,
        /// Skip stem reads. Cached vocal phrases still play.
        fresh: bool,
        preview: bool,
    },
    ScanPlugins {
        search_dirs: Vec<String>,
    },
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
    RecordNote {
        note: NoteRecord,
    },
    RecordRequest {
        request: RequestRecord,
    },
    RecordAnswer {
        answer: AnswerRecord,
    },
    ListCollaborationRecords,
    RunGates {
        path: String,
        section: Option<String>,
    },
    /// Binds `client_id` to the sending connection and checks the protocol version.
    /// The binding (and every lease it holds) ends when the connection closes.
    Hello {
        client_id: u64,
        protocol: u32,
        /// Who the client is (`mz desk (pid 4242)`), shown to clients its leases refuse.
        #[serde(default)]
        label: Option<String>,
    },
    ReleaseTransportLease {
        client_id: u64,
        lease_epoch: u64,
    },
    /// One offline render through the shared pipeline, run in a supervised worker.
    Render(RenderJob),
    /// Loads an external plugin (alias or path) in a supervised worker and lists its
    /// parameters.
    InspectPlugin {
        reference: String,
        context: JobContext,
    },
    /// Compiles a piece through the daemon's long-lived compile session for it, so a
    /// recompile after an edit reuses every result the edit did not touch. Runs in the daemon
    /// itself (compiling loads no plugins), not in a worker.
    Compile {
        /// The `.mz` file or piece directory (relative paths are relative to `context.cwd`).
        path: String,
        context: JobContext,
    },
    /// What the daemon is doing: its process, connected clients and running jobs.
    Status,
    /// Stops the daemon. Refused with `daemon.busy` while jobs run, unless `force`, which
    /// cancels them (their clients get `worker.cancelled`).
    Shutdown {
        force: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DaemonResponse {
    LiveStarted(live::Epoch),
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
        #[serde(with = "job_metrics")]
        metrics: Vec<GateMetric>,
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
        /// The daemon's process id.
        pid: u32,
        lease_epoch: u64,
        revision: u64,
        root: String,
    },
    TransportLeaseReleased,
    Rendered(RenderedCaptures),
    RenderFailed(RenderFailure),
    PluginInspected(PluginInspection),
    Compiled(CompileOutcome),
    Status(DaemonStatus),
    /// Answer to `Shutdown`: the daemon stops accepting and exits once its jobs end.
    ShuttingDown {
        pid: u32,
    },
}

/// Answer to `DaemonRequest::Status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub protocol: u32,
    /// The canonical project directory the daemon serves.
    pub root: String,
    /// The label of each connected client that gave one in `Hello` (`mz desk (pid 4242)`).
    pub clients: Vec<String>,
    /// Worker jobs and compiles running now.
    pub jobs: u32,
}

/// Working directory and render-relevant environment of the client that asked for a worker
/// job. The worker runs the job with them, so it produces what the same command produces in
/// the client's own process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobContext {
    pub cwd: String,
    /// `(name, value)` of each forwarded variable the client has set. Forwarded variables the
    /// client lacks are removed from the worker's environment.
    pub env: Vec<(String, String)>,
}

/// Which tracks, buses or nodes a render job returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobSelection {
    None,
    All,
    Only(Vec<String>),
}

/// Which part of the piece a render job prepares and plays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobOnly {
    Everything,
    /// The mix of these tracks.
    Tracks(Vec<String>),
    /// What the job's stems, buses and nodes need.
    Captures,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobScope {
    Full,
    Section {
        id: String,
        preview: bool,
    },
    Span {
        start_frame: u64,
        end_frame: u64,
        preview: bool,
    },
}

/// A cache location: the default under `$XDG_CACHE_HOME/mz/`, a directory, or none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobCache {
    Default,
    Dir(String),
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobVocalFallback {
    Error,
    AllowBuiltin,
    ForceBuiltin,
}

/// Acoustic jobs return measured rows in place of PCM.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum JobAnalysis {
    Report {
        references: std::collections::BTreeMap<String, std::path::PathBuf>,
    },
    Desk,
}

/// Preserve the exact measured bits, including undefined values for
/// silence, across JSON transports that cannot represent NaN.
mod job_metrics {
    use super::*;
    #[derive(Serialize, Deserialize)]
    struct JobMetric {
        row: GateMetric,
        bits: u64,
    }
    pub fn serialize<S: serde::Serializer>(
        rows: &[GateMetric],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(rows.iter().cloned().map(|mut row| {
            let bits = std::mem::take(&mut row.value).to_bits();
            JobMetric { row, bits }
        }))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<GateMetric>, D::Error> {
        Ok(Vec::<JobMetric>::deserialize(deserializer)?
            .into_iter()
            .map(|m| GateMetric {
                value: f64::from_bits(m.bits),
                ..m.row
            })
            .collect())
    }
}

#[test]
fn acoustic_wire_preserves_undefined_and_finite_measurements() {
    let values = [f64::NAN, f64::NEG_INFINITY, 0.1, -0.0];
    let rows = values
        .map(|v| GateMetric::new("telemetry.lufs", "master", v, muz_types::GateSeverity::Info));
    let bytes = serde_json::to_vec(&RenderedResult::Metrics(rows.into())).unwrap();
    let RenderedResult::Metrics(decoded) = serde_json::from_slice(&bytes).unwrap() else {
        panic!()
    };
    assert_eq!(
        decoded
            .iter()
            .map(|m| m.value.to_bits())
            .collect::<Vec<_>>(),
        values.map(f64::to_bits)
    );
}

/// One render request of the shared pipeline (`muz-render`), as `mz render`, `mz stems` and
/// `mz check --audio` make it in-process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderJob {
    pub receipt: bool,
    pub overrides: std::collections::BTreeMap<String, String>,
    pub analysis: Option<JobAnalysis>,
    /// The `.mz` file as the client named it (relative paths are relative to `context.cwd`).
    pub path: String,
    /// Digest of the sources the client compiled. The worker refuses to render others.
    pub source_digest: String,
    /// Tail in seconds, replacing the piece's `tail` declaration.
    pub tail_s: Option<f64>,
    pub vocal_fresh: bool,
    pub vocal_preview: bool,
    pub vocal_fallback: JobVocalFallback,
    pub scope: JobScope,
    pub only: JobOnly,
    pub stems: JobSelection,
    pub buses: JobSelection,
    pub nodes: Vec<NodeId>,
    pub checkpoints: JobCache,
    pub fresh_stem_cache: bool,
    pub stem_cache: JobCache,
    /// Absolute directory the worker writes the captured audio into.
    pub capture_dir: String,
    pub context: JobContext,
    /// Sample rate of the render (the desk renders at its output device's rate).
    #[serde(default = "default_job_sample_rate")]
    pub sample_rate: u32,
}

fn default_job_sample_rate() -> u32 {
    48_000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobExactness {
    Exact { from_checkpoint: Option<u64> },
    Preview { from_frame: u64 },
}

/// A render warning, optionally anchored to a written device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobWarning {
    pub code: DiagCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<(String, muz_types::ByteSpan)>,
}

impl JobWarning {
    pub fn to_diagnostic(&self) -> muz_types::Diagnostic {
        let mut d = muz_types::Diagnostic::unplaced(self.code, self.message.clone());
        if let Some((file, span)) = &self.source {
            d.file.clone_from(file);
            d.span = *span;
        }
        d
    }
}

/// Acoustic checks send the rows only. Other renders send the master path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RenderedResult {
    Metrics(#[serde(with = "job_metrics")] Vec<GateMetric>),
    Master(String),
}

/// What a render job produced. Any audio is in files inside the job's `capture_dir`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderedCaptures {
    pub receipt: Option<Box<RecordingReceipt>>,
    pub result: RenderedResult,
    pub section: Option<String>,
    pub start_frame: u64,
    pub end_frame: u64,
    pub tail_frames: u64,
    pub exactness: JobExactness,
    pub checkpoints_written: u64,
    /// Prepare warnings, then render warnings, in the order the pipeline raised them.
    pub warnings: Vec<JobWarning>,
    /// The events each hosted plugin lost.
    pub lost_events: std::collections::BTreeMap<NodeId, u64>,

    pub stems: Vec<(String, String)>,
    pub buses: Vec<(String, String)>,
    pub nodes: Vec<(NodeId, String)>,
}

/// A render job the pipeline refused.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderFailure {
    /// The render error's code.
    pub code: DiagCode,
    pub message: String,
    /// Warnings raised before the failure.
    pub warnings: Vec<JobWarning>,
    /// The `render.non_finite` failed-check row, without a section, when the audio went
    /// non-finite.
    pub failed_check: Option<GateMetric>,
    /// Source diagnostics of the failure (a refused patch program).
    pub diagnostics: Vec<Diagnostic>,
}

/// One parameter of an external plugin, as `mz devices inspect` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginParamInfo {
    pub id: u32,
    pub name: String,
    pub module: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub is_stepped: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginInspection {
    pub path: String,
    /// `Clap` or `Vst3`.
    pub format: String,
    pub plugin_id: Option<String>,
    pub params: Vec<PluginParamInfo>,
}

/// What the daemon's compile session recomputed for one `Compile`; anything not listed was
/// taken from its memo.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecompileSummary {
    /// Files whose text changed since the session's previous compile (all on the first).
    pub reparsed_files: Vec<String>,
    /// `<file>: <kind> <name>` of each declaration whose analysis was recomputed.
    pub analysis_recomputed: Vec<String>,
    /// `<file>: <patch>` of each patch lowered afresh.
    pub patches_recomputed: Vec<String>,
    /// `<file>: <part> in <place>` of each part body lowered afresh.
    pub part_bodies_recomputed: Vec<String>,
    /// Files the previous compile loaded and this one did not.
    pub dropped_files: Vec<String>,
}

impl RecompileSummary {
    /// True when nothing was analysed or lowered afresh (files may have been read again).
    pub fn recomputed_nothing(&self) -> bool {
        self.analysis_recomputed.is_empty()
            && self.patches_recomputed.is_empty()
            && self.part_bodies_recomputed.is_empty()
    }
}

/// The answer to `Compile`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompileOutcome {
    /// The canonical path the session compiled.
    pub target: String,
    /// Whether the piece compiled.
    pub ok: bool,
    /// The errors when it did not compile, its warnings when it did.
    pub diagnostics: Vec<Diagnostic>,
    /// Digest of the compiled sources (the one a `RenderJob` carries), when it compiled.
    pub source_digest: Option<String>,
    pub recompiled: RecompileSummary,
}

#[cfg(test)]
#[allow(non_snake_case)]
mod D_store_lens_proto {
    use super::*;

    #[test]
    fn change_records_round_trip_through_toml_with_and_without_target() {
        let mut record = ChangeRecord::new(
            "01J00000000000000000000001",
            3,
            "abc",
            "raise",
            vec![ChangeMutation::Param(ParamOverrideOp {
                scope: None,
                node_path: "pad_trk".into(),
                param: ParamIdx(0),
                param_id: "gain_db".into(),
                from_value: -3.0,
                to_value: -4.5,
            })],
        );
        let legacy = toml::to_string(&record).unwrap();
        assert!(!legacy.contains("target_file"), "{legacy}");
        assert_eq!(toml::from_str::<ChangeRecord>(&legacy).unwrap(), record);
        record.target_file = Some("pieces/a.mz".into());
        record.acknowledged_shared_buses = vec!["band_bus".into()];
        let text = toml::to_string(&record).unwrap();
        assert_eq!(toml::from_str::<ChangeRecord>(&text).unwrap(), record);
    }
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
