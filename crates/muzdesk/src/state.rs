//! Live studio session state for `mz desk`: real `CompiledWorkspace`,
//! `DeskAudioEngine`, 60fps `LiveBindings`, clean single-dock/single-rail shell,
//! grouped lanes, truthful `SketchRoll` with draft preservation, per-node CPU &
//! track Freeze, background Render & Play, piece-first Source tree, and honest
//! A/B/X + `.muzdesk/{notes,requests,answers,changes}` CAS workflow.

mod audio;
use crate::audio_cache::CachedAudio;
pub(crate) use audio::OfflineMix;
pub use audio::{
    ActiveSourceLocation, BounceRecord, BounceScope, BounceStatus, DeskGateMetric, DeskGatesReport,
    FreezeRejectReason, FreezeTarget, FrozenStrip, PlaybackSourceMode, ScoreSpan,
};
use audio::{AudioBackend, BounceJobOutput, FreezeCut, FreezeJobOutput, PreparedAudioSource};

use crate::audition::{AuditionKey, ChangeEvaluation, LiveAudition, evaluate_changes};
use crate::clock::LiveBindings;
use crate::collab::{CollabScanner, CollabSnapshot, CollabStoreError, load_collab_snapshot};
use crate::daemon_link::{
    DaemonLink, DaemonLinkConfig, SharedCompileSession, TelemetryRegion, daemon_render,
    new_compile_session, restart_daemon_link, unattached_text,
};
use crate::desk_worker::{
    ControlKey, DeskCommand, DeskMessage, DeskReply, DeskWorker, DeskWorkerCore, RefreshCause,
    SourceStamp, SourceValues,
};
use crate::engine::{
    DEFAULT_SAMPLE_RATE, EngineCmd, EngineHandle, SeekMode, SwapMode, compile_concrete_target,
    compile_embedded_centrifuge, ensure_renderable_topology, first_sounding_tick,
    render_workspace_span_monitored, span_clip_request, synthesize_workspace_vocals_offline,
};
use crate::library::{
    DeskConfig, LibraryIndex, LibraryQuery, LibraryState, ResolvedLaunch, env_library_var,
};
use crate::midi_input::{MidiInputEvent, MidiInputLink};
use crate::mix::{compute_live_mix_state, format_param_value, norm_to_param, param_to_norm};
use crate::noodle::NoodleBuffer;
use crate::player::BounceClip;
use crate::rt_sched::RealtimeScheduling;
use crate::theme;
use crate::vocals::{DeskVocals, extract_vocals};
use crate::watcher::{LibraryWatcher, WatchEvent, WorkspaceWatcher};
use muz_kb::{KeyboardEvent, KeyboardState, MidiInputOptions, MidiInputRouter, MidiRoute};
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp, RequestRecord,
    ShmTelemetrySnapshot, SketchCoordinateSpace,
};
use muz_score::{
    CompiledWorkspace, ExpressCurve, PerformModifier, ScoreEvent, ScoreGesture, resolve_pitch,
};
use muz_sketch::{GridDivision, SketchNote, SketchRoll};
use muz_types::{
    AutomationSegment, BoundaryPolicy, BusBinding, CANONICAL_PPQ, DeviceInstanceSpec, Diagnostic,
    LensKind, Meter, NodeId, OccurrencePath, ParamIdx, ParamScale, RenderHorizon, ScoreTick,
    Seconds, SectionSpine, SessionTopology, TempoCurve, TickSpan, TrackBinding,
};
use muz_workspace::generate_ulid;
use rune::{TextEdit, Tx, Waker};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Launch configuration for `mz desk` (interactive, `--check-render`, or `--check-engine`).
#[derive(Clone, Debug)]
pub struct DeskLaunchOptions {
    pub project_path: Option<String>,
    pub check_render_out: Option<String>,
    pub scene: Option<String>,
    pub check_engine: bool,
    pub silent: bool,
    pub viewport: (u32, u32),
    pub scale: f32,
    /// Hardware MIDI input for the keyboard path. Off unless set; refused in silent,
    /// check-render and check-engine runs.
    pub midi_input: Option<MidiInputOptions>,
    /// An interactive desk attaches to the project's `mz-daemon`, starting one when none
    /// runs; `false` (`--no-daemon`) keeps plugin renders in the desk process.
    pub daemon: bool,
}

impl Default for DeskLaunchOptions {
    fn default() -> Self {
        Self {
            project_path: None,
            check_render_out: None,
            scene: None,
            check_engine: false,
            silent: false,
            viewport: (1680, 980),
            scale: 1.0,
            midi_input: None,
            daemon: true,
        }
    }
}

impl DeskLaunchOptions {
    pub fn check_render(out_path: impl Into<String>, width: u32, height: u32) -> Self {
        Self {
            project_path: None,
            check_render_out: Some(out_path.into()),
            scene: None,
            check_engine: false,
            silent: true,
            viewport: (width, height),
            scale: 1.0,
            midi_input: None,
            daemon: true,
        }
    }

    pub fn check_engine(project_path: Option<String>) -> Self {
        Self {
            project_path,
            check_render_out: None,
            scene: None,
            check_engine: true,
            silent: true,
            viewport: (1680, 980),
            scale: 1.0,
            midi_input: None,
            daemon: true,
        }
    }

    pub fn with_project(mut self, path: impl Into<String>) -> Self {
        self.project_path = Some(path.into());
        self
    }

    pub fn with_scene(mut self, scene: impl Into<String>) -> Self {
        self.scene = Some(scene.into());
        self
    }

    pub fn with_viewport(mut self, width: u32, height: u32) -> Self {
        self.viewport = (width, height);
        self
    }

    pub fn with_midi_input(mut self, midi: MidiInputOptions) -> Self {
        self.midi_input = Some(midi);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbxSide {
    A,
    B,
    X,
}

impl AbxSide {
    pub const fn label(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::X => "X",
        }
    }
}

/// Source of the hidden X assignment. Its state is never displayed, logged or serialised.
#[derive(Clone)]
struct TrialRng(u64);

impl std::fmt::Debug for TrialRng {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrialRng(..)")
    }
}

impl TrialRng {
    /// Seed from process entropy (the standard library's per-process random hasher keys),
    /// the wall clock and a per-process counter, so no two sessions share a sequence.
    fn from_entropy() -> Self {
        use std::hash::{BuildHasher, Hasher};
        static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        hasher.write_u64(DRAWS.fetch_add(1, Ordering::Relaxed));
        Self(hasher.finish())
    }

    /// SplitMix64 step; the top bit decides one trial.
    fn next_bool(&mut self) -> bool {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) >> 63 == 1
    }
}

/// Blind A/B/X listening comparator state (honest LUFS & missing-file handling).
#[derive(Clone)]
pub struct AbxState {
    pub active: AbxSide,
    /// Which clip X plays in the current trial. Redrawn by [`AbxState::begin_trial`];
    /// shown (by [`AbxState::status_text`] and `Debug`) only while `revealed`.
    pub(crate) hidden_x_is_b: bool,
    pub revealed: bool,
    pub compare_active: bool,
    pub clips_loaded: bool,
    pub rendering: bool,
    pub label_a: String,
    pub label_b: String,
    /// `None` until actually measured via BS.1770 (never faked as `-14.0`).
    pub lufs_a: Option<f32>,
    pub lufs_b: Option<f32>,
    pub disabled_reason: Option<String>,
    pub active_request_ulid: Option<String>,
    trial_rng: TrialRng,
}

impl Default for AbxState {
    fn default() -> Self {
        Self::with_rng(TrialRng::from_entropy())
    }
}

impl std::fmt::Debug for AbxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let x_is_b: &dyn std::fmt::Debug = if self.revealed {
            &self.hidden_x_is_b
        } else {
            &"(hidden)"
        };
        f.debug_struct("AbxState")
            .field("active", &self.active)
            .field("hidden_x_is_b", x_is_b)
            .field("revealed", &self.revealed)
            .field("compare_active", &self.compare_active)
            .field("clips_loaded", &self.clips_loaded)
            .field("rendering", &self.rendering)
            .field("label_a", &self.label_a)
            .field("label_b", &self.label_b)
            .field("lufs_a", &self.lufs_a)
            .field("lufs_b", &self.lufs_b)
            .field("disabled_reason", &self.disabled_reason)
            .field("active_request_ulid", &self.active_request_ulid)
            .field("trial_rng", &self.trial_rng)
            .finish()
    }
}

impl AbxState {
    /// Comparator whose trial sequence is fixed by `seed` (headless scenes and tests).
    pub fn with_trial_seed(seed: u64) -> Self {
        Self::with_rng(TrialRng(seed))
    }

    fn with_rng(mut trial_rng: TrialRng) -> Self {
        Self {
            active: AbxSide::A,
            hidden_x_is_b: trial_rng.next_bool(),
            revealed: false,
            compare_active: false,
            clips_loaded: false,
            rendering: false,
            label_a: "Candidate A".into(),
            label_b: "Candidate B".into(),
            lufs_a: None,
            lufs_b: None,
            disabled_reason: None,
            active_request_ulid: None,
            trial_rng,
        }
    }

    /// Restart the trial sequence from `seed` (headless scenes need a repeatable picture).
    pub fn reseed_trials(&mut self, seed: u64) {
        self.trial_rng = TrialRng(seed);
        self.begin_trial();
    }

    /// Start a new blind trial: redraw which clip X plays and hide it again.
    /// Returns the new assignment so the caller can hand it to the engine.
    pub fn begin_trial(&mut self) -> bool {
        self.hidden_x_is_b = self.trial_rng.next_bool();
        self.revealed = false;
        self.hidden_x_is_b
    }

    pub(crate) fn effective_is_b(&self) -> bool {
        match self.active {
            AbxSide::A => false,
            AbxSide::B => true,
            AbxSide::X => self.hidden_x_is_b,
        }
    }

    /// Loudness of the clip being heard. `None` while listening to an unrevealed X, whose
    /// loudness would give its identity away.
    pub fn active_lufs(&self) -> Option<f32> {
        if self.active == AbxSide::X && !self.revealed {
            return None;
        }
        if self.effective_is_b() {
            self.lufs_b
        } else {
            self.lufs_a
        }
    }

    pub fn is_level_matched(&self) -> bool {
        self.clips_loaded && self.lufs_a.is_some() && self.lufs_b.is_some()
    }

    pub fn status_text(&self) -> String {
        if self.revealed {
            let x_was = if self.hidden_x_is_b { "B" } else { "A" };
            format!("X = {x_was}")
        } else {
            match self.active {
                AbxSide::A => "Ref A".into(),
                AbxSide::B => "Cand B".into(),
                AbxSide::X => "Blind X".into(),
            }
        }
    }
}

// ============================================================================
// Clean Shell Navigation Enums (mutually exclusive Dock, Rail, Stage)
// ============================================================================

/// At most ONE bottom studio dock is open at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dock {
    Mix,
    Flow,
    Sketch,
}

/// At most ONE right rail is open at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rail {
    Review,
    Inspector,
}

/// Primary center stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Timeline,
    Source,
}

/// Signal Flow sub-view (`List` is default for 25+ track scalability).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowMode {
    List,
    Graph,
}

/// Signal Flow `List` sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowSort {
    Routing,
    Cpu,
}

/// Signal Flow `Graph` hierarchical drill-down level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowDrill {
    Piece,
    Bus(String),
    Track(usize),
    Device(NodeId),
}

/// Mixer strip filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixFilter {
    All,
    Tracks,
    Buses,
}

/// Sketch row highlight overlay (never folds/removes chromatic semitones).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SketchHighlight {
    Off,
    Scale,
    Chord,
}

/// Active tab inside the `Review` right rail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewTab {
    ToAnswer,
    Notes,
    PendingEdits,
}

/// Active sub-view inside the `Source` stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceTab {
    Source,
    Changes,
}

/// Active tab inside the Diagnostics & Gates popover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiagnosticsTab {
    #[default]
    Diagnostics,
    Gates,
}

/// Active tab inside the left Library drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LibraryTab {
    #[default]
    Pieces,
    Renders,
}

/// Plain-English musician explanation for why a track or bus cannot be frozen.
pub fn freeze_reject_reason_text(reason: &FreezeRejectReason) -> String {
    match reason {
        FreezeRejectReason::UnknownStrip => "This strip is no longer in the active mix.".to_owned(),
        FreezeRejectReason::MasterNotFreezable => {
            "Master cannot be frozen — switch to Bounce for a full-piece cached render.".to_owned()
        }
        FreezeRejectReason::EmptyBus => {
            "Cannot freeze an empty bus with no routed inputs.".to_owned()
        }
        FreezeRejectReason::NoFreezeCut => {
            "This strip has no audio output stage to freeze.".to_owned()
        }
        FreezeRejectReason::ExternalSidechainTap {
            source_track,
            target_strip,
        } => format!(
            "Cannot freeze this bus because {source_track} feeds a sidechain on {target_strip} outside the bus."
        ),
        FreezeRejectReason::ExternalSendTap {
            source_track,
            target_bus,
        } => format!(
            "Cannot freeze this bus because {source_track} has a pre-fader send to {target_bus} outside the bus."
        ),
        FreezeRejectReason::CapturedByBus { bus_id } => format!(
            "Already captured inside frozen bus {bus_id}. Unfreeze {bus_id} to freeze or edit this strip independently."
        ),
    }
}

/// Shared musical selection driving Sketch, Review note anchoring, Flow, and Source jump.
/// Explicitly separated from `loop_span` / `looping`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub tracks: Vec<usize>,
    pub bars: Option<TickSpan>,
}

/// Per-track Freeze lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FreezeStatus {
    Live,
    Queued,
    Freezing(u8),
    Frozen,
    OutOfDate,
    Failed(String),
}

/// Grouped tracks belonging to one `output_bus` for calm Listen lanes and Flow list.
#[derive(Clone, Debug)]
pub struct BusGroup {
    pub bus_id: String,
    pub display_name: String,
    pub bus_strip_idx: Option<usize>,
    pub track_indices: Vec<usize>,
    pub color_idx: usize,
    pub mute: bool,
    pub solo: bool,
}

impl BusGroup {
    /// Only non-`master` buses with 2+ tracks form collapsible folder groups.
    /// Single-track buses and direct-to-`master` tracks render directly at top level.
    pub fn is_collapsible_folder(&self) -> bool {
        self.bus_id != "master" && self.track_indices.len() >= 2
    }
}

/// Grouped source files for the vertical Source file tree.
#[derive(Clone, Debug)]
pub struct SourceTreeGroup {
    pub id: &'static str,
    pub title: &'static str,
    pub files: Vec<SourceTreeFile>,
}

#[derive(Clone, Debug)]
pub struct SourceTreeFile {
    pub path: PathBuf,
    pub display_name: String,
    pub rel_path: String,
    pub is_entry: bool,
}

/// A compiled workspace with everything the desk derives from it for display (renderable
/// topology, strips, timeline clips, automation lanes, vocals), built off the UI thread so
/// installing a new source there is only a swap.
#[derive(Clone)]
pub struct PreparedSource {
    local_spine: Option<PathBuf>,
    audio_source: PreparedAudioSource,
    pub workspace: CompiledWorkspace,
    /// A second copy for the audio engine, so the UI thread never clones a workspace.
    engine_copy: Option<Box<CompiledWorkspace>>,
    pub topology: SessionTopology,
    pub strips: Vec<StripInfo>,
    pub drum_tracks: Vec<bool>,
    pub clips: Vec<TimelineClip>,
    pub timeline_clips_by_track: Vec<std::ops::Range<usize>>,
    bus_groups: Vec<BusGroup>,
    pub contours: Vec<Vec<NoteContourPt>>,
    pub pitch_ranges: Vec<(f32, f32)>,
    pub automation_lanes: Vec<AutomationLane>,
    pub vocals: DeskVocals,
    /// Source text and control values, as the desk worker checks them before staging.
    pub stamp: SourceStamp,
}

impl std::fmt::Debug for PreparedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedSource")
            .field("piece", &self.topology.piece_name)
            .field("strips", &self.strips.len())
            .finish_non_exhaustive()
    }
}

impl PreparedSource {
    pub fn prepare(ws: CompiledWorkspace) -> Self {
        let topology = ensure_renderable_topology(&ws);
        let audio_source = PreparedAudioSource::new(&ws, &topology);
        let strips = build_strips_from_topology(&topology);
        let drum_tracks = detect_drum_tracks(&ws, &topology);
        let TimelineClips {
            clips,
            contours,
            pitch_ranges,
        } = build_timeline_clips(&ws, &topology, &drum_tracks);
        let timeline_clips_by_track = index_timeline_clips(&clips, topology.tracks.len());
        let bus_groups = build_bus_groups(&topology, &strips);
        let automation_lanes = build_automation_lanes(&ws, &topology);
        let vocals = extract_vocals(&ws, &topology);
        let stamp = SourceStamp {
            files: ws.sources.clone(),
            values: source_values_of(&strips),
        };
        Self {
            local_spine: compiled_local_spine(&ws),
            audio_source,
            engine_copy: Some(Box::new(ws.clone())),
            workspace: ws,
            topology,
            strips,
            drum_tracks,
            clips,
            timeline_clips_by_track,
            bus_groups,
            contours,
            pitch_ranges,
            automation_lanes,
            vocals,
            stamp,
        }
    }
}

/// Source value of every control on `strips`: `gain_db` / `pan` on each strip id, and each
/// device knob's parameter id on its device path.
pub fn source_values_of(strips: &[StripInfo]) -> SourceValues {
    let mut values = SourceValues::new();
    for s in strips {
        values.insert((s.id.clone(), "gain_db".into()), s.default_gain_db);
        values.insert((s.id.clone(), "pan".into()), s.default_pan);
        for p in &s.params {
            values.insert((p.node_path.clone(), p.param_id.clone()), p.default_value);
        }
    }
    values
}

/// Background worker completions polled cleanly on the UI thread in `poll()`.
#[derive(Debug)]
pub enum BgCompletion {
    /// Progress and results of the desk worker (see [`crate::desk_worker`]).
    Desk(DeskMessage),
    LibraryScanned {
        seq: u64,
        index: LibraryIndex,
        launch: ResolvedLaunch,
        watcher: Option<LibraryWatcher>,
    },
    FreezeCacheDone {
        job: BgJobStamp,
        cut: FreezeCut,
        result: Result<FreezeJobOutput, String>,
    },
    FreezeRestored {
        job: BgJobStamp,
        cut: FreezeCut,
        result: Result<Option<FreezeJobOutput>, String>,
    },
    GatesDone {
        job: BgJobStamp,
        result: Result<DeskGatesReport, String>,
    },
    BounceDone {
        job: BgJobStamp,
        result: Result<BounceJobOutput, String>,
    },
    BounceArtifactLoaded {
        job: BgJobStamp,
        record_id: u64,
        rate: u32,
        result: Result<CachedAudio, String>,
    },
    CpuMeasured {
        job: BgJobStamp,
        result: Result<BTreeMap<NodeId, f32>, String>,
    },
    AbxReady {
        job: BgJobStamp,
        request_ulid: Option<String>,
        offset_secs: f64,
        result: Result<Vec<BounceClip>, String>,
    },
    PieceCompiled {
        seq: u64,
        path: PathBuf,
        result: Result<Box<CompiledPiece>, Vec<Diagnostic>>,
    },
    VocalsSynthesized {
        job: BgJobStamp,
        result: Result<SynthesizedVocals, String>,
    },
    AuditionEvaluated {
        key: AuditionKey,
        result: Result<Box<ChangeEvaluation>, String>,
    },
    /// The desk's attach attempt `seq` to the daemon of `root` ended.
    DaemonAttached {
        seq: u64,
        root: PathBuf,
        result: Result<DaemonLink, String>,
    },
}

#[derive(Clone, Debug)]
pub struct CompiledPiece {
    source: PreparedSource,
    collaboration: Option<CollabSnapshot>,
}

#[derive(Clone, Debug)]
enum PendingSourceLoad {
    Switch {
        path: PathBuf,
        piece: Box<CompiledPiece>,
    },
    Refresh {
        source: Box<PreparedSource>,
        reset_playhead: bool,
        switching_piece: bool,
        status: String,
    },
}

struct CompileRequest {
    seq: u64,
    path: PathBuf,
    waker: Option<Waker>,
}

#[derive(Clone, Debug)]
struct CompileWorker(mpsc::Sender<CompileRequest>);

impl CompileWorker {
    fn start(tx: mpsc::Sender<BgCompletion>) -> std::io::Result<Self> {
        let (send, recv) = mpsc::channel();
        std::thread::Builder::new()
            .name("mz-desk-compile-piece".into())
            .spawn(move || Self::run(recv, tx, Self::compile))?;
        Ok(Self(send))
    }

    fn run(
        requests: mpsc::Receiver<CompileRequest>,
        completions: mpsc::Sender<BgCompletion>,
        compile: impl Fn(&Path) -> Result<Box<CompiledPiece>, Vec<Diagnostic>>,
    ) {
        while let Ok(mut request) = requests.recv() {
            for newer in requests.try_iter() {
                request = newer;
            }
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| compile(&request.path)))
                    .unwrap_or_else(|_| {
                        Err(vec![compile_worker_error(
                            &request.path,
                            "compiler panicked",
                        )])
                    });
            if completions
                .send(BgCompletion::PieceCompiled {
                    seq: request.seq,
                    path: request.path,
                    result,
                })
                .is_err()
            {
                break;
            }
            if let Some(wake) = request.waker {
                wake();
            }
        }
    }

    fn compile(path: &Path) -> Result<Box<CompiledPiece>, Vec<Diagnostic>> {
        let workspace = muz_score::compile_target(path)?;
        let collaboration = load_collab_snapshot(&workspace.root_dir);
        Ok(Box::new(CompiledPiece {
            source: PreparedSource::prepare(workspace),
            collaboration,
        }))
    }
}

fn compile_worker_error(path: &Path, message: impl Into<String>) -> Diagnostic {
    Diagnostic::new(
        muz_types::DiagCode::E0300,
        path.to_string_lossy(),
        Default::default(),
        message,
    )
}

/// Result of a vocal synthesis run, with the refreshed vocal status and the engine's copy of
/// the workspace prepared on the synthesis thread.
#[derive(Debug)]
pub struct SynthesizedVocals {
    pub count: usize,
    pub vocals: DeskVocals,
    pub engine_copy: Box<CompiledWorkspace>,
}

pub type BgJobId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BgJobKind {
    Freeze(String),
    Gates,
    Bounce,
    MeasureCpu,
    Abx,
    Vocals,
    Engine,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgJobStamp {
    pub job_id: BgJobId,
    pub target: Option<PathBuf>,
    pub source_generation: u64,
}

#[derive(Clone, Debug)]
pub struct BgJobEntry {
    pub stamp: BgJobStamp,
    pub kind: BgJobKind,
    pub label: String,
    pub progress_pct: Arc<AtomicU8>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgJobError {
    pub job: Option<BgJobStamp>,
    pub kind: BgJobKind,
    pub message: String,
}

#[derive(Clone)]
pub struct BgJobChannel {
    tx: mpsc::Sender<BgCompletion>,
    rx: Arc<Mutex<mpsc::Receiver<BgCompletion>>>,
}

impl std::fmt::Debug for BgJobChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BgJobChannel").finish()
    }
}

impl Default for BgJobChannel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
        }
    }
}

impl BgJobChannel {
    pub fn sender(&self) -> mpsc::Sender<BgCompletion> {
        self.tx.clone()
    }

    pub fn drain(&self) -> Vec<BgCompletion> {
        let mut out = Vec::new();
        if let Ok(rx) = self.rx.lock() {
            while let Ok(msg) = rx.try_recv() {
                out.push(msg);
            }
        }
        out
    }
}

/// Single source of truth for Mix dock vertical strip geometry shared by
/// `DeskLayout::compute`, `mixer_view`, and `DeskState::sync_live_bindings`.
#[derive(Clone, Copy, Debug)]
pub struct MixerStripMetrics {
    pub pad: f32,
    pub header_h: f32,
    pub body_h: f32,
    pub grp_hdr_h: f32,
    pub grp_gap: f32,
    pub strip_card_h: f32,
    pub card_py: f32,
    pub row_gap: f32,
    pub pan_h: f32,
    pub ms_h: f32,
    pub show_device_sublabel: bool,
    pub show_bus_footer: bool,
    pub fader_h: f32,
}

impl MixerStripMetrics {
    pub fn from_dock_h(dock_h: f32, compact: bool) -> Self {
        let pad = 8.0_f32;
        let header_h = if compact { 28.0 } else { 30.0 };
        let body_h = (dock_h - pad * 2.0 - header_h - 6.0).max(96.0);
        let grp_hdr_h = if body_h < 200.0 { 18.0 } else { 22.0 };
        let grp_gap = if body_h < 200.0 { 2.0 } else { 4.0 };
        let strip_card_h = (body_h - grp_hdr_h - grp_gap).max(76.0);
        let dense = strip_card_h < 216.0;
        let very_dense = strip_card_h < 182.0;
        let card_py = if very_dense {
            4.0
        } else if dense {
            5.0
        } else {
            7.0
        };
        let row_gap = if very_dense {
            2.0
        } else if dense {
            3.0
        } else {
            4.0
        };
        let pan_h = if dense { 18.0 } else { 22.0 };
        let ms_h = if very_dense {
            20.0
        } else if dense {
            22.0
        } else {
            24.0
        };
        let show_device_sublabel = !very_dense;
        let show_bus_footer = !very_dense;

        // Exact vertical overhead inside `channel_strip_card`:
        // padding + top (3px bar + 2px gap + name_btn) + bottom (dB + pan + M/S + optional bus link)
        // + inter-block breathing room so M/S toggles NEVER clip at any dock height.
        let top_h = 3.0 + 2.0 + if show_device_sublabel { 36.0 } else { 20.0 };
        let bottom_h = 15.0
            + row_gap
            + pan_h
            + row_gap
            + ms_h
            + if show_bus_footer { row_gap + 15.0 } else { 0.0 };
        let overhead = card_py * 2.0 + top_h + bottom_h + row_gap * 2.0 + 4.0;
        let fader_h = (strip_card_h - overhead).floor().clamp(20.0, 148.0);
        let fader_h = fader_h.min((strip_card_h - overhead).floor().max(16.0));

        Self {
            pad,
            header_h,
            body_h,
            grp_hdr_h,
            grp_gap,
            strip_card_h,
            card_py,
            row_gap,
            pan_h,
            ms_h,
            show_device_sublabel,
            show_bus_footer,
            fader_h,
        }
    }
}

/// Single source of truth for responsive panel geometry shared by `view.rs`,
/// individual views, and `DeskState::sync_live_bindings`.
#[derive(Clone, Copy, Debug)]
pub struct DeskLayout {
    pub vw: f32,
    pub vh: f32,
    pub compact: bool,
    pub bar_h: f32,
    pub status_h: f32,
    pub pad: f32,
    pub gap: f32,
    pub drawer_w: f32,
    pub right_w: f32,
    pub body_h: f32,
    pub center_w: f32,
    pub stage_h: f32,
    pub dock_h: f32,
    pub keys_h: f32,
    pub splitter_h: f32,
    pub arr_inner_pad: f32,
    pub lane_hdr_w: f32,
    pub timeline_w: f32,
    pub sketch_gutter_w: f32,
    pub sketch_grid_w: f32,
    pub lane_meter_w: f32,
    pub fader_h: f32,
    pub top_master_w: f32,
    pub mixer: MixerStripMetrics,
}

impl DeskLayout {
    #[allow(clippy::too_many_arguments)] // each argument is an independent layout input
    pub fn compute(
        viewport: (f32, f32),
        drawer_open: bool,
        drawer_width_override: Option<f32>,
        stage: Stage,
        dock: Option<Dock>,
        rail: Option<Rail>,
        keys_open: bool,
        dock_ratio: f32,
        dock_maximized: bool,
    ) -> Self {
        let (vw, vh) = (viewport.0.max(640.0), viewport.1.max(480.0));
        let compact = vw < 1420.0 || vh < 860.0;
        let bar_h = if compact { 48.0 } else { 54.0 };
        let status_h = 28.0;
        let pad = if vw < 900.0 {
            6.0
        } else if compact {
            8.0
        } else {
            10.0
        };
        let gap = if vw < 900.0 {
            4.0
        } else if compact {
            6.0
        } else {
            8.0
        };

        // ---- Horizontal exact containment budget ----
        // Invariant: drawer_w + center_w + right_w + 2*pad + h_gaps*gap <= vw
        let mut drawer_w = if drawer_open {
            match drawer_width_override {
                Some(w) if w.is_finite() => w.clamp(200.0, 360.0).round(),
                _ => {
                    if compact {
                        224.0
                    } else {
                        256.0
                    }
                }
            }
        } else {
            0.0
        };
        let mut right_w = match rail {
            Some(Rail::Review) => {
                if compact {
                    340.0
                } else {
                    396.0
                }
            }
            Some(Rail::Inspector) => {
                if compact {
                    300.0
                } else {
                    340.0
                }
            }
            None => 0.0,
        };

        // Below 860px when both Library and a right rail are open, collapse Library cleanly so
        // the right rail and center stage remain unobstructed without clipping off-screen.
        if vw < 860.0 && drawer_w > 0.0 && right_w > 0.0 {
            drawer_w = 0.0;
        }

        // Below 1100px, scale side rails proportionally to preserve generous center workspace.
        if vw < 1100.0 {
            let scale = ((vw - 760.0) / 340.0).clamp(0.76, 1.0);
            if drawer_w > 0.0 {
                drawer_w = (drawer_w * scale).floor().max(176.0);
            }
            if right_w > 0.0 {
                let min_r = match rail {
                    Some(Rail::Review) => 272.0,
                    _ => 248.0,
                };
                right_w = (right_w * scale).floor().max(min_r);
            }
        }

        let h_gaps =
            (if drawer_w > 0.0 { 1.0 } else { 0.0 }) + (if right_w > 0.0 { 1.0 } else { 0.0 });
        let inner_vw = (vw - pad * 2.0 - gap * h_gaps).max(0.0);
        let min_center = (inner_vw * 0.44).clamp(240.0, 380.0).min(inner_vw);
        let max_side = (inner_vw - min_center).max(0.0);
        let side_sum = drawer_w + right_w;
        if side_sum > max_side && side_sum > 0.0 {
            let ratio = max_side / side_sum;
            drawer_w = (drawer_w * ratio).floor();
            right_w = (right_w * ratio).floor();
        }
        let center_w = (inner_vw - drawer_w - right_w).max(0.0);

        // ---- Vertical exact containment budget ----
        // Invariant: stage_h + splitter_h + dock_h + keys_gap + keys_h <= body_h
        let body_h = (vh - bar_h - status_h - pad * 2.0).max(120.0);
        let has_dock = dock.is_some() && stage == Stage::Timeline;
        let splitter_h = if has_dock { 6.0 } else { 0.0 };
        let keys_gap = if keys_open { gap } else { 0.0 };

        let keys_h = if keys_open {
            let desired: f32 = if compact { 160.0 } else { 184.0 };
            let cap_for_dock = if has_dock {
                (body_h - keys_gap - splitter_h - 200.0).max(112.0)
            } else {
                (body_h - keys_gap - 120.0).max(112.0)
            };
            desired
                .min((body_h * 0.34).floor().max(112.0))
                .min(cap_for_dock)
                .min((body_h - keys_gap - splitter_h).max(0.0))
                .max(0.0)
        } else {
            0.0
        };

        let avail = (body_h - keys_h - keys_gap - splitter_h).max(0.0);

        let (stage_h, dock_h) = if !has_dock {
            (avail, 0.0)
        } else if dock_maximized {
            let map_h = 68.0_f32.min((avail * 0.28).floor());
            (map_h, (avail - map_h).max(0.0))
        } else {
            let default_frac = match dock {
                Some(Dock::Flow) => dock_ratio.max(0.55),
                Some(Dock::Sketch) => dock_ratio.max(0.50),
                Some(Dock::Mix) => dock_ratio,
                None => 0.0,
            }
            .clamp(0.32, 0.72);
            let min_dock = 216.0_f32.min((avail * 0.74).floor());
            let dh = (avail * default_frac).round().max(min_dock).min(avail);
            let sh = avail - dh;
            if sh < 156.0 {
                // Below usable arrangement minimum: dock takes main space, stage becomes 68px song map
                let map_h = 68.0_f32.min((avail * 0.28).floor());
                (map_h, (avail - map_h).max(0.0))
            } else {
                (sh, dh)
            }
        };

        let arr_inner_pad = if dock.is_some() || rail.is_some() {
            8.0
        } else {
            12.0
        };
        let arr_content_w = (center_w - arr_inner_pad * 2.0).max(160.0);
        let lane_hdr_w = (if compact { 224.0_f32 } else { 248.0_f32 })
            .min((arr_content_w * 0.42).floor().max(132.0));
        let timeline_w = (arr_content_w - lane_hdr_w).max(120.0);
        let sketch_inner_w = (center_w - 16.0).max(160.0);
        let sketch_gutter_w = (if compact { 82.0_f32 } else { 96.0_f32 })
            .min((sketch_inner_w * 0.28).floor().max(64.0));
        let sketch_grid_w = (sketch_inner_w - sketch_gutter_w).max(120.0);
        // Single source of truth for rendered Arrangement horizontal lane meters
        // (zero drift between `lanes_view` and `LiveBindings::sync_from_telemetry`).
        let lane_meter_w = if compact { 24.0 } else { 32.0 };
        let mixer = MixerStripMetrics::from_dock_h(
            if dock == Some(Dock::Mix) && dock_h > 0.0 {
                dock_h
            } else {
                260.0
            },
            compact,
        );
        let fader_h = mixer.fader_h;
        let top_master_w = if compact { 44.0 } else { 54.0 };

        Self {
            vw,
            vh,
            compact,
            bar_h,
            status_h,
            pad,
            gap,
            drawer_w,
            right_w,
            body_h,
            center_w,
            stage_h,
            dock_h,
            keys_h,
            splitter_h,
            arr_inner_pad,
            lane_hdr_w,
            timeline_w,
            sketch_gutter_w,
            sketch_grid_w,
            lane_meter_w,
            fader_h,
            top_master_w,
            mixer,
        }
    }
}

/// A staged `.muzdesk/changes/<ulid>.toml` record annotated with its edit kind.
#[derive(Clone, Debug, PartialEq)]
pub struct ChangeCard {
    pub record: ChangeRecord,
    pub lens_grade: LensKind,
    pub target_file: String,
    pub needs_generalize: bool,
}

impl ChangeCard {
    pub fn from_record(record: ChangeRecord) -> Self {
        let lens_grade = classify_change_lens(&record);
        Self {
            target_file: format!(".muzdesk/changes/{}.toml", record.ulid),
            needs_generalize: lens_grade == LensKind::Opaque,
            record,
            lens_grade,
        }
    }
}

/// Live interactive parameter readout bound to a real `DeviceInstanceSpec` node & `ParamSpec`.
#[derive(Clone, Debug)]
pub struct StripParamReadout {
    pub node_id: NodeId,
    pub node_path: String,
    pub device_group: String,
    pub device_index: usize,
    pub explicitly_set: bool,
    pub param_idx: ParamIdx,
    pub param_id: String,
    pub label: String,
    pub scale: ParamScale,
    pub value: f32,
    pub default_value: f32,
    pub formatted: String,
    pub normalized: f32,
}

/// Control & telemetry summary for a mixer strip or signal-flow node.
#[derive(Clone, Debug)]
pub struct StripInfo {
    pub id: String,
    pub node_id: NodeId,
    /// All `NodeId`s in this strip's signal chain (instrument + inserts, or bus + inserts).
    pub chain_nodes: Vec<NodeId>,
    pub device_label: String,
    pub is_bus: bool,
    pub output_target: String,
    pub horizon: RenderHorizon,
    pub gain_db: f32,
    pub default_gain_db: f32,
    pub pan: f32,
    pub default_pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub telemetry_index: Option<usize>,
    pub params: Vec<StripParamReadout>,
}

/// Stratified percussion voice band for crisp drum lane hit rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DrumBand {
    /// Bottom row: Kick / Sub / Bass drum.
    Low,
    /// Center row: Snare / Clap / Rim / Toms / Mid perc.
    Mid,
    /// Top row: Hats / Ride / Crash / Cymbals / Shaker / High perc.
    High,
}

/// One sampled control point along a performed note's bent, wobbled, or swelling contour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoteContourPt {
    /// Normalized time along the note (`0.0..=1.0`).
    pub t: f32,
    /// Pitch offset in semitones relative to the note's nominal MIDI pitch
    /// (pitch bend + slur glide + vibrato wobble + MPE `pitch`/`tuning` curve).
    pub pitch_offset_st: f32,
    /// Visual ribbon thickness multiplier (`0.35..=1.65`, driven by expression/volume swells).
    pub thickness: f32,
    /// Brightness factor (`0.0..=1.0`, `0.5` = neutral, driven by MPE brightness/timbre).
    pub brightness: f32,
}

/// Simplified note/clip block for rendering the arrangement timeline lanes.
#[derive(Clone, Copy, Debug)]
pub struct TimelineClip {
    pub track_index: usize,
    pub start: ScoreTick,
    pub dur: ScoreTick,
    pub pitch_norm: f32,
    pub midi: f32,
    pub velocity: f32,
    pub drum_band: Option<DrumBand>,
    /// Optional index into `DeskState::clip_contours` for bent/wobbled/swelling notes.
    pub contour_idx: Option<u32>,
}

/// Ownership key for an automation or performance curve sub-lane in Arrangement.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AutoOwner {
    Track(String),
    Bus(String),
}

/// Interpolation mode from one automation waypoint to the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoInterp {
    Step,
    Linear,
    Smooth,
}

/// One time-ordered waypoint on an automation or performance curve.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoPoint {
    pub tick: ScoreTick,
    pub value: f32,
    pub interp_to_next: AutoInterp,
}

/// Kind of automation / performance curve displayed in an Arrangement sub-lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoLaneKind {
    Param {
        target_node: NodeId,
        param_idx: ParamIdx,
    },
    Expression {
        lane_name: String,
    },
    PitchBend,
    ControlChange {
        cc: u8,
    },
}

/// Unified compiled automation or performance curve (param automation, MPE expression,
/// pitch bend, or MIDI CC) ready for Arrangement sub-lanes and Inspector badges.
#[derive(Clone, Debug)]
pub struct AutomationLane {
    pub owner: AutoOwner,
    pub kind: AutoLaneKind,
    pub label: String,
    pub scale: ParamScale,
    pub bipolar: bool,
    pub default_value: f32,
    pub min_val: f32,
    pub max_val: f32,
    pub points: Vec<AutoPoint>,
}

impl AutomationLane {
    /// Evaluate the exact curve value at `tick` (honoring Step, Linear, and Hermite Smooth).
    pub fn evaluate(&self, tick: ScoreTick) -> f32 {
        if self.points.is_empty() {
            return self.default_value;
        }
        if tick <= self.points[0].tick {
            return self.points[0].value;
        }
        for pair in self.points.windows(2) {
            let p0 = pair[0];
            let p1 = pair[1];
            if tick < p1.tick {
                let dt = (p1.tick.0 - p0.tick.0).max(1) as f64;
                let u = ((tick.0 - p0.tick.0) as f64 / dt).clamp(0.0, 1.0);
                return match p0.interp_to_next {
                    AutoInterp::Step => p0.value,
                    AutoInterp::Linear => {
                        (f64::from(p0.value) + (f64::from(p1.value) - f64::from(p0.value)) * u)
                            as f32
                    }
                    AutoInterp::Smooth => {
                        let s = u * u * (3.0 - 2.0 * u);
                        (f64::from(p0.value) + (f64::from(p1.value) - f64::from(p0.value)) * s)
                            as f32
                    }
                };
            }
        }
        self.points.last().map_or(self.default_value, |p| p.value)
    }

    /// Normalize a curve value into `0.0..=1.0` for sub-lane Y plotting (center `0.5` for bipolar,
    /// log-scaled for Hz parameters).
    pub fn norm_value(&self, val: f32) -> f32 {
        if self.bipolar {
            let r = self.max_val.abs().max(self.min_val.abs()).max(1e-3);
            ((val / r) * 0.5 + 0.5).clamp(0.0, 1.0)
        } else if matches!(self.scale, ParamScale::LogHz { .. }) {
            let lo = self.min_val.max(20.0).ln();
            let hi = self.max_val.max(self.min_val.max(20.0) + 1.0).ln();
            ((val.max(20.0).ln() - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0)
        } else {
            let span = (self.max_val - self.min_val).max(1e-6);
            ((val - self.min_val) / span).clamp(0.0, 1.0)
        }
    }

    /// Format a live readout value for the sub-lane header at the playhead.
    pub fn format_value(&self, val: f32) -> String {
        match &self.kind {
            AutoLaneKind::PitchBend => {
                if val.abs() < 0.05 {
                    "0.0 st".into()
                } else {
                    format!("{val:+.1} st")
                }
            }
            AutoLaneKind::Expression { .. } | AutoLaneKind::ControlChange { .. } => {
                if self.bipolar {
                    format_pan_short(val)
                } else {
                    format!("{:.0}%", (val * 100.0).clamp(0.0, 100.0))
                }
            }
            AutoLaneKind::Param { .. } => format_param_value(val, self.scale),
        }
    }
}

/// Single source of truth for timeline coordinate transforms shared by Song Map,
/// Harmony / Chord Grid, Bar Ruler, Lane Clips, Loop Region, Selection Overlay,
/// and Playhead (zero drift or jump across zoom transitions).
#[derive(Clone, Copy, Debug)]
pub struct TimelineGeometry {
    pub origin_x: f32,
    pub width: f32,
    pub total_beats: f64,
    pub scroll_beat: f64,
    pub px_per_beat: f64,
}

impl TimelineGeometry {
    #[inline]
    pub fn fit_px_per_beat(self) -> f64 {
        (self.width.max(1.0) as f64) / self.total_beats.max(1.0)
    }

    #[inline]
    pub fn max_px_per_beat(self) -> f64 {
        (self.fit_px_per_beat() * 32.0).max(160.0)
    }

    #[inline]
    pub fn visible_beats(self) -> f64 {
        (self.width.max(1.0) as f64) / self.px_per_beat.max(1e-6)
    }

    #[inline]
    pub fn max_scroll_beat(self) -> f64 {
        (self.total_beats - self.visible_beats()).max(0.0)
    }

    #[inline]
    pub fn is_fit(self) -> bool {
        self.px_per_beat <= self.fit_px_per_beat() * 1.005
    }

    #[inline]
    pub fn zoom_ratio(self) -> f32 {
        (self.px_per_beat / self.fit_px_per_beat().max(1e-6)).max(1.0) as f32
    }

    /// Convert a musical beat to local X relative to the timeline's left edge (`0..width`).
    #[inline]
    pub fn beat_to_x(self, beat: f64) -> f32 {
        ((beat - self.scroll_beat) * self.px_per_beat) as f32
    }

    /// Convert a `ScoreTick` to local X relative to the timeline's left edge (`0..width`).
    #[inline]
    pub fn tick_to_x(self, tick: ScoreTick) -> f32 {
        self.beat_to_x(tick.0 as f64 / CANONICAL_PPQ as f64)
    }

    /// Convert local X (`0..width`) to a clamped musical beat.
    #[inline]
    pub fn x_to_beat(self, local_x: f32) -> f64 {
        (self.scroll_beat + (local_x as f64) / self.px_per_beat.max(1e-6))
            .clamp(0.0, self.total_beats)
    }

    /// Convert local X (`0..width`) to a clamped `ScoreTick`.
    #[inline]
    pub fn x_to_tick(self, local_x: f32) -> ScoreTick {
        ScoreTick((self.x_to_beat(local_x) * CANONICAL_PPQ as f64).round() as i64)
    }
}

/// Horizontal beat-space zoom/pan camera for the arrangement timeline.
#[derive(Clone, Copy, Debug)]
pub struct ArrangementCamera {
    /// Effective zoom ratio relative to full-song Fit (`1.0` = Fit).
    pub zoom: f32,
    /// Explicit horizontal scale in pixels per beat (`None` = Fit entire song).
    pub px_per_beat: Option<f64>,
    /// Leftmost visible musical beat.
    pub scroll_beat: f64,
}

impl Default for ArrangementCamera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            px_per_beat: None,
            scroll_beat: 0.0,
        }
    }
}

impl ArrangementCamera {
    pub fn geometry(self, total_beats: f64, origin_x: f32, width: f32) -> TimelineGeometry {
        let total = total_beats.max(1.0);
        let w = width.max(1.0);
        let fit_ppb = (w as f64) / total;
        let max_ppb = (fit_ppb * 32.0).max(160.0);
        let ppb = match self.px_per_beat {
            Some(p) if p > fit_ppb * 1.005 => p.clamp(fit_ppb, max_ppb),
            _ => fit_ppb,
        };
        let max_scroll = (total - (w as f64) / ppb).max(0.0);
        let scroll = if ppb <= fit_ppb * 1.005 {
            0.0
        } else {
            self.scroll_beat.clamp(0.0, max_scroll)
        };
        TimelineGeometry {
            origin_x,
            width: w,
            total_beats: total,
            scroll_beat: scroll,
            px_per_beat: ppb,
        }
    }

    /// Pixel-locked cursor-anchored zoom: the exact musical beat under `cursor_x`
    /// remains at the exact same pixel X after zoom (unless clamped at song boundaries).
    pub fn zoom_anchored_at_x(
        &mut self,
        factor: f32,
        cursor_x: f32,
        origin_x: f32,
        width: f32,
        total_beats: f64,
    ) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let geom = self.geometry(total_beats, origin_x, width);
        let fit_ppb = geom.fit_px_per_beat();
        let max_ppb = geom.max_px_per_beat();
        let local_x = (cursor_x - origin_x).clamp(0.0, geom.width) as f64;
        let anchor_beat = geom.scroll_beat + local_x / geom.px_per_beat;
        let new_ppb = (geom.px_per_beat * factor as f64).clamp(fit_ppb, max_ppb);
        if new_ppb <= fit_ppb * 1.005 {
            self.px_per_beat = None;
            self.scroll_beat = 0.0;
            self.zoom = 1.0;
        } else {
            let max_scroll = (geom.total_beats - (geom.width as f64) / new_ppb).max(0.0);
            self.px_per_beat = Some(new_ppb);
            self.scroll_beat = (anchor_beat - local_x / new_ppb).clamp(0.0, max_scroll);
            self.zoom = (new_ppb / fit_ppb).max(1.0) as f32;
        }
    }

    /// Beat-anchored zoom: keeps `anchor_beat` at its exact current pixel X in the viewport.
    pub fn zoom_anchored_at_beat(
        &mut self,
        factor: f32,
        anchor_beat: f64,
        width: f32,
        total_beats: f64,
    ) {
        let geom = self.geometry(total_beats, 0.0, width);
        let anchor_x = geom.beat_to_x(anchor_beat).clamp(0.0, geom.width);
        self.zoom_anchored_at_x(factor, anchor_x, 0.0, width, total_beats);
    }

    pub fn pan_by_px(&mut self, delta_px: f32, width: f32, total_beats: f64) -> bool {
        let geom = self.geometry(total_beats, 0.0, width);
        if geom.is_fit() {
            return false;
        }
        let prev = self.scroll_beat;
        let delta_beats = (delta_px as f64) / geom.px_per_beat.max(1e-6);
        self.scroll_beat = (geom.scroll_beat + delta_beats).clamp(0.0, geom.max_scroll_beat());
        (self.scroll_beat - prev).abs() > 1e-6
    }

    pub fn set_scroll_beat(&mut self, beat: f64, width: f32, total_beats: f64) -> bool {
        let geom = self.geometry(total_beats, 0.0, width);
        if geom.is_fit() {
            return false;
        }
        let prev = self.scroll_beat;
        self.scroll_beat = beat.clamp(0.0, geom.max_scroll_beat());
        (self.scroll_beat - prev).abs() > 1e-6
    }

    pub fn tick_to_x(self, tick: ScoreTick, total_ticks: f32, timeline_w: f32) -> f32 {
        let total_beats = (total_ticks.max(1.0) as f64) / CANONICAL_PPQ as f64;
        self.geometry(total_beats, 0.0, timeline_w).tick_to_x(tick)
    }

    pub fn x_to_tick(self, x: f32, total_ticks: f32, timeline_w: f32) -> ScoreTick {
        let total_beats = (total_ticks.max(1.0) as f64) / CANONICAL_PPQ as f64;
        self.geometry(total_beats, 0.0, timeline_w).x_to_tick(x)
    }
}

/// Base digest of records staged without a project folder (embedded demo session).
pub const EMBEDDED_TREE_DIGEST: &str = "sha256:embedded";

/// How often the background scanner re-reads `.muzdesk/` when no watcher event asks sooner.
pub const COLLAB_RESCAN_INTERVAL: Duration = Duration::from_millis(1000);

/// Wrapper around `Option<Waker>` implementing `Debug`.
#[derive(Clone, Default)]
pub struct DeskWaker(pub Option<Waker>);

impl std::fmt::Debug for DeskWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeskWaker").field(&self.0.is_some()).finish()
    }
}

/// Sketch view state: window, camera, scroll, highlight, draw mode, marquee and notices.
/// The roll itself (`DeskState::sketch`) and its drafts are model state.
#[derive(Clone, Debug)]
pub struct SketchView {
    pub section_id: String,
    pub window_bars: u32,
    pub highlight: SketchHighlight,
    pub draw_mode: bool,
    pub empty_reason: Option<String>,
    pub notice: Option<String>,
    pub requested_span: Option<TickSpan>,
    pub pinned_notice: Option<String>,
    pub kept_draft_target: Option<PathBuf>,
    pub track_picker_open: bool,
    /// Independent horizontal zoom/pan camera for the Sketch piano roll (`0..sketch_total_beats()`).
    pub camera: ArrangementCamera,
    /// Vertical pixel scroll offset inside the Sketch piano roll.
    pub scroll_y: f32,
    /// When true, Sketch centers its vertical viewport on the loaded notes' median pitch.
    pub scroll_needs_center: bool,
    /// Active box-select marquee rectangle `(x0, y0, x1, y1)` in Sketch canvas-local coordinates.
    pub marquee: Option<(f32, f32, f32, f32)>,
    /// Note IDs preserved across an additive (Shift+drag) Sketch marquee selection.
    pub marquee_base: Vec<u64>,
}

/// Review view state: the note and answer being written, their scope, and request choices
/// in progress. The collaboration records themselves are model state.
#[derive(Clone, Debug)]
pub struct ReviewDrafts {
    pub note_draft: TextEdit,
    pub note_scope_bars: Option<TickSpan>,
    pub note_scope_track: Option<usize>,
    pub note_scope_cleared: bool,
    pub answer_comment: TextEdit,
    pub expanded_request_idx: usize,
    pub pending_request_choice: Option<(usize, String)>,
    pub confirm_unauditioned_req: Option<usize>,
    pub auditioned_requests: BTreeSet<String>,
}

/// Handles to the desk's I/O and background services: the desk worker, live engine, file
/// watcher, collaboration scanner, daemon link, MIDI input, background jobs and the UI waker.
#[derive(Clone, Debug)]
pub struct DeskServices {
    /// Store writes and compiles run here, off the UI thread (see [`crate::desk_worker`]).
    pub desk_worker: DeskWorker,
    /// Commands sent to a threaded desk worker whose results have not arrived yet.
    pub desk_jobs_in_flight: usize,
    /// Status line of the desk worker's running command (applying, compiling, updating).
    pub desk_progress: Option<String>,
    pub engine: Option<EngineHandle>,
    pub watcher: Option<WorkspaceWatcher>,
    /// Background `.muzdesk/` scanner (store open, lock and directory scans stay off the UI thread).
    pub collab_scanner: Option<CollabScanner>,
    pub waker: DeskWaker,
    pub bg_jobs: BgJobChannel,
    /// The daemon serving the open project, once attached.
    pub daemon: Option<DaemonLink>,
    /// How the desk finds or starts `mz-daemon` (see [`crate::daemon_link`]); `None` never
    /// looks for one (headless tests and checks).
    pub daemon_config: Option<DaemonLinkConfig>,
    /// Bumped per attach attempt; a late answer for an older attempt is ignored.
    daemon_attach_seq: u64,
    /// A restart of the daemon ([`DeskState::restart_daemon`]) is under way.
    daemon_restarting: bool,
    /// The open piece's compile session, shared by the watcher and the desk worker.
    pub compile_session: SharedCompileSession,
    /// The running hardware MIDI input, when one is open.
    pub midi_input: Option<MidiInputLink>,
    /// Hardware MIDI input the session asked for; opened by `start_runtime`, never in a
    /// silent session.
    pub midi_input_request: Option<MidiInputOptions>,
    /// Routes hardware MIDI messages onto the keyboard path (sustain, retrigger, all-off).
    pub midi_router: MidiInputRouter,
    /// Hardware MIDI messages the keyboard path has no use for (pitch bend, other controllers).
    pub midi_ignored: u64,
    /// Scheduling the engine's audio producer thread obtained, as last read from the engine.
    pub audio_scheduling: RealtimeScheduling,
    /// How the engine uses the shared telemetry region, as last read from the engine.
    pub telemetry_region: TelemetryRegion,
}

/// Which stage, dock and rail are open, their sizes, hint and shortcut overlays, and the
/// mode of each sub-view (flow, mix, review, source).
#[derive(Clone, Debug)]
pub struct ShellView {
    pub stage: Stage,
    pub dock: Option<Dock>,
    pub rail: Option<Rail>,
    pub keys_open: bool,
    pub dock_ratio: f32,
    pub dock_maximized: bool,
    pub drawer_width_override: Option<f32>,
    pub show_key_hints: bool,
    pub show_shortcuts_popup: bool,
    pub show_engine_popover: bool,
    pub show_diagnostics_popover: bool,
    pub diagnostics_tab: DiagnosticsTab,
    pub library_tab: LibraryTab,
    pub flow_mode: FlowMode,
    pub flow_sort: FlowSort,
    pub flow_drill: FlowDrill,
    pub mix_filter: MixFilter,
    pub review_tab: ReviewTab,
    pub source_tab: SourceTab,
    pub source_follow_playhead: bool,
    pub source_file_path: Option<PathBuf>,
    pub source_focus_line: Option<usize>,
    pub collapsed_source_groups: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug)]
struct SwitchOrigin {
    tick: ScoreTick,
    playing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SketchDraftKey {
    pub target: Option<PathBuf>,
    pub part_id: String,
    pub span: TickSpan,
}

/// Complete live state backing `mz desk`.
#[derive(Clone, Debug)]
pub struct DeskState {
    pub workspace: CompiledWorkspace,
    pub topology: SessionTopology,
    pub project_root: Option<PathBuf>,
    pub compile_target_path: Option<PathBuf>,
    pub primary_library_root: Option<PathBuf>,
    pub telemetry: ShmTelemetrySnapshot,
    pub viewport: (f32, f32),
    pub silent: bool,
    pub revision: u64,
    /// Bumped whenever the source workspace is replaced, so audition evaluations of an older
    /// source are recognised as stale.
    pub source_generation: u64,
    /// Live audition of the pending records (see [`crate::audition`]).
    pub audition: LiveAudition,
    pub playing: bool,
    pub looping: bool,
    pub loop_span: Option<TickSpan>,
    pub follow_playhead: bool,
    pub follow_paused_by_scroll: bool,
    pub selection: Selection,
    pub camera: ArrangementCamera,
    /// Vertical lane height zoom level (`0` = Compact 34px, `1` = Medium 52px, `2` = Tall 80px).
    pub lane_zoom_level: u8,
    /// Optional per-lane height overrides (keyed by `track_id` or `bus:<bus_id>`), clamped `28..=180px`.
    pub lane_heights: BTreeMap<String, f32>,
    /// Remembered per-piece individual lane height overrides.
    pub lane_heights_memory: BTreeMap<Option<PathBuf>, BTreeMap<String, f32>>,
    pub abx: AbxState,

    // Clean mutually exclusive shell state

    // Sub-view modes

    // Grouped lanes collapse state (auto-collapsed > 12 tracks, remembered per piece)
    pub collapsed_buses: BTreeSet<String>,
    pub bus_collapse_memory: BTreeMap<Option<PathBuf>, BTreeSet<String>>,

    // Automation, Expression, Pitch Bend, & CC sub-lanes
    pub automation_lanes: Vec<AutomationLane>,
    pub show_all_automation: bool,
    pub expanded_auto_owners: BTreeSet<AutoOwner>,

    // Track / Inspector selection
    pub selected_track: usize,
    pub selected_flow_node: Option<NodeId>,
    pub hovered_flow_node: Option<NodeId>,
    pub inspector_expanded_all: BTreeSet<NodeId>,

    // Truthful Sketch state + draft preservation
    pub sketch: SketchRoll,
    pub sketch_baseline_notes: Vec<SketchNote>,
    pub sketch_drafts: HashMap<SketchDraftKey, SketchRoll>,
    pending_stage_drafts: HashMap<String, (SketchDraftKey, u64)>,

    // Keys & Noodle
    pub keyboard: KeyboardState,
    pub qwerty_armed: bool,
    pub noodle: NoodleBuffer,
    /// Tracks whose compiled score notes are silenced while keeping their instrument, FX,
    /// sends, and live auditioning active (live play-through / noodling over the band).
    pub score_muted_tracks: BTreeSet<String>,
    /// Active drag-selection range `(x0, x1)` inside the Replay Buffer mini piano roll.
    pub noodle_replay_marquee: Option<(f32, f32)>,
    /// Live audition progress (`0.0..=1.0`) when replaying the captured noodle buffer.
    pub noodle_replay_progress: Option<f32>,

    // Collaboration & Review
    pub notes: Vec<NoteRecord>,
    pub requests: Vec<RequestRecord>,
    pub answers: Vec<AnswerRecord>,
    pub changes: Vec<ChangeCard>,

    // Strips, clips, performed contours, drum flags, per-node CPU, Freeze, Render & Play
    pub strips: Vec<StripInfo>,
    pub timeline_clips: Vec<TimelineClip>,
    pub timeline_clips_by_track: Vec<std::ops::Range<usize>>,
    bus_groups: Vec<BusGroup>,
    pub clip_contours: Vec<Vec<NoteContourPt>>,
    pub track_pitch_ranges: Vec<(f32, f32)>,
    pub drum_tracks: Vec<bool>,
    /// Piece-wide vocal tracks, inline syllable labels, breath-delimited phrases, and cache state.
    pub vocals: DeskVocals,
    /// True while a background vocal synthesis job is running.
    pub synthesizing_vocals: bool,
    pending_vocal_audio: Option<Box<CompiledWorkspace>>,
    pub node_cpu_pct: BTreeMap<NodeId, f32>,
    pub measured_cpu_pct: BTreeMap<NodeId, f32>,
    pub freeze_states: BTreeMap<String, FreezeStatus>,
    pub frozen_strips: BTreeMap<String, FrozenStrip>,
    pub gates_report: Option<DeskGatesReport>,
    pub gates_stale: bool,
    pub playback_source_mode: PlaybackSourceMode,
    pub bounce_history: Vec<BounceRecord>,
    pub suggest_bounce_prompt: bool,
    pub bounce_mix_stale: bool,
    pub active_provenance_lines: BTreeMap<PathBuf, Vec<usize>>,
    pub provenance_exact: bool,
    pub provenance_version: u64,
    audio_backend: AudioBackend,
    pub render_play_active: bool,
    pub render_play_revision: Option<u64>,
    pub bg_jobs: BTreeMap<BgJobId, BgJobEntry>,
    pub bg_job_errors: Vec<BgJobError>,
    next_bg_job_id: BgJobId,
    pub pending_compile_seq: u64,
    compile_worker: Option<CompileWorker>,
    pub pending_switch_target: Option<PathBuf>,
    pub is_compatible_switch: bool,
    pub previous_target_path: Option<PathBuf>,
    pub loading_seq: Option<u64>,
    pending_source_load: Option<PendingSourceLoad>,
    queued_source_load: Option<PendingSourceLoad>,
    pub compile_diagnostics: Vec<Diagnostic>,
    pub failed_library_targets: HashMap<PathBuf, Vec<Diagnostic>>,
    compile_banner: Option<String>,
    error_before_compile: Option<String>,
    pub library_scanning: bool,
    pub loading_piece_label: Option<String>,
    /// Piece name while the audio loader thread is still building instruments/samples for a
    /// newly opened or switched piece (prevents accidentally playing the old piece).
    pub engine_loading_piece: Option<String>,
    /// If the user presses Play while a piece switch is still compiling or loading instruments,
    /// start playing automatically the instant the new piece is ready.
    pub play_when_ready: bool,
    /// Optional piece path deferred to background compilation right after the window opens.
    pub pending_initial_target: Option<PathBuf>,
    library_query: LibraryQuery,
    library_scan_seq: u64,
    library_scan_cancel: Option<Arc<AtomicBool>>,
    library_watcher: Option<LibraryWatcher>,
    scan_on_start: bool,
    awaiting_library_target: bool,
    active_spine: Option<PathBuf>,
    switch_origin: Option<SwitchOrigin>,
    fast_null_sink: bool,

    // Library & live engine
    pub library: LibraryState,
    pub auto_follow: bool,
    /// Seeks resume sample-identical to playing from the start, at the cost of checkpoints
    /// saved while playing; off, a seek pre-rolls a few seconds with held notes chased.
    pub perfect_seek: bool,
    /// A recompiled source waiting for the user to switch to it (auto-follow off).
    pub pending_workspace: Option<Box<PreparedSource>>,
    /// Fader and pan source values as they were before a refresh (an apply elsewhere, a source
    /// change before staging) moved them, until the next source is installed: a fader still
    /// at its earlier source value is untouched and follows the installed source.
    pub source_values_before_refresh: SourceValues,
    pub live: LiveBindings,
    /// Last store read failure already reported, so a failing rescan raises one banner, not one per second.
    pub collab_store_error: Option<CollabStoreError>,
    /// Note, request and answer files the last read could not parse, already reported.
    pub collab_unreadable: Vec<PathBuf>,
    pub last_status: String,
    pub error_banner: Option<String>,
    pub last_telemetry_seq: u64,
    pub last_chord_sync: String,
    pub last_section_sync: String,
    pub last_auto_readout_hash: u64,
    pub last_inspector_vocal_phrase: Option<usize>,
    /// Exact `i64` tick drag origin for loop handles, Sketch brackets, and note resizes
    /// (prevents `f32` precision loss past bar 5 at `960_000` PPQ).
    pub drag_origin_tick: Option<i64>,
    pub sketch_view: SketchView,
    pub review: ReviewDrafts,
    pub services: DeskServices,
    pub shell: ShellView,
}

impl DeskState {
    pub fn default_init() -> Self {
        Self::load_default_or_path(None, false)
    }

    pub fn demo_session(silent: bool) -> Self {
        let ws = compile_embedded_centrifuge();
        Self::from_compiled_workspace(ws, None, None, silent, "Loaded centrifuge_band.mz".into())
    }

    pub fn load_default_or_path(path: Option<&Path>, silent: bool) -> Self {
        let cfg = DeskConfig::load();
        let env_lib = env_library_var();
        let cwd = std::env::current_dir().ok();
        Self::load_with_env(path, silent, &cfg, env_lib.as_deref(), cwd.as_deref())
    }

    /// Lightweight interactive shell initializer: opens the window immediately (~30ms)
    /// and compiles the initial piece target asynchronously on a background thread in `setup()`.
    pub fn load_shell_for_interactive(path: Option<&Path>, silent: bool) -> Self {
        let query = LibraryQuery::for_launch(path);
        let direct = path
            .filter(|p| p.is_file() || crate::library::is_piece_dir(p))
            .map(Path::to_owned);
        let label = path.map(|path| {
            crate::library_tree::active_target_display(&[], None, Some(path), "piece").0
        });
        let ws = if path.is_none() {
            compile_embedded_centrifuge()
        } else {
            muz_score::compile_source_str(
                "<loading>.mz",
                "piece loading\nmeter 4/4\ntempo 120bpm\nform main:1\n",
            )
            .expect("loading form compiles")
        };
        let mut st = Self::from_compiled_workspace_with_library(
            ws,
            None,
            None,
            silent,
            label
                .as_ref()
                .map_or_else(String::new, |label| format!("Loading {label}…")),
            LibraryState::default(),
            query,
        );
        st.scan_on_start = true;
        st.awaiting_library_target = direct.is_none();
        st.loading_piece_label = label;
        st.library_scanning = true;
        st.pending_initial_target = direct;
        st.sync_live_bindings();
        st
    }

    pub fn load_with_env(
        path: Option<&Path>,
        silent: bool,
        config: &DeskConfig,
        env_library: Option<&str>,
        cwd: Option<&Path>,
    ) -> Self {
        let query = LibraryQuery {
            explicit: path.map(Path::to_owned),
            config: config.clone(),
            env_library: env_library.map(str::to_owned),
            cwd: cwd.map(Path::to_owned),
        };
        let (index, resolved) = query.scan();
        let (ws, root, status) = compile_concrete_target(resolved.compile_target.as_deref(), None);
        let target_path = resolved.compile_target.clone();
        let mut library = LibraryState::default();
        library.install(index, resolved.primary_library_root.as_deref());
        let mut st = Self::from_compiled_workspace_with_library(
            ws,
            root.clone(),
            target_path,
            silent,
            status,
            library,
            query,
        );
        st.primary_library_root = resolved.primary_library_root.clone();
        if resolved.launched_on_library_dir {
            st.library.drawer_open = true;
        }
        if let Some(dir) = &root {
            st.reload_collaboration_from_disk(dir);
        }
        st.sync_live_bindings();
        st
    }

    pub fn load_project_dir(path: &Path, silent: bool) -> Self {
        Self::load_default_or_path(Some(path), silent)
    }

    pub fn from_compiled_workspace(
        ws: CompiledWorkspace,
        project_root: Option<PathBuf>,
        compile_target_path: Option<PathBuf>,
        silent: bool,
        status: String,
    ) -> Self {
        let mut library = LibraryState::default();
        let query =
            LibraryQuery::for_launch(compile_target_path.as_deref().or(project_root.as_deref()));
        let (index, launch) = query.scan();
        library.install(index, launch.primary_library_root.as_deref());
        Self::from_compiled_workspace_with_library(
            ws,
            project_root,
            compile_target_path,
            silent,
            status,
            library,
            query,
        )
    }

    fn from_compiled_workspace_with_library(
        ws: CompiledWorkspace,
        project_root: Option<PathBuf>,
        compile_target_path: Option<PathBuf>,
        silent: bool,
        status: String,
        mut library: LibraryState,
        library_query: LibraryQuery,
    ) -> Self {
        let compile_target_path =
            compile_target_path.map(|path| crate::library::canonical_target(&path));
        if let Some(path) = &compile_target_path {
            library.activate(path);
        }
        let active_spine = compiled_local_spine(&ws);
        let topo = ensure_renderable_topology(&ws);
        let initial_tick = ScoreTick::ZERO;
        let initial_secs = topo.spine.ticks_to_seconds(initial_tick).0;
        let initial_frame = (initial_secs * DEFAULT_SAMPLE_RATE as f64).round().max(0.0) as u64;

        let strips = build_strips_from_topology(&topo);
        let drum_tracks = detect_drum_tracks(&ws, &topo);
        let TimelineClips {
            clips: timeline_clips,
            contours: clip_contours,
            pitch_ranges: track_pitch_ranges,
        } = build_timeline_clips(&ws, &topo, &drum_tracks);
        let timeline_clips_by_track = index_timeline_clips(&timeline_clips, topo.tracks.len());
        let bus_groups = build_bus_groups(&topo, &strips);
        let automation_lanes = build_automation_lanes(&ws, &topo);

        let selected_track = topo
            .tracks
            .iter()
            .position(|t| {
                t.part_id
                    .as_deref()
                    .is_some_and(|p| p.contains("gtr") || p.contains("lead"))
            })
            .or_else(|| topo.tracks.iter().position(|t| t.part_id.is_some()))
            .unwrap_or(0);

        let sketch_build =
            build_sketch_for_track(&ws, &topo, selected_track, None, initial_tick, 4);

        let mut keyboard = KeyboardState::new();
        let active_part = topo
            .tracks
            .get(selected_track)
            .and_then(|t| t.part_id.as_deref())
            .unwrap_or("lead");
        keyboard.sync_from_spine(&topo.spine, active_part, initial_tick);

        let telemetry = ShmTelemetrySnapshot {
            sequence: 1,
            playing: 0,
            sample_rate: DEFAULT_SAMPLE_RATE,
            current_frame: initial_frame,
            current_tick: initial_tick.0,
            underrun_count: 0,
            cpu_load_permille: 0,
            active_strips: strips.len().min(64) as u32,
            ..ShmTelemetrySnapshot::default()
        };

        let mut live = LiveBindings::new(strips.len().max(8));
        live.ensure_strip_count(strips.len());

        let last_chord = topo
            .spine
            .chord_at(active_part, initial_tick)
            .map(|c| c.symbol.clone())
            .unwrap_or_default();
        let last_section = topo
            .spine
            .sections
            .iter()
            .find(|s| initial_tick >= s.span.start && initial_tick < s.span.end)
            .map(|s| s.id.clone())
            .unwrap_or_default();

        // Auto-collapse multi-track non-master bus folders when there are > 12 tracks so
        // large pieces open calm while single-track buses & direct-to-master tracks stay visible.
        let mut collapsed_buses = BTreeSet::new();
        if topo.tracks.len() > 12 {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for tr in &topo.tracks {
                *counts.entry(tr.output_bus.as_str()).or_default() += 1;
            }
            for (bus_id, cnt) in counts {
                if bus_id != "master" && cnt >= 2 {
                    collapsed_buses.insert(bus_id.to_owned());
                }
            }
        }

        let mut collapsed_source_groups = BTreeSet::new();
        collapsed_source_groups.insert("std".to_owned());
        collapsed_source_groups.insert("packs".to_owned());

        let default_source =
            pick_default_source_path(&ws, project_root.as_deref(), compile_target_path.as_deref());

        let first_sec_span = topo.spine.sections.first().map(|s| s.span);
        let vocals = extract_vocals(&ws, &topo);
        let freeze_states: BTreeMap<String, FreezeStatus> = topo
            .tracks
            .iter()
            .map(|t| (t.track_id.clone(), FreezeStatus::Live))
            .collect();
        let source_stamp = SourceStamp {
            files: ws.sources.clone(),
            values: source_values_of(&strips),
        };
        let desk_worker = DeskWorker::inline(DeskWorkerCore::new(
            project_root.clone(),
            compile_target_path.clone(),
            None,
            Some(source_stamp),
        ));

        let mut st = Self {
            workspace: ws,
            topology: topo,
            revision: if project_root.is_some() { 0 } else { 1 },
            source_generation: 0,
            audition: LiveAudition::default(),
            project_root,
            compile_target_path,
            primary_library_root: None,
            telemetry,
            viewport: (1680.0, 980.0),
            silent,
            playing: false,
            looping: false,
            loop_span: None,
            follow_playhead: true,
            follow_paused_by_scroll: false,
            selection: Selection {
                tracks: vec![selected_track],
                bars: None,
            },
            camera: ArrangementCamera::default(),
            lane_zoom_level: 1,
            lane_heights: BTreeMap::new(),
            lane_heights_memory: BTreeMap::new(),
            abx: AbxState::default(),
            collapsed_buses,
            bus_collapse_memory: BTreeMap::new(),
            automation_lanes,
            show_all_automation: false,
            expanded_auto_owners: BTreeSet::new(),
            selected_track,
            selected_flow_node: None,
            hovered_flow_node: None,
            inspector_expanded_all: BTreeSet::new(),
            sketch_baseline_notes: sketch_build.roll.notes.clone(),
            pending_stage_drafts: HashMap::new(),
            sketch: sketch_build.roll,
            sketch_drafts: HashMap::new(),
            keyboard,
            qwerty_armed: false,
            noodle: NoodleBuffer::default(),
            score_muted_tracks: BTreeSet::new(),
            noodle_replay_marquee: None,
            noodle_replay_progress: None,
            notes: Vec::new(),
            requests: Vec::new(),
            answers: Vec::new(),
            changes: Vec::new(),
            strips,
            timeline_clips,
            timeline_clips_by_track,
            bus_groups,
            clip_contours,
            track_pitch_ranges,
            drum_tracks,
            vocals,
            synthesizing_vocals: false,
            pending_vocal_audio: None,
            node_cpu_pct: BTreeMap::new(),
            measured_cpu_pct: BTreeMap::new(),
            freeze_states,
            frozen_strips: BTreeMap::new(),
            gates_report: None,
            gates_stale: false,
            playback_source_mode: PlaybackSourceMode::default(),
            bounce_history: Vec::new(),
            suggest_bounce_prompt: false,
            bounce_mix_stale: false,
            active_provenance_lines: BTreeMap::new(),
            provenance_exact: false,
            provenance_version: 0,
            audio_backend: AudioBackend::default(),
            render_play_active: false,
            render_play_revision: None,
            bg_jobs: BTreeMap::new(),
            bg_job_errors: Vec::new(),
            next_bg_job_id: 0,
            pending_compile_seq: 0,
            compile_worker: None,
            pending_switch_target: None,
            is_compatible_switch: false,
            previous_target_path: None,
            loading_seq: None,
            pending_source_load: None,
            queued_source_load: None,
            compile_diagnostics: Vec::new(),
            failed_library_targets: HashMap::new(),
            compile_banner: None,
            error_before_compile: None,
            library_scanning: false,
            loading_piece_label: None,
            engine_loading_piece: None,
            play_when_ready: false,
            pending_initial_target: None,
            library_query,
            library_scan_seq: 0,
            library_scan_cancel: None,
            library_watcher: None,
            scan_on_start: false,
            awaiting_library_target: false,
            active_spine,
            switch_origin: None,
            fast_null_sink: false,
            library,
            auto_follow: true,
            perfect_seek: false,
            pending_workspace: None,
            source_values_before_refresh: SourceValues::new(),
            live,
            collab_store_error: None,
            collab_unreadable: Vec::new(),
            last_status: theme::sanitize_status_text(&status),
            error_banner: None,
            last_telemetry_seq: 0,
            last_chord_sync: last_chord,
            last_section_sync: last_section,
            last_auto_readout_hash: 0,
            last_inspector_vocal_phrase: None,
            drag_origin_tick: None,
            sketch_view: SketchView {
                section_id: sketch_build.section_id,
                window_bars: 4,
                highlight: SketchHighlight::Off,
                draw_mode: false,
                empty_reason: sketch_build.empty_reason,
                notice: sketch_build.notice,
                requested_span: sketch_build.requested_span,
                pinned_notice: None,
                kept_draft_target: None,
                track_picker_open: false,
                camera: ArrangementCamera::default(),
                scroll_y: 0.0,
                scroll_needs_center: true,
                marquee: None,
                marquee_base: Vec::new(),
            },
            review: ReviewDrafts {
                note_draft: TextEdit::new(""),
                note_scope_bars: first_sec_span,
                note_scope_track: Some(selected_track),
                note_scope_cleared: false,
                answer_comment: TextEdit::new(""),
                expanded_request_idx: 0,
                pending_request_choice: None,
                confirm_unauditioned_req: None,
                auditioned_requests: BTreeSet::new(),
            },
            services: DeskServices {
                midi_input_request: None,
                midi_input: None,
                midi_router: MidiInputRouter::default(),
                midi_ignored: 0,
                audio_scheduling: RealtimeScheduling::NotRequested,
                daemon_config: None,
                daemon: None,
                daemon_attach_seq: 0,
                daemon_restarting: false,
                compile_session: new_compile_session(),
                telemetry_region: TelemetryRegion::Off,
                bg_jobs: BgJobChannel::default(),
                desk_worker,
                desk_jobs_in_flight: 0,
                desk_progress: None,
                engine: None,
                watcher: None,
                collab_scanner: None,
                waker: DeskWaker(None),
            },
            shell: ShellView {
                stage: Stage::Timeline,
                dock: None,
                rail: None,
                keys_open: false,
                dock_ratio: 0.46,
                dock_maximized: false,
                drawer_width_override: None,
                show_key_hints: true,
                show_shortcuts_popup: false,
                show_engine_popover: false,
                show_diagnostics_popover: false,
                diagnostics_tab: DiagnosticsTab::Diagnostics,
                library_tab: LibraryTab::Pieces,
                flow_mode: FlowMode::List,
                flow_sort: FlowSort::Routing,
                flow_drill: FlowDrill::Piece,
                mix_filter: MixFilter::All,
                review_tab: ReviewTab::ToAnswer,
                source_tab: SourceTab::Source,
                source_follow_playhead: false,
                source_file_path: default_source,
                source_focus_line: None,
                collapsed_source_groups,
            },
        };
        st.init_audio_source();
        st.sync_live_bindings();
        st
    }

    /// Start the live audio engine and file watcher.
    pub fn start_runtime(&mut self, waker: Option<Waker>, fast_null_sink: bool) {
        self.services.waker = DeskWaker(waker.clone());
        self.fast_null_sink = fast_null_sink;
        let scan = std::mem::take(&mut self.scan_on_start);
        if let Some(initial_target) = self.pending_initial_target.take() {
            self.open_piece_path(&initial_target);
            if scan {
                self.refresh_library();
            }
            return;
        }
        if scan {
            self.refresh_library();
            if self.awaiting_library_target {
                return;
            }
        }
        if self.services.engine.is_none() {
            match EngineHandle::start(
                self.workspace.clone(),
                self.playhead_tick(),
                self.silent,
                fast_null_sink,
                waker.clone(),
            ) {
                Ok(handle) => {
                    handle.send(EngineCmd::SetSeekMode(self.seek_mode()));
                    handle.send(EngineCmd::SetLooping(self.looping));
                    handle.send(EngineCmd::SetLoop(self.loop_span));
                    let mix = compute_live_mix_state(self.mix_reference_topology(), &self.strips);
                    handle.send(EngineCmd::SetAllMix {
                        overrides: mix.overrides,
                        muted_edges: mix.muted_edges,
                    });
                    if handle.is_load_pending() {
                        self.loading_seq = Some(handle.latest_load_seq());
                        self.engine_loading_piece =
                            Some(self.target_label(self.compile_target_path.as_deref()));
                    }
                    let rate = handle.sample_rate();
                    if rate != self.telemetry.sample_rate {
                        self.telemetry.sample_rate = rate;
                        self.restore_freeze_cache();
                    }
                    if self.loading_seq.is_none() {
                        handle.send(EngineCmd::SetFrozenInputs(self.frozen_input_slots()));
                    }
                    self.services.engine = Some(handle);
                }
                Err(e) => {
                    self.report_bg_job_error(
                        None,
                        BgJobKind::Engine,
                        format!("Audio engine error: {e}"),
                    );
                }
            }
        }
        self.restart_watcher(waker.clone());
        self.ensure_midi_input(waker);
    }

    pub fn restart_watcher(&mut self, waker: Option<Waker>) {
        self.services.watcher = None;
        self.services.collab_scanner = None;
        // A new piece (or a restart) starts a new compile session for the watcher and the
        // desk worker to share.
        self.services.compile_session = new_compile_session();
        self.start_daemon_attach();
        if let Some(root) = &self.project_root
            && root.is_dir()
        {
            let target = self
                .compile_target_path
                .clone()
                .unwrap_or_else(|| root.clone());
            if let Ok(w) = WorkspaceWatcher::start_with_session(
                root.clone(),
                target,
                self.workspace.sources.clone(),
                waker.clone(),
                self.services.compile_session.clone(),
            ) {
                self.services.watcher = Some(w);
            }
            match CollabScanner::start(root.clone(), COLLAB_RESCAN_INTERVAL, waker) {
                Ok(scanner) => self.services.collab_scanner = Some(scanner),
                Err(e) => self.set_error(format!("Collaboration rescan unavailable: {e}")),
            }
        }
        self.rebuild_desk_worker(true);
    }

    /// Replace the desk worker with one for the current project, compile target and shown
    /// source: on its own thread when `threaded`, else inline. Results of the previous
    /// worker that are still on their way are ignored.
    pub fn rebuild_desk_worker(&mut self, threaded: bool) {
        let core = DeskWorkerCore::new(
            self.project_root.clone(),
            self.compile_target_path.clone(),
            self.services.collab_scanner.clone(),
            Some(SourceStamp {
                files: self.workspace.sources.clone(),
                values: source_values_of(&self.strips),
            }),
        )
        .with_daemon(
            self.services.daemon.clone(),
            self.services.daemon_config.clone(),
        )
        .with_compile_session(self.services.compile_session.clone());
        self.services.desk_jobs_in_flight = 0;
        self.services.desk_progress = None;
        if !threaded {
            self.services.desk_worker = DeskWorker::inline(core);
            return;
        }
        let rebuilt = DeskWorker::start_thread(
            core,
            self.services.bg_jobs.sender(),
            self.services.waker.0.clone(),
        );
        match rebuilt {
            Ok(worker) => self.services.desk_worker = worker,
            Err(e) => {
                // Without a thread the desk still works, only with these on the UI thread.
                let core = DeskWorkerCore::new(
                    self.project_root.clone(),
                    self.compile_target_path.clone(),
                    self.services.collab_scanner.clone(),
                    None,
                )
                .with_daemon(
                    self.services.daemon.clone(),
                    self.services.daemon_config.clone(),
                )
                .with_compile_session(self.services.compile_session.clone());
                self.services.desk_worker = DeskWorker::inline(core);
                self.set_error(format!(
                    "Could not start the desk worker, applying on the UI thread: {e}"
                ));
            }
        }
    }

    /// Send `cmd` to the desk worker and take in its results (at once when it runs
    /// inline). `progress` is the status line to show until a threaded worker answers.
    pub(crate) fn send_desk_command(&mut self, cmd: DeskCommand, progress: Option<&str>) {
        let staged_ulid = match &cmd {
            DeskCommand::StageRecord { record } => Some(record.ulid.clone()),
            _ => None,
        };
        match self.services.desk_worker.submit(cmd) {
            Ok(Some(replies)) => self.ingest_desk_replies(replies),
            Ok(None) => {
                self.services.desk_jobs_in_flight += 1;
                if let Some(text) = progress {
                    self.services.desk_progress = Some(text.to_owned());
                }
            }
            Err(e) => {
                if let Some(ulid) = staged_ulid {
                    self.fail_sketch_stage(&ulid);
                }
                self.set_error(format!("Edit not saved: {e}"));
            }
        }
    }

    /// `true` while the desk worker still owes results.
    pub fn desk_worker_busy(&self) -> bool {
        self.services.desk_jobs_in_flight > 0
    }

    /// Block until the desk worker has answered every command sent so far and its results
    /// are taken in (headless tests and checks). Returns `false` on timeout.
    pub fn wait_for_desk_worker(&mut self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            self.poll_background_jobs();
            if !self.desk_worker_busy() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn ingest_desk_message(&mut self, msg: DeskMessage) {
        match msg {
            DeskMessage::Progress { generation, text } => {
                if generation == self.services.desk_worker.generation() {
                    self.services.desk_progress = Some(text);
                }
            }
            DeskMessage::Finished {
                generation,
                replies,
            } => {
                if generation != self.services.desk_worker.generation() {
                    for reply in replies {
                        match reply {
                            DeskReply::Staged { record, .. } => {
                                self.acknowledge_sketch_stage(&record)
                            }
                            DeskReply::StoreFailed {
                                staged_ulid: Some(ulid),
                                ..
                            } => {
                                self.fail_sketch_stage(&ulid);
                            }
                            _ => {}
                        }
                    }
                    return;
                }
                self.services.desk_jobs_in_flight =
                    self.services.desk_jobs_in_flight.saturating_sub(1);
                if self.services.desk_jobs_in_flight == 0 {
                    self.services.desk_progress = None;
                }
                self.ingest_desk_replies(replies);
            }
        }
    }

    fn ingest_desk_replies(&mut self, replies: Vec<DeskReply>) {
        for reply in replies {
            self.ingest_desk_reply(reply);
        }
    }

    fn ingest_desk_reply(&mut self, reply: DeskReply) {
        match reply {
            DeskReply::Staged {
                record,
                replaced,
                revision,
            } => {
                self.acknowledge_sketch_stage(&record);
                if let Some(rev) = revision {
                    self.revision = rev;
                }
                let summary = record.summary.clone();
                let card = ChangeCard::from_record(*record);
                let control = single_param_control(&card.record);
                let existing = self.changes.iter().position(|c| {
                    replaced.as_deref() == Some(c.record.ulid.as_str())
                        || (control.is_some() && single_param_control(&c.record) == control)
                });
                match existing {
                    Some(idx) => self.changes[idx] = card,
                    None => self.changes.push(card),
                }
                self.set_status(if control.is_none() {
                    format!("Attached sketch edit: {summary}")
                } else {
                    format!("Staged edit: {summary}")
                });
            }
            DeskReply::Withdrawn { ulids, reset } => {
                // A reset leaves the control with no pending record, whichever record the
                // card held (it may have been rebased elsewhere into the one withdrawn).
                let gone = |c: &ChangeCard| {
                    ulids.contains(&c.record.ulid)
                        || (reset.is_some() && single_param_control(&c.record) == reset)
                };
                let removed: Vec<ChangeCard> =
                    self.changes.iter().filter(|c| gone(c)).cloned().collect();
                self.changes.retain(|c| !gone(c));
                match reset {
                    Some((node_path, param_id)) => {
                        self.set_status(format!("{node_path} {param_id} reset to source"));
                    }
                    None => {
                        for card in &removed {
                            self.restore_controls_to_source(&card.record);
                        }
                        if let Some(card) = removed.first() {
                            self.set_status(format!("Discarded {}", card.record.summary));
                        }
                    }
                }
            }
            DeskReply::StoreFailed {
                what,
                error,
                snapshot,
                staged_ulid,
            } => {
                if let Some(ulid) = staged_ulid {
                    self.fail_sketch_stage(&ulid);
                }
                // Show what is really pending rather than what we assumed, then say what failed.
                if let Some(snap) = snapshot {
                    self.apply_collab_snapshot(snap);
                }
                self.set_error(format!("{what}: {error}"));
            }
            DeskReply::Applied(outcome) => self.ingest_apply_outcome(*outcome),
            DeskReply::Rebased { result, snapshot } => {
                if let Some(snap) = snapshot {
                    self.apply_collab_snapshot(snap);
                }
                match result {
                    Ok((rebased, conflicts)) => self.set_status(format!(
                        "Updated {rebased} edit(s), {conflicts} conflict(s)"
                    )),
                    Err(e) => self.set_error(format!("Update failed: {e}")),
                }
            }
            DeskReply::SourceRefreshed { source, cause } => {
                let why = match cause {
                    RefreshCause::AppliedElsewhere => {
                        format!(
                            "Source updated by an apply elsewhere (Revision {})",
                            self.revision
                        )
                    }
                    RefreshCause::ChangedBeforeStaging => "Source changed on disk".to_owned(),
                };
                self.refresh_source_values(&source.strips);
                if self.auto_follow {
                    self.install_prepared_source(*source, false, false, why);
                } else {
                    self.pending_workspace = Some(source);
                    self.set_status(format!("{why} · click Update to load"));
                }
            }
            DeskReply::NoteWritten(record) => {
                // Keep anything typed since the note was sent.
                if self.review.note_draft.text.trim() == record.body {
                    self.review.note_draft = TextEdit::new("");
                }
                if !self.notes.iter().any(|n| n.ulid == record.ulid) {
                    self.notes.insert(0, *record);
                }
                self.set_status("Saved note");
            }
            DeskReply::AnswerWritten(answer) => {
                // Keep anything typed since the answer was sent.
                if self.review.answer_comment.text.trim() == answer.comment.as_deref().unwrap_or("")
                {
                    self.review.answer_comment = TextEdit::new("");
                }
                let candidate = answer.chosen_candidate_id.clone().unwrap_or_default();
                if !self.answers.iter().any(|a| a.ulid == answer.ulid) {
                    self.answers.push(*answer);
                }
                self.set_status(format!("Sent answer: {candidate}"));
            }
            DeskReply::SourceRefreshFailed { error, cause } => {
                let what = match cause {
                    RefreshCause::AppliedElsewhere => "The source changed by an apply elsewhere",
                    RefreshCause::ChangedBeforeStaging => "The source changed on disk",
                };
                self.set_error(format!("{what} no longer compiles: {error}"));
            }
        }
    }

    fn ingest_apply_outcome(&mut self, out: crate::desk_worker::ApplyOutcome) {
        if let Some(rev) = out.applied.last().map(|(_, _, rev)| *rev)
            && !out.in_memory
        {
            self.revision = rev;
        }
        if out.in_memory {
            self.revision += out.applied.len() as u64;
            self.changes
                .retain(|c| !out.applied.iter().any(|(u, _, _)| *u == c.record.ulid));
        }
        if let Some(snap) = out.snapshot {
            self.apply_collab_snapshot(snap);
        }
        if let Some(err) = out.error {
            self.set_error(err);
            return;
        }
        let status = match (out.batch, out.applied.as_slice()) {
            (true, applied) => format!("Applied {} mix edit(s) to source", applied.len()),
            (false, [(_, summary, rev)]) => {
                let rev = if out.in_memory { self.revision } else { *rev };
                let mut status = format!("Applied {summary} (Revision {rev})");
                if out.conflicts > 0 {
                    status.push_str(&format!(" · {} conflict(s)", out.conflicts));
                }
                status
            }
            (false, _) => String::new(),
        };
        match out.source {
            Some(Ok(source)) => self.install_prepared_source(*source, false, false, status),
            Some(Err(first)) => self.set_error(format!(
                "{status}, but the source no longer compiles: {first}"
            )),
            None if !out.applied.is_empty() => self.set_status(status),
            None => {}
        }
        // Banners after the status the install wrote, so they stay visible.
        if let Some(e) = out.rebase_error {
            self.set_error(format!("Update of remaining edits failed: {e}"));
        }
        if let Some((_, first)) = out.failed.first() {
            if out.batch {
                self.set_error(format!(
                    "Applied {} mix edit(s); {} failed: {first}",
                    out.applied.len(),
                    out.failed.len()
                ));
            } else {
                self.set_error(format!("Apply to source failed: {first}"));
            }
        }
    }

    /// Take the source values (the values a move is staged from and a reset returns to) of
    /// a recompiled source onto the strips the desk shows.
    fn refresh_source_values(&mut self, fresh: &[StripInfo]) {
        for strip in &mut self.strips {
            let Some(new) = fresh
                .iter()
                .find(|s| s.id == strip.id && s.is_bus == strip.is_bus)
            else {
                continue;
            };
            // The first refresh since the last install keeps the value the fader was installed
            // with, which tells an untouched fader from a moved one at the next install.
            self.source_values_before_refresh
                .entry((strip.id.clone(), "gain_db".into()))
                .or_insert(strip.default_gain_db);
            self.source_values_before_refresh
                .entry((strip.id.clone(), "pan".into()))
                .or_insert(strip.default_pan);
            strip.default_gain_db = new.default_gain_db;
            strip.default_pan = new.default_pan;
            for p in &mut strip.params {
                if let Some(np) = new
                    .params
                    .iter()
                    .find(|np| np.node_path == p.node_path && np.param_id == p.param_id)
                {
                    p.default_value = np.default_value;
                }
            }
        }
    }

    /// Return the controls a discarded record moved to the source value the desk shows.
    fn restore_controls_to_source(&mut self, record: &ChangeRecord) {
        let mut mix_changed = false;
        for m in &record.mutations {
            let ChangeMutation::Param(op) = m else {
                continue;
            };
            for strip in &mut self.strips {
                if strip.id == op.node_path && op.param_id == "gain_db" {
                    strip.gain_db = strip.default_gain_db;
                    mix_changed = true;
                } else if strip.id == op.node_path && op.param_id == "pan" {
                    strip.pan = strip.default_pan;
                    mix_changed = true;
                }
                for p in &mut strip.params {
                    if p.node_path == op.node_path && p.param_id == op.param_id {
                        mix_changed |= p.value != p.default_value;
                        p.value = p.default_value;
                        p.normalized = param_to_norm(p.value, p.scale);
                        p.formatted = format_param_value(p.value, p.scale);
                        if let Some(eng) = &self.services.engine {
                            eng.send(EngineCmd::SetDeviceParam {
                                node_id: p.node_id,
                                param: p.param_idx,
                                value: p.value,
                            });
                        }
                    }
                }
            }
        }
        if mix_changed {
            self.audio_mix_changed();
            self.push_live_mix();
        }
    }

    pub fn shutdown(&mut self) {
        self.compile_worker = None;
        self.library_watcher = None;
        if let Some(cancel) = self.library_scan_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.cancel_bg_jobs_except(None);
        let _ = self.services.midi_router.release_all();
        self.services.midi_input = None;
        if let Some(eng) = self.services.engine.take() {
            eng.shutdown();
        }
        self.services.watcher = None;
        self.services.collab_scanner = None;
        // Ends the worker thread once the command it is running (if any) finishes.
        self.rebuild_desk_worker(false);
    }

    pub fn seek_mode(&self) -> SeekMode {
        if self.perfect_seek {
            SeekMode::Exact
        } else {
            SeekMode::PreRoll
        }
    }

    /// Switches between exact and pre-roll seeks; the engine keeps the mode across reloads.
    pub fn set_perfect_seek(&mut self, on: bool) {
        self.perfect_seek = on;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetSeekMode(self.seek_mode()));
        }
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.last_status = theme::sanitize_status_text(&msg.into());
    }

    pub fn set_error(&mut self, msg: impl Into<String>) {
        let clean = theme::sanitize_status_text(&msg.into());
        self.last_status = clean.clone();
        self.error_banner = Some(clean);
    }

    pub fn dismiss_error(&mut self) {
        self.error_banner = None;
        self.compile_banner = None;
        self.error_before_compile = None;
    }

    /// Reload `.muzdesk/{notes,requests,answers,changes}` from disk on the calling thread.
    /// Returns `true` when any collaboration record, revision, or ABX label changed.
    ///
    /// The periodic rescan does not use this: it runs on [`CollabScanner`] and is ingested
    /// by [`Self::apply_collab_snapshot`]. This is for load time and for right after an
    /// action of ours changed the store.
    pub fn reload_collaboration_from_disk(&mut self, repo_root: &Path) -> bool {
        match load_collab_snapshot(repo_root) {
            Some(snap) => self.apply_collab_snapshot(snap),
            None => false,
        }
    }

    /// Ingest one read of `.muzdesk/`. The store's revision and its pending change list
    /// replace ours, so applied and superseded records never come back as cards.
    /// Returns `true` when anything visible changed.
    pub fn apply_collab_snapshot(&mut self, snap: CollabSnapshot) -> bool {
        let mut changed = false;
        let mut applied_elsewhere = false;
        match snap.store {
            Ok(view) => {
                self.collab_store_error = None;
                if self.revision != view.revision {
                    // Our own applies set the revision before their snapshot arrives, so a
                    // revision ahead of ours is an apply made elsewhere: the source values
                    // the desk shows (and stages moves from) may be stale.
                    applied_elsewhere = view.revision > self.revision;
                    self.revision = view.revision;
                    changed = true;
                }
                let new_changes: Vec<ChangeCard> = view
                    .pending_changes
                    .into_iter()
                    .map(ChangeCard::from_record)
                    .collect();
                if self.changes != new_changes {
                    self.changes = new_changes;
                    changed = true;
                }
            }
            Err(err) => {
                if self.collab_store_error.as_ref() != Some(&err) {
                    self.set_error(format!(
                        "Collaboration store unreadable ({:?}): {}",
                        err.stage, err.detail
                    ));
                    self.collab_store_error = Some(err);
                    changed = true;
                }
            }
        }
        if self.collab_unreadable != snap.unreadable {
            if let Some(first) = snap.unreadable.first() {
                self.set_error(format!(
                    "{} collaboration record file(s) could not be read, first {}",
                    snap.unreadable.len(),
                    first.display()
                ));
            }
            self.collab_unreadable = snap.unreadable;
            changed = true;
        }
        if self.notes != snap.notes {
            self.notes = snap.notes;
            changed = true;
        }
        if let Some(req) = snap
            .requests
            .get(self.review.expanded_request_idx)
            .or_else(|| snap.requests.first())
        {
            if let Some(a) = req.candidates.first()
                && self.abx.label_a != a.label
            {
                self.abx.label_a = a.label.clone();
                changed = true;
            }
            if let Some(b) = req.candidates.get(1)
                && self.abx.label_b != b.label
            {
                self.abx.label_b = b.label.clone();
                changed = true;
            }
        }
        if self.requests != snap.requests {
            self.requests = snap.requests;
            changed = true;
        }
        if self.answers != snap.answers {
            self.answers = snap.answers;
            changed = true;
        }
        if applied_elsewhere && self.project_root.is_some() {
            self.send_desk_command(
                DeskCommand::RefreshSource {
                    cause: RefreshCause::AppliedElsewhere,
                },
                None,
            );
        }
        changed
    }

    /// Ingest the newest snapshot the background scanner has read, if one arrived.
    /// Touches no files. Returns `true` when anything visible changed.
    pub fn ingest_collab_scans(&mut self) -> bool {
        match self
            .services
            .collab_scanner
            .as_ref()
            .and_then(CollabScanner::take_latest)
        {
            Some(snap) => self.apply_collab_snapshot(snap),
            None => false,
        }
    }

    /// Returns `true` while switching/opening a piece is still compiling `.mz` or
    /// loading instruments/samples on the background audio loader thread.
    pub fn is_piece_loading(&self) -> bool {
        self.loading_piece_label.is_some() || self.engine_loading_piece.is_some()
    }

    /// `(target_piece_name, stage_description)` when a piece switch or initial load is in flight.
    pub fn piece_loading_summary(&self) -> Option<(String, &'static str)> {
        if let Some(lbl) = &self.loading_piece_label {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                return Some((trimmed.to_owned(), "Compiling source…"));
            }
        }
        if let Some(lbl) = &self.engine_loading_piece {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                return Some((trimmed.to_owned(), "Loading instruments & audio…"));
            }
        }
        None
    }

    pub fn target_label(&self, path: Option<&Path>) -> String {
        crate::library_tree::active_target_display(
            &self.library.entries,
            None,
            path,
            &self.topology.piece_name,
        )
        .0
    }

    /// Cancel an in-flight piece switch, ignoring its pending compile result and restoring
    /// the previous piece's transport state.
    pub fn cancel_piece_switch(&mut self) {
        if self.loading_piece_label.is_some() {
            self.queued_source_load = None;
            self.pending_compile_seq = self.pending_compile_seq.wrapping_add(1);
            self.loading_piece_label = None;
            self.pending_switch_target = None;
            self.is_compatible_switch = false;
            self.play_when_ready = false;
            let resume = self
                .switch_origin
                .take()
                .is_some_and(|origin| origin.playing);
            if resume && !self.playing {
                self.play();
            }
            self.set_status("Cancelled piece switch");
        } else if self.engine_loading_piece.is_some()
            && let (Some(engine), Some(seq)) = (&self.services.engine, self.loading_seq)
            && matches!(
                self.pending_source_load,
                Some(PendingSourceLoad::Switch { .. })
            )
        {
            engine.cancel_load(seq);
        }
    }

    fn begin_piece_switch(&mut self, path: &Path) {
        self.queued_source_load = None;
        self.poll_source_load();
        if let (Some(engine), Some(seq)) = (&self.services.engine, self.loading_seq)
            && self.pending_source_load.is_some()
        {
            engine.cancel_load(seq);
        }
        self.awaiting_library_target = false;
        self.library.cursor_moved_during_switch = false;
        let same_spine = self
            .active_spine
            .as_ref()
            .is_some_and(|spine| target_spine(path).as_ref() == Some(spine));
        let same_project = same_piece_root(self.compile_target_path.as_deref(), path);
        // Revision bar maps are checked after compile. The active graph can continue
        // playing while that check is in flight.
        self.is_compatible_switch = same_spine || same_project;
        let origin = self.switch_origin.unwrap_or_else(|| SwitchOrigin {
            tick: self.playhead_tick(),
            playing: self.playing || self.play_when_ready,
        });
        if self.playing && !self.is_compatible_switch {
            self.pause();
        }
        self.switch_origin = Some(origin);
        self.cancel_bg_job_kind(&BgJobKind::Gates);
        self.cancel_bg_job_kind(&BgJobKind::Bounce);
        self.pending_switch_target = Some(path.to_path_buf());
        self.panic_audition();
        self.play_when_ready |= self.is_compatible_switch && origin.playing && !self.playing;
    }

    /// Open a target on the serial compile worker. A newer request replaces queued work.
    pub fn open_piece_path(&mut self, path: &Path) {
        let path = crate::library::canonical_target(path);
        self.begin_piece_switch(&path);
        self.pending_compile_seq = self.pending_compile_seq.wrapping_add(1);
        let label = self.target_label(Some(&path));
        self.loading_piece_label = Some(label.clone());
        self.set_status(format!("Compiling {label}…"));

        let result = (|| -> std::io::Result<()> {
            if self.compile_worker.is_none() {
                self.compile_worker = Some(CompileWorker::start(self.services.bg_jobs.sender())?);
            }
            self.compile_worker
                .as_ref()
                .unwrap()
                .0
                .send(CompileRequest {
                    seq: self.pending_compile_seq,
                    path: path.clone(),
                    waker: self.services.waker.0.clone(),
                })
                .map_err(|err| std::io::Error::other(err.to_string()))
        })();
        if let Err(err) = result {
            self.compile_worker = None;
            let diagnostic = compile_worker_error(&path, err.to_string());
            self.fail_piece_switch(path, vec![diagnostic]);
        }
    }

    pub fn switch_to_previous_target(&mut self) {
        if let Some(path) = self.previous_target_path.clone() {
            self.open_piece_path(&path);
        }
    }

    /// Synchronous piece open kept for deterministic unit tests and headless CLI checks.
    pub fn open_piece_path_sync(&mut self, path: &Path) {
        let path = crate::library::canonical_target(path);
        self.begin_piece_switch(&path);
        self.pending_compile_seq = self.pending_compile_seq.wrapping_add(1);
        match CompileWorker::compile(&path) {
            Ok(piece) => {
                self.queue_open_piece(&path, *piece);
                let deadline = std::time::Instant::now() + Duration::from_secs(8);
                while matches!(
                    self.pending_source_load,
                    Some(PendingSourceLoad::Switch { .. })
                ) && std::time::Instant::now() < deadline
                {
                    self.poll_background_jobs();
                    if self.pending_source_load.is_some() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
            Err(diags) => self.fail_piece_switch(path, diags),
        }
    }

    fn fail_piece_switch(&mut self, path: PathBuf, diagnostics: Vec<Diagnostic>) {
        let label = self
            .loading_piece_label
            .take()
            .unwrap_or_else(|| self.target_label(Some(&path)));
        self.pending_switch_target = None;
        self.is_compatible_switch = false;
        let resume = self
            .switch_origin
            .take()
            .is_some_and(|origin| origin.playing);
        self.play_when_ready = false;
        if resume && !self.playing {
            self.play();
        }
        let message = diagnostics
            .first()
            .map(|diag| diag.message.clone())
            .unwrap_or_default();
        self.failed_library_targets
            .insert(path, diagnostics.clone());
        self.set_compile_error(diagnostics, format!("Could not load {label}: {message}"));
    }

    fn set_compile_error(&mut self, diagnostics: Vec<Diagnostic>, banner: String) {
        self.compile_diagnostics = diagnostics;
        if self.error_banner != self.compile_banner {
            self.error_before_compile = self.error_banner.clone();
        }
        self.set_error(banner);
        self.compile_banner = self.error_banner.clone();
    }

    fn clear_compile_error(&mut self) {
        self.compile_diagnostics.clear();
        let previous = self.error_before_compile.take();
        if self
            .compile_banner
            .take()
            .is_some_and(|banner| self.error_banner.as_ref() == Some(&banner))
        {
            self.error_banner = previous;
        }
        if let Some(path) = &self.compile_target_path {
            self.failed_library_targets.remove(path);
        }
    }

    fn queue_open_piece(&mut self, path: &Path, mut piece: CompiledPiece) {
        if self.pending_source_load.is_some() {
            self.queued_source_load = Some(PendingSourceLoad::Switch {
                path: path.to_path_buf(),
                piece: Box::new(piece),
            });
            return;
        }
        let switching_piece = self.compile_target_path.as_deref() != Some(path);
        let keep_position = self.can_keep_switch_position(path, &piece.source);
        self.is_compatible_switch = keep_position;
        if !keep_position && self.playing {
            let queued = self.play_when_ready;
            let origin = self.switch_origin;
            self.pause();
            self.switch_origin = origin;
            self.play_when_ready = queued;
        }
        if self.services.engine.is_none() {
            self.finish_open_piece(path, piece, !keep_position);
            return;
        }
        self.queue_source_load(&mut piece.source, !keep_position, switching_piece);
        self.pending_source_load = Some(PendingSourceLoad::Switch {
            path: path.to_path_buf(),
            piece: Box::new(piece),
        });
        self.loading_piece_label = None;
        self.engine_loading_piece = Some(self.target_label(Some(path)));
    }

    fn can_keep_switch_position(&self, path: &Path, source: &PreparedSource) -> bool {
        let shared_spine = source.local_spine.is_some() && self.active_spine == source.local_spine;
        (shared_spine || same_piece_root(self.compile_target_path.as_deref(), path))
            && compatible_bars(&self.topology.spine, &source.topology.spine)
    }

    fn finish_open_piece(&mut self, path: &Path, piece: CompiledPiece, reset_playhead: bool) {
        let CompiledPiece {
            source,
            collaboration,
        } = piece;
        let status = format!("Loaded {}", source.topology.piece_name);
        let old_target = self.compile_target_path.clone();
        let switching_piece = old_target.as_deref() != Some(path);
        if switching_piece {
            if let Some(eng) = &self.services.engine
                && self.abx.compare_active
            {
                eng.send(EngineCmd::SetAbxCompareActive(false));
            }
            self.sync_sketch_draft();
            self.sketch_view.kept_draft_target =
                self.is_sketch_dirty().then(|| old_target.clone()).flatten();
            // The old roll remains installed until the new topology is ready.
            self.sketch_baseline_notes.clone_from(&self.sketch.notes);
            self.bus_collapse_memory
                .insert(old_target.clone(), self.collapsed_buses.clone());
            self.lane_heights_memory
                .insert(old_target.clone(), self.lane_heights.clone());
            self.previous_target_path = old_target;
            self.cancel_bg_jobs_except(None);
            self.render_play_active = false;
            self.render_play_revision = None;
            self.abx = AbxState::default();
            self.notes.clear();
            self.requests.clear();
            self.answers.clear();
            self.changes.clear();
            self.collab_store_error = None;
            self.collab_unreadable.clear();
            self.revision = 0;
        }
        if reset_playhead {
            self.switch_origin = None;
        }
        self.project_root = Some(source.workspace.root_dir.clone());
        self.compile_target_path = Some(path.to_path_buf());
        self.library.activate(path);
        self.loading_piece_label = None;
        self.commit_prepared_source(source, reset_playhead, switching_piece, status);
        self.switch_origin = None;
        if let Some(snap) = collaboration {
            self.apply_collab_snapshot(snap);
        }
        if self.services.engine.is_none() {
            self.start_runtime(self.services.waker.0.clone(), self.fast_null_sink);
        } else {
            self.restart_watcher(self.services.waker.0.clone());
        }
        if self.engine_loading_piece.is_none() {
            self.finish_switch_load();
        }
    }

    fn finish_switch_load(&mut self) {
        self.pending_switch_target = None;
        self.is_compatible_switch = false;
        if std::mem::take(&mut self.play_when_ready) {
            self.play();
        }
    }

    fn poll_source_load(&mut self) -> bool {
        let (Some(seq), Some(engine)) = (self.loading_seq, self.services.engine.clone()) else {
            return false;
        };
        let installed = engine.loaded_seq() == seq;
        let failed = engine.failed_load_seq() == seq;
        if !installed && !failed && engine.latest_load_seq() <= seq {
            return false;
        }
        self.loading_seq = None;
        let pending = self.pending_source_load.take();
        let label = self.engine_loading_piece.take();
        if !installed {
            self.push_bounce_playback();
            if self.loading_piece_label.is_none() && label.is_some() {
                self.pending_switch_target = None;
                self.is_compatible_switch = false;
                let resume = self
                    .switch_origin
                    .take()
                    .is_some_and(|origin| origin.playing);
                self.play_when_ready = false;
                if resume && !self.playing {
                    self.play();
                }
                if !failed {
                    self.set_status("Cancelled piece switch");
                }
            }
            engine.send(EngineCmd::SetFrozenInputs(self.frozen_input_slots()));
            self.push_live_mix();
            return true;
        }

        match pending {
            Some(PendingSourceLoad::Switch { path, piece }) => {
                let reset_playhead = !self.can_keep_switch_position(&path, &piece.source);
                // Another target can be compiling when the previous switch reaches the
                // swap boundary. Commit the installed graph while keeping that request.
                let next = self.loading_piece_label.take().map(|label| {
                    (
                        label,
                        self.pending_switch_target.take(),
                        self.switch_origin.take(),
                        self.is_compatible_switch,
                        std::mem::take(&mut self.play_when_ready),
                    )
                });
                self.finish_open_piece(&path, *piece, reset_playhead);
                if let Some((label, target, origin, compatible, play)) = next {
                    self.loading_piece_label = Some(label);
                    self.pending_switch_target = target;
                    self.switch_origin = origin;
                    self.is_compatible_switch = compatible;
                    self.play_when_ready = play;
                }
            }
            Some(PendingSourceLoad::Refresh {
                source,
                reset_playhead,
                switching_piece,
                status,
            }) => {
                self.commit_prepared_source(*source, reset_playhead, switching_piece, status);
            }
            None => {
                self.audition.use_written_source();
                self.audition.requested = None;
                engine.send(EngineCmd::SetFrozenInputs(self.frozen_input_slots()));
                if let Some(label) = label
                    && self.loading_piece_label.is_none()
                {
                    self.finish_switch_load();
                    if !self.playing {
                        self.set_status(format!("Ready · {label}"));
                    }
                }
            }
        }
        self.push_live_mix();
        self.push_bounce_playback();
        if self.playback_source_mode == PlaybackSourceMode::Bounce
            && self.playing
            && !self.render_play_active
            && self.active_bg_job_of_kind(&BgJobKind::Bounce).is_none()
        {
            self.refresh_bounce_for_mix();
        }
        true
    }

    fn start_queued_source_load(&mut self) {
        if self.pending_source_load.is_some() {
            return;
        }
        match self.queued_source_load.take() {
            Some(PendingSourceLoad::Switch { path, piece }) => self.queue_open_piece(&path, *piece),
            Some(PendingSourceLoad::Refresh {
                source,
                reset_playhead,
                switching_piece,
                status,
            }) => {
                self.install_prepared_source(*source, reset_playhead, switching_piece, status);
            }
            None => {}
        }
    }

    /// Drain background worker completions (`PieceCompiled`, `FreezeCacheDone`, `BounceDone`,
    /// `CpuMeasured`, `AbxReady`). Returns `true` when UI state changed.
    pub fn poll_background_jobs(&mut self) -> bool {
        let mut changed = self.poll_source_load();
        self.start_queued_source_load();
        if !self.library_scanning
            && self
                .library_watcher
                .as_ref()
                .is_some_and(LibraryWatcher::take_changed)
        {
            self.refresh_library();
            changed = true;
        }
        for done in self.services.bg_jobs.drain() {
            changed = true;
            match done {
                BgCompletion::LibraryScanned {
                    seq,
                    index,
                    launch,
                    watcher,
                } => {
                    if seq != self.library_scan_seq {
                        continue;
                    }
                    self.library_scan_cancel = None;
                    self.library_scanning = false;
                    let scan_again = self
                        .library_watcher
                        .as_ref()
                        .is_some_and(LibraryWatcher::take_changed);
                    self.library_watcher = watcher;
                    self.primary_library_root = launch.primary_library_root;
                    self.library
                        .install(index, self.primary_library_root.as_deref());
                    if std::mem::take(&mut self.awaiting_library_target) {
                        self.library.drawer_open |= launch.launched_on_library_dir;
                        if let Some(target) = launch.compile_target {
                            let queued = self.play_when_ready;
                            self.open_piece_path(&target);
                            self.play_when_ready |= queued;
                        } else {
                            self.loading_piece_label = None;
                            self.start_runtime(self.services.waker.0.clone(), self.fast_null_sink);
                        }
                    }
                    if let Some(target) = &self.pending_switch_target {
                        let label = self.target_label(Some(target));
                        if self.loading_piece_label.is_some() {
                            self.loading_piece_label = Some(label);
                        } else if self.engine_loading_piece.is_some() {
                            self.engine_loading_piece = Some(label);
                        }
                    }
                    if scan_again {
                        self.refresh_library();
                    }
                }
                BgCompletion::Desk(msg) => self.ingest_desk_message(msg),
                BgCompletion::DaemonAttached { seq, root, result } => {
                    if seq == self.services.daemon_attach_seq {
                        self.services.daemon_restarting = false;
                        self.finish_daemon_attach(root, result);
                    }
                }
                BgCompletion::PieceCompiled { seq, path, result } => {
                    if seq != self.pending_compile_seq {
                        continue;
                    }
                    match result {
                        Ok(piece) => self.queue_open_piece(&path, *piece),
                        Err(diags) => self.fail_piece_switch(path, diags),
                    }
                }
                BgCompletion::FreezeCacheDone { job, cut, result } => {
                    self.complete_freeze(job, cut, result);
                }
                BgCompletion::FreezeRestored { job, cut, result } => {
                    self.complete_restored_freeze(job, cut, result);
                }
                BgCompletion::GatesDone { job, result } => {
                    if self.finish_bg_job(&job).is_some() {
                        match result {
                            Ok(report) => {
                                self.gates_report = Some(report);
                                self.gates_stale = false;
                            }
                            Err(err) => self.report_bg_job_error(Some(job), BgJobKind::Gates, err),
                        }
                    }
                }
                BgCompletion::BounceDone { job, result } => {
                    self.complete_bounce(job, result);
                }
                BgCompletion::BounceArtifactLoaded {
                    job,
                    record_id,
                    rate,
                    result,
                } => {
                    self.complete_bounce_artifact(job, record_id, rate, result);
                }
                BgCompletion::CpuMeasured { job, result } => {
                    let Some(entry) = self.finish_bg_job(&job) else {
                        continue;
                    };
                    match result {
                        Ok(map) => {
                            self.measured_cpu_pct = map;
                            self.set_status("Measured per-track CPU");
                        }
                        Err(err) => self.report_bg_job_error(
                            Some(job),
                            entry.kind,
                            format!("CPU measurement failed: {err}"),
                        ),
                    }
                }
                BgCompletion::AbxReady {
                    job,
                    request_ulid,
                    offset_secs,
                    result,
                } => {
                    let Some(entry) = self.finish_bg_job(&job) else {
                        continue;
                    };
                    self.abx.active_request_ulid = request_ulid;
                    match result {
                        Ok(clips) => self.install_abx_clips(clips, offset_secs),
                        Err(err) => {
                            self.abx.clips_loaded = false;
                            self.abx.compare_active = false;
                            self.abx.disabled_reason = Some(err.clone());
                            self.report_bg_job_error(Some(job), entry.kind, err);
                        }
                    }
                }
                BgCompletion::AuditionEvaluated { key, result } => {
                    self.install_audition(key, result);
                }
                BgCompletion::VocalsSynthesized { job, result } => {
                    let Some(entry) = self.finish_bg_job(&job) else {
                        continue;
                    };
                    match result {
                        Ok(done) => {
                            self.vocals = done.vocals;
                            self.sync_live_bindings();
                            if self.services.engine.is_some() {
                                self.pending_vocal_audio = Some(done.engine_copy);
                            }
                            if done.count > 0 {
                                self.set_status(format!(
                                    "Synthesized {} vocal track(s)",
                                    done.count
                                ));
                            } else {
                                self.set_status("Vocal synthesis up to date");
                            }
                        }
                        Err(err) => self.report_bg_job_error(
                            Some(job),
                            entry.kind,
                            format!("Vocal synthesis failed: {err}"),
                        ),
                    }
                }
            }
        }
        changed |= self.poll_source_load();
        self.start_queued_source_load();
        if let Some(engine) = self.services.engine.clone() {
            while let Some(error) = engine.take_error() {
                self.report_bg_job_error(None, BgJobKind::Engine, error);
                changed = true;
            }
        }
        if self.loading_seq.is_none()
            && !self.audition.has_pending_loads()
            && let (Some(engine), Some(workspace)) =
                (&self.services.engine, self.pending_vocal_audio.take())
        {
            let mix = compute_live_mix_state(&self.topology, &self.strips);
            self.loading_seq = Some(engine.load_workspace_with_frozen(
                workspace,
                SwapMode::Gapless,
                Some(mix),
                self.frozen_inputs(),
            ));
            changed = true;
        }
        changed
    }

    /// Synthesize uncached (or all, when `fresh == true`) vocal tracks in the background,
    /// then refresh phrase cache status and hot-reload the audio engine.
    pub fn synthesize_vocals(&mut self, fresh: bool) {
        if self.synthesizing_vocals {
            return;
        }
        if !self.vocals.has_vocals() {
            self.set_status("No vocal tracks in this piece");
            return;
        }
        self.set_status(if fresh {
            "Re-synthesizing vocal tracks…"
        } else {
            "Synthesizing vocals…"
        });
        let ws = self.workspace.clone();
        let topology = self.topology.clone();
        let job = self.register_bg_job(BgJobKind::Vocals, "Synthesizing vocals".into());
        self.synthesizing_vocals = true;
        self.spawn_bg_job(
            job,
            "mz-desk-vocals",
            move |entry| {
                let count = synthesize_workspace_vocals_offline(
                    &ws,
                    DEFAULT_SAMPLE_RATE,
                    fresh,
                    &entry.cancel,
                )
                .map_err(|e| e.to_string())?;
                Ok(SynthesizedVocals {
                    count,
                    vocals: extract_vocals(&ws, &topology),
                    engine_copy: Box::new(ws),
                })
            },
            |job, result| BgCompletion::VocalsSynthesized { job, result },
        );
    }

    /// Install a compiled workspace with the current transport and mix context
    /// when the source targets are compatible.
    pub fn apply_workspace_hot(
        &mut self,
        ws: CompiledWorkspace,
        reset_playhead: bool,
        switching_piece: bool,
        status: String,
    ) {
        self.install_prepared_source(
            PreparedSource::prepare(ws),
            reset_playhead,
            switching_piece,
            status,
        );
    }

    /// Install a source prepared off the UI thread (see [`PreparedSource`]); the same
    /// rules as [`Self::apply_workspace_hot`].
    pub fn install_prepared_source(
        &mut self,
        mut prepared: PreparedSource,
        reset_playhead: bool,
        switching_piece: bool,
        status: String,
    ) {
        if self.pending_switch_target.is_some() {
            return;
        }
        if self.services.engine.is_some() {
            self.queued_source_load = None;
            self.poll_source_load();
            if let (Some(engine), Some(seq)) = (&self.services.engine, self.loading_seq)
                && self.pending_source_load.is_some()
            {
                engine.cancel_load(seq);
                self.queued_source_load = Some(PendingSourceLoad::Refresh {
                    source: Box::new(prepared),
                    reset_playhead,
                    switching_piece,
                    status,
                });
                return;
            }
            self.queue_source_load(&mut prepared, reset_playhead, switching_piece);
            self.pending_source_load = Some(PendingSourceLoad::Refresh {
                source: Box::new(prepared),
                reset_playhead,
                switching_piece,
                status,
            });
        } else {
            self.commit_prepared_source(prepared, reset_playhead, switching_piece, status);
        }
    }

    fn queue_source_load(
        &mut self,
        prepared: &mut PreparedSource,
        reset_playhead: bool,
        switching_piece: bool,
    ) {
        let engine = self.services.engine.as_ref().expect("running engine");
        let mut strips = prepared.strips.clone();
        self.preserve_strip_mix(&mut strips, switching_piece, !reset_playhead);
        let mode = if reset_playhead {
            SwapMode::Seek(ScoreTick::ZERO)
        } else if switching_piece && !self.playing {
            SwapMode::Seek(self.playhead_tick())
        } else {
            SwapMode::Gapless
        };
        let mix = compute_live_mix_state(&prepared.topology, &strips);
        self.loading_seq = Some(engine.load_workspace_with_mix(
            prepared.engine_copy.take().expect("prepared engine copy"),
            mode,
            Some(mix),
        ));
    }

    fn preserve_strip_mix(
        &self,
        new_strips: &mut [StripInfo],
        switching_piece: bool,
        keep_context: bool,
    ) {
        if !switching_piece || keep_context {
            // Preserve live mix overrides (mute/solo, and a fader or pan moved away from
            // its source value) across same-piece reloads; an untouched fader or pan follows
            // the new source value. A knob with a pending edit keeps the staged value.
            let pending: BTreeSet<ControlKey> = self
                .changes
                .iter()
                .filter_map(|c| single_param_control(&c.record))
                .collect();
            for ns in new_strips {
                if let Some(old) = self
                    .strips
                    .iter()
                    .find(|s| s.id == ns.id && s.is_bus == ns.is_bus)
                {
                    ns.mute = old.mute;
                    ns.solo = old.solo;
                    if switching_piece {
                        continue;
                    }
                    let installed = |param: &str, shown: f32| {
                        self.source_values_before_refresh
                            .get(&(old.id.clone(), param.to_owned()))
                            .copied()
                            .unwrap_or(shown)
                    };
                    if (old.gain_db - installed("gain_db", old.default_gain_db)).abs() > 1e-4 {
                        ns.gain_db = old.gain_db;
                    }
                    if (old.pan - installed("pan", old.default_pan)).abs() > 1e-4 {
                        ns.pan = old.pan;
                    }
                    for np in &mut ns.params {
                        let key = (np.node_path.clone(), np.param_id.clone());
                        if !pending.contains(&key) {
                            continue;
                        }
                        if let Some(op) = old
                            .params
                            .iter()
                            .find(|p| p.node_path == np.node_path && p.param_id == np.param_id)
                        {
                            np.value = op.value;
                            np.normalized = op.normalized;
                            np.formatted = op.formatted.clone();
                        }
                    }
                }
            }
        }
    }

    fn commit_prepared_source(
        &mut self,
        prepared: PreparedSource,
        reset_playhead: bool,
        switching_piece: bool,
        status: String,
    ) {
        let PreparedSource {
            local_spine,
            audio_source,
            workspace: ws,
            engine_copy: _,
            topology: topo,
            strips: mut new_strips,
            drum_tracks: new_drum_tracks,
            clips: new_clips,
            timeline_clips_by_track,
            bus_groups,
            contours: new_contours,
            pitch_ranges: new_pitch_ranges,
            automation_lanes: new_auto_lanes,
            vocals: new_vocals,
            stamp,
        } = prepared;
        self.clear_compile_error();
        self.clear_audition_banner();
        self.pending_vocal_audio = None;
        let keep_context = !reset_playhead;
        let selected_track_id = self
            .topology
            .tracks
            .get(self.selected_track)
            .map(|t| t.track_id.clone());
        let selected_tracks: Vec<_> = self
            .selection
            .tracks
            .iter()
            .filter_map(|&idx| self.topology.tracks.get(idx).map(|t| t.track_id.clone()))
            .collect();
        let selected_device = self.selected_flow_node.and_then(|node| {
            self.topology
                .devices
                .iter()
                .find(|device| device.node_id == node)
                .map(|device| device.path.clone())
        });
        let prev_tick = if reset_playhead {
            ScoreTick::ZERO
        } else {
            let live_tick = self
                .services
                .engine
                .as_ref()
                .filter(|_| self.playing)
                .map(|engine| ScoreTick(engine.telemetry().current_tick));
            live_tick
                .or_else(|| self.switch_origin.map(|origin| origin.tick))
                .unwrap_or_else(|| self.playhead_tick())
                .min(
                    topo.spine
                        .sections
                        .last()
                        .map(|s| s.span.end)
                        .unwrap_or(ScoreTick::ZERO),
                )
        };
        self.preserve_strip_mix(&mut new_strips, switching_piece, keep_context);
        self.source_values_before_refresh.clear();

        // The worker stages moves from the source the desk shows.
        self.send_desk_command(DeskCommand::SourceShown(Box::new(stamp)), None);
        self.workspace = ws;
        self.active_spine = local_spine;
        self.topology = topo;
        for (track, strip) in self.topology.tracks.iter_mut().zip(&new_strips) {
            track.solo = strip.solo;
        }
        if !switching_piece {
            let unfinished_freezes: Vec<_> = self
                .bg_jobs
                .values()
                .filter_map(|job| {
                    if let BgJobKind::Freeze(track) = &job.kind {
                        Some(track.clone())
                    } else {
                        None
                    }
                })
                .collect();
            self.cancel_bg_jobs_except(self.bounce_artifact_job_id());
            for track in unfinished_freezes {
                self.freeze_states.insert(track, FreezeStatus::OutOfDate);
            }
        }
        self.source_generation = self.source_generation.wrapping_add(1);
        // The engine is sent this source below; pending records are evaluated against it
        // again by `sync_audition` at the end.
        self.audition.use_written_source();
        self.audition.requested = None;
        self.strips = new_strips;
        self.drum_tracks = new_drum_tracks;
        self.vocals = new_vocals;
        self.timeline_clips = new_clips;
        self.timeline_clips_by_track = timeline_clips_by_track;
        self.bus_groups = bus_groups;
        self.refresh_bus_group_mix();
        self.clip_contours = new_contours;
        self.track_pitch_ranges = new_pitch_ranges;
        self.automation_lanes = new_auto_lanes;
        self.live.ensure_strip_count(self.strips.len());
        self.pending_workspace = None;

        if switching_piece {
            let find_track = |id: &str| self.topology.tracks.iter().position(|t| t.track_id == id);
            self.selected_track = selected_track_id
                .as_deref()
                .filter(|_| keep_context)
                .and_then(find_track)
                .or_else(|| {
                    self.topology
                        .tracks
                        .iter()
                        .position(|t| t.part_id.is_some())
                })
                .unwrap_or(0);
            self.selected_flow_node = if keep_context {
                selected_device.as_ref().and_then(|path| {
                    self.topology
                        .devices
                        .iter()
                        .find(|device| device.path == *path)
                        .map(|device| device.node_id)
                })
            } else {
                None
            };
            self.hovered_flow_node = None;
            if reset_playhead {
                self.looping = false;
                self.loop_span = None;
                self.camera = ArrangementCamera::default();
                self.follow_paused_by_scroll = false;
                self.selection.bars = None;
            }
            self.selection.tracks = if keep_context {
                selected_tracks
                    .iter()
                    .filter_map(|id| find_track(id))
                    .collect()
            } else {
                Vec::new()
            };
            if self.selection.tracks.is_empty() {
                self.selection.tracks.push(self.selected_track);
            }
            self.sketch_view.pinned_notice = None;
            self.shell.flow_drill = FlowDrill::Piece;
            self.node_cpu_pct.clear();
            self.measured_cpu_pct.clear();
            self.freeze_states = self
                .topology
                .tracks
                .iter()
                .map(|t| (t.track_id.clone(), FreezeStatus::Live))
                .collect();
            self.shell.source_file_path = pick_default_source_path(
                &self.workspace,
                self.project_root.as_deref(),
                self.compile_target_path.as_deref(),
            );
            self.shell.source_focus_line = None;
            if let Some(mem) = self.bus_collapse_memory.get(&self.compile_target_path) {
                self.collapsed_buses = mem.clone();
            } else {
                self.collapsed_buses.clear();
                if self.topology.tracks.len() > 12 {
                    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
                    for tr in &self.topology.tracks {
                        *counts.entry(tr.output_bus.as_str()).or_default() += 1;
                    }
                    for (bus_id, cnt) in counts {
                        if bus_id != "master" && cnt >= 2 {
                            self.collapsed_buses.insert(bus_id.to_owned());
                        }
                    }
                }
            }
            self.lane_heights = self
                .lane_heights_memory
                .get(&self.compile_target_path)
                .cloned()
                .unwrap_or_default();
            self.sketch_view.camera = ArrangementCamera::default();
            self.sketch_view.scroll_y = 0.0;
            self.sketch_view.scroll_needs_center = true;
            self.expanded_auto_owners.clear();
            self.sync_note_scope_from_context();
        } else {
            self.selected_track = self
                .selected_track
                .min(self.topology.tracks.len().saturating_sub(1));
            // Mark any frozen stems as OutOfDate on source reload (they play live until refrozen)
            for status in self.freeze_states.values_mut() {
                if *status == FreezeStatus::Frozen {
                    *status = FreezeStatus::OutOfDate;
                }
            }
            // Keep selected source path if it still exists in workspace, else pick piece entry
            if self
                .shell
                .source_file_path
                .as_ref()
                .is_none_or(|p| !self.workspace.sources.contains_key(p))
            {
                self.shell.source_file_path = pick_default_source_path(
                    &self.workspace,
                    self.project_root.as_deref(),
                    self.compile_target_path.as_deref(),
                );
            }
        }

        let secs = self.topology.spine.ticks_to_seconds(prev_tick).0;
        self.telemetry.current_tick = prev_tick.0;
        self.telemetry.current_frame = (secs * f64::from(self.audio_sample_rate()))
            .round()
            .max(0.0) as u64;

        // Reload sketch cleanly, NEVER dropping dirty drafts on reload!
        if switching_piece {
            self.load_sketch_for_target(false);
        } else if !self.is_sketch_dirty() {
            self.reload_sketch_for_target(false);
        } else {
            self.sketch.spine = self.topology.spine.clone();
            self.sync_sketch_draft();
            self.sketch_view.pinned_notice = Some(format!(
                "Source updated — keeping your unsaved draft on bars {}",
                self.format_span_bars(self.sketch.span)
            ));
        }
        self.sync_keyboard_to_playhead();
        self.reset_audio_source(audio_source, switching_piece);

        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetLooping(self.looping));
            eng.send(EngineCmd::SetLoop(self.loop_span));
        }

        self.set_status(status);
        self.sync_live_bindings();
        self.sync_audition();
    }

    pub fn apply_pending_workspace(&mut self) {
        if let Some(src) = self.pending_workspace.take() {
            self.install_prepared_source(
                *src,
                false,
                false,
                "Loaded the updated source".to_owned(),
            );
        }
    }

    // ---- Transport & Navigation ----

    pub fn play(&mut self) {
        if !self.is_compatible_switch
            && let Some((target, _)) = self.piece_loading_summary()
        {
            self.play_when_ready = true;
            if let Some(origin) = &mut self.switch_origin {
                origin.playing = true;
            }
            self.set_status(format!(
                "Will play {target} as soon as it finishes loading…"
            ));
            return;
        }
        if !self.looping && self.playhead_tick() >= self.total_ticks() {
            self.telemetry.current_tick = 0;
            self.telemetry.current_frame = 0;
        }
        self.playing = true;
        self.telemetry.playing = 1;
        self.refresh_provenance(std::time::Instant::now(), true);
        if self.playback_source_mode == PlaybackSourceMode::Bounce
            && !self.render_play_active
            && !self
                .bg_jobs
                .values()
                .any(|entry| entry.kind == BgJobKind::Bounce)
        {
            self.refresh_bounce_for_mix();
        }
        if self.follow_paused_by_scroll {
            self.follow_playhead = true;
            self.follow_paused_by_scroll = false;
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::Play);
        }
        self.update_follow_playhead();
        self.set_status(format!(
            "Playing {} at {}",
            self.topology.piece_name,
            self.playhead_bar_beat()
        ));
    }

    pub fn pause(&mut self) {
        let tick = self.playhead_tick();
        if let Some(origin) = &mut self.switch_origin {
            origin.playing = false;
            origin.tick = tick;
        }
        self.play_when_ready = false;
        self.playing = false;
        self.telemetry.playing = 0;
        self.refresh_provenance(std::time::Instant::now(), true);
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::Pause);
        }
        self.set_status(format!("Paused at {}", self.playhead_bar_beat()));
    }

    pub fn toggle_play(&mut self) {
        if !self.is_compatible_switch
            && let Some((target, _)) = self.piece_loading_summary()
        {
            self.play_when_ready = !self.play_when_ready;
            if let Some(origin) = &mut self.switch_origin {
                origin.playing = self.play_when_ready;
            }
            self.set_status(if self.play_when_ready {
                format!("Queued to play {target} as soon as it's ready…")
            } else {
                format!("Loading {target}… (play cancelled)")
            });
            return;
        }
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn seek_to_tick(&mut self, tick: ScoreTick) {
        let clamped = ScoreTick(tick.0.clamp(0, self.total_ticks().0));
        if let Some(origin) = &mut self.switch_origin {
            origin.tick = clamped;
        }
        let secs = self.topology.spine.ticks_to_seconds(clamped).0;
        self.telemetry.current_tick = clamped.0;
        self.telemetry.current_frame = (secs * f64::from(self.audio_sample_rate()))
            .round()
            .max(0.0) as u64;
        self.handle_bounce_transport_edit(clamped);
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SeekTick(clamped));
        }
        self.refresh_provenance(std::time::Instant::now(), true);
        self.sync_keyboard_to_playhead();
        self.sync_live_bindings();
    }

    pub fn skip_to_first_sound(&mut self) {
        let t = first_sounding_tick(&self.workspace);
        self.seek_to_tick(t);
        self.set_status(format!(
            "Skipped to first sound ({})",
            self.playhead_bar_beat()
        ));
    }

    pub fn first_sound_tick(&self) -> ScoreTick {
        first_sounding_tick(&self.workspace)
    }

    pub fn seek_to_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.topology.spine.sections.get(sec_idx).cloned() {
            self.seek_to_tick(sec.span.start);
            self.on_selection_or_playhead_changed();
            self.set_status(format!("Section {}", self.humanized_section_name(&sec.id)));
        }
    }

    pub fn loop_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.topology.spine.sections.get(sec_idx).cloned() {
            self.looping = true;
            self.set_loop_span(Some(sec.span));
            self.seek_to_tick(sec.span.start);
            self.sync_note_scope_from_context();
            self.handle_bounce_transport_edit(self.playhead_tick());
            self.on_selection_or_playhead_changed();
            self.set_status(format!("Looping {}", self.humanized_section_name(&sec.id)));
        }
    }

    pub fn set_loop_span(&mut self, span: Option<TickSpan>) {
        self.loop_span = span;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetLoop(span));
            eng.send(EngineCmd::SetLooping(self.looping));
        }
        self.handle_bounce_transport_edit(self.playhead_tick());
        self.sync_note_scope_from_context();
    }

    pub fn toggle_loop(&mut self) {
        self.looping = !self.looping;
        if self.looping && self.loop_span.is_none() {
            // Adopt active bar selection, or active section
            let span = self
                .selection
                .bars
                .or_else(|| self.active_section().map(|s| s.span));
            self.loop_span = span;
            if let Some(eng) = &self.services.engine {
                eng.send(EngineCmd::SetLoop(span));
            }
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetLooping(self.looping));
        }
        self.handle_bounce_transport_edit(self.playhead_tick());
        self.set_status(if self.looping { "Loop on" } else { "Loop off" });
    }

    pub fn set_bar_selection(&mut self, span: Option<TickSpan>) {
        self.selection.bars = span;
        self.sync_note_scope_from_context();
        self.on_selection_or_playhead_changed();
    }

    pub fn clear_selection(&mut self) {
        self.selection.bars = None;
        self.sync_note_scope_from_context();
    }

    pub fn jump_home(&mut self) {
        if self.follow_paused_by_scroll {
            self.follow_playhead = true;
            self.follow_paused_by_scroll = false;
        }
        if self.follow_playhead {
            self.camera.scroll_beat = 0.0;
        }
        self.seek_to_tick(ScoreTick::ZERO);
        self.on_selection_or_playhead_changed();
        self.set_status("Jumped to bar 1");
    }

    pub fn jump_end(&mut self) {
        let end = self.total_ticks();
        self.seek_to_tick(end);
        if self.follow_playhead {
            self.ensure_playhead_visible(true);
        }
        self.on_selection_or_playhead_changed();
        self.set_status("Jumped to end of piece");
    }

    pub fn jump_section(&mut self, delta: isize) {
        let len = self.topology.spine.sections.len();
        if len == 0 {
            return;
        }
        let cur_idx = self
            .active_section()
            .and_then(|a| {
                self.topology
                    .spine
                    .sections
                    .iter()
                    .position(|s| s.id == a.id)
            })
            .unwrap_or(0);
        let next = (cur_idx as isize + delta).clamp(0, len as isize - 1) as usize;
        self.seek_to_section(next);
    }

    pub fn step_bars(&mut self, delta_bars: i64) {
        let bar_ticks = self.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
        let target = ScoreTick((self.playhead_tick().0 + delta_bars * bar_ticks).max(0));
        self.seek_to_tick(target);
        if self.follow_playhead {
            self.ensure_playhead_visible(true);
        }
    }

    // ---- Canonical Timeline Geometry, Camera Zoom & Pan, and Follow Playhead ----

    pub fn total_beats(&self) -> f64 {
        (self.total_ticks().0.max(CANONICAL_PPQ) as f64) / CANONICAL_PPQ as f64
    }

    pub fn playhead_beat(&self) -> f64 {
        (self.playhead_tick().0.max(0) as f64) / CANONICAL_PPQ as f64
    }

    /// Single source of truth for timeline geometry used by Song Map, Harmony / Chord Grid,
    /// Bar Ruler, Lane Clips, Loop Region, Selection Overlay, and Playhead.
    pub fn timeline_geometry(&self) -> TimelineGeometry {
        let l = self.layout();
        self.camera
            .geometry(self.total_beats(), l.lane_hdr_w, l.timeline_w)
    }

    /// Timeline geometry for an explicit strip origin/width (e.g. compact full-width Song Map).
    pub fn timeline_geometry_for(&self, origin_x: f32, width: f32) -> TimelineGeometry {
        self.camera.geometry(self.total_beats(), origin_x, width)
    }

    /// Full-song overview geometry (`scroll_beat = 0`, Fit scale) used by the Song Map overview
    /// and its draggable viewport bracket when zoomed in.
    pub fn overview_geometry_for(&self, width: f32) -> TimelineGeometry {
        ArrangementCamera::default().geometry(self.total_beats(), 0.0, width)
    }

    pub fn step_lane_zoom(&mut self, delta: i32) {
        let next = (self.lane_zoom_level as i32 + delta).clamp(0, 2) as u8;
        self.lane_zoom_level = next;
        // Global vertical zoom resets per-lane overrides so vertical density stays unified and predictable.
        self.reset_all_lane_heights();
    }

    pub fn cycle_lane_zoom(&mut self) {
        if !self.lane_heights.is_empty() {
            self.reset_all_lane_heights();
            self.set_status("Reset individual lane heights");
            return;
        }
        self.lane_zoom_level = (self.lane_zoom_level + 1) % 3;
    }

    pub fn lane_zoom_label(&self) -> &'static str {
        match self.lane_zoom_level {
            0 => "Compact",
            1 => "Medium",
            _ => "Tall",
        }
    }

    pub fn lane_track_height(&self) -> f32 {
        match self.lane_zoom_level {
            0 => 34.0,
            1 => 52.0,
            _ => 80.0,
        }
    }

    pub fn lane_group_height(&self) -> f32 {
        match self.lane_zoom_level {
            0 => 38.0,
            1 => 54.0,
            _ => 80.0,
        }
    }

    pub fn lane_height_for(&self, key: &str, default_h: f32) -> f32 {
        self.lane_heights
            .get(key)
            .copied()
            .unwrap_or(default_h)
            .clamp(28.0, 180.0)
    }

    pub fn set_lane_height(&mut self, key: impl Into<String>, height: f32) {
        let h = height.clamp(28.0, 180.0).round();
        self.lane_heights.insert(key.into(), h);
        self.lane_heights_memory
            .insert(self.compile_target_path.clone(), self.lane_heights.clone());
    }

    pub fn reset_lane_height(&mut self, key: &str) {
        self.lane_heights.remove(key);
        self.lane_heights_memory
            .insert(self.compile_target_path.clone(), self.lane_heights.clone());
    }

    pub fn reset_all_lane_heights(&mut self) {
        if !self.lane_heights.is_empty() {
            self.lane_heights.clear();
            self.lane_heights_memory
                .insert(self.compile_target_path.clone(), self.lane_heights.clone());
        }
    }

    /// Cursor-anchored zoom at `cursor_x` relative to an element whose timeline begins at `origin_x`.
    pub fn zoom_arrangement_at_x(&mut self, factor: f32, cursor_x: f32, origin_x: f32) {
        let l = self.layout();
        let total_beats = self.total_beats();
        self.camera
            .zoom_anchored_at_x(factor, cursor_x, origin_x, l.timeline_w, total_beats);
        self.sync_live_bindings();
    }

    /// Ratio-anchored zoom (`anchor_ratio` in `0.0..=1.0` across the timeline viewport).
    pub fn zoom_arrangement(&mut self, factor: f32, anchor_ratio: f32) {
        let l = self.layout();
        let cursor_x = anchor_ratio.clamp(0.0, 1.0) * l.timeline_w;
        self.zoom_arrangement_at_x(factor, cursor_x, 0.0);
    }

    /// Keyboard zoom (`+`/`-`): anchors strictly to the playhead if currently visible in the
    /// viewport (keeping the playhead pixel-locked!), otherwise anchors to viewport center.
    pub fn zoom_arrangement_keyboard(&mut self, factor: f32) {
        let l = self.layout();
        let total_beats = self.total_beats();
        let geom = self.camera.geometry(total_beats, 0.0, l.timeline_w);
        let ph_beat = self.playhead_beat();
        let ph_x = geom.beat_to_x(ph_beat);
        if ph_x >= 0.0 && ph_x <= geom.width {
            self.camera
                .zoom_anchored_at_beat(factor, ph_beat, l.timeline_w, total_beats);
        } else {
            self.camera.zoom_anchored_at_x(
                factor,
                geom.width * 0.5,
                0.0,
                l.timeline_w,
                total_beats,
            );
        }
        self.sync_live_bindings();
    }

    pub fn pan_arrangement(&mut self, delta_px: f32, timeline_w: f32) {
        let total_beats = self.total_beats();
        if self.camera.pan_by_px(delta_px, timeline_w, total_beats) {
            if self.playing && self.follow_playhead && delta_px.abs() > 0.5 {
                self.follow_playhead = false;
                self.follow_paused_by_scroll = true;
            }
            self.sync_live_bindings();
        }
    }

    pub fn set_arrangement_scroll_beat(&mut self, scroll_beat: f64, manual_user_drag: bool) {
        let l = self.layout();
        let total_beats = self.total_beats();
        if self
            .camera
            .set_scroll_beat(scroll_beat, l.timeline_w, total_beats)
        {
            if manual_user_drag && self.playing && self.follow_playhead {
                self.follow_playhead = false;
                self.follow_paused_by_scroll = true;
            }
            self.sync_live_bindings();
        }
    }

    pub fn reset_arrangement_zoom(&mut self) {
        self.camera = ArrangementCamera::default();
        self.sync_live_bindings();
    }

    /// Toggle Follow Playhead mode (`F` shortcut or transport bar toggle).
    pub fn toggle_follow_playhead(&mut self) {
        self.follow_playhead = !self.follow_playhead;
        self.follow_paused_by_scroll = false;
        if self.follow_playhead {
            self.ensure_playhead_visible(true);
            self.set_status("Follow playhead on");
        } else {
            self.set_status("Follow playhead off");
        }
    }

    /// Smart page-turn follow during playback: if playhead crosses 85% of viewport width
    /// or falls behind the left edge while zoomed in, turn cleanly so playhead sits at ~15%.
    pub fn update_follow_playhead(&mut self) -> bool {
        if !self.follow_playhead || !self.playing {
            return false;
        }
        self.ensure_playhead_visible(false)
    }

    fn ensure_playhead_visible(&mut self, force_when_paused: bool) -> bool {
        if !force_when_paused && (!self.follow_playhead || !self.playing) {
            return false;
        }
        let geom = self.timeline_geometry();
        if geom.is_fit() {
            return false;
        }
        let ph_beat = self.playhead_beat();
        let ph_x = geom.beat_to_x(ph_beat);
        if ph_x > geom.width * 0.85 || ph_x < 0.0 {
            let target_scroll = (ph_beat - (geom.width as f64 * 0.15) / geom.px_per_beat)
                .clamp(0.0, geom.max_scroll_beat());
            if (target_scroll - self.camera.scroll_beat).abs() > 1e-4 {
                self.camera.scroll_beat = target_scroll;
                self.sync_live_bindings();
                return true;
            }
        }
        false
    }

    pub fn is_drum_track(&self, track_idx: usize) -> bool {
        self.drum_tracks.get(track_idx).copied().unwrap_or(false)
    }

    pub fn is_drum_bus_group(&self, group: &BusGroup) -> bool {
        if is_drum_name_hint(&group.bus_id) {
            return true;
        }
        if is_melodic_name_hint(&group.bus_id) || group.track_indices.is_empty() {
            return false;
        }
        let drum_count = group
            .track_indices
            .iter()
            .filter(|&&ti| self.is_drum_track(ti))
            .count();
        drum_count * 2 > group.track_indices.len()
    }

    // ---- Bus Grouping ----

    pub fn bus_groups(&self) -> &[BusGroup] {
        &self.bus_groups
    }

    fn refresh_bus_group_mix(&mut self) {
        for group in &mut self.bus_groups {
            if let Some(bus) = group.bus_strip_idx.and_then(|idx| self.strips.get(idx)) {
                group.mute = bus.mute;
                group.solo = bus.solo;
            } else {
                group.mute = group
                    .track_indices
                    .iter()
                    .all(|&idx| self.strips.get(idx).is_some_and(|strip| strip.mute));
                group.solo = group
                    .track_indices
                    .iter()
                    .any(|&idx| self.strips.get(idx).is_some_and(|strip| strip.solo));
            }
        }
    }

    pub fn timeline_clips_for_tracks<'a>(
        &'a self,
        tracks: &'a [usize],
    ) -> impl Iterator<Item = &'a TimelineClip> + Clone {
        tracks
            .iter()
            .flat_map(|&track| self.timeline_clips_for_track(track))
    }

    pub fn timeline_clips_for_track(&self, track: usize) -> &[TimelineClip] {
        self.timeline_clips_by_track
            .get(track)
            .map_or(&[], |range| &self.timeline_clips[range.clone()])
    }

    pub fn toggle_bus_collapsed(&mut self, bus_id: &str) {
        if self.collapsed_buses.contains(bus_id) {
            self.collapsed_buses.remove(bus_id);
        } else {
            self.collapsed_buses.insert(bus_id.to_owned());
        }
        self.bus_collapse_memory.insert(
            self.compile_target_path.clone(),
            self.collapsed_buses.clone(),
        );
    }

    // ---- Automation, Expression, Pitch Bend & CC Sub-Lanes ----

    pub fn toggle_all_automation(&mut self) {
        self.show_all_automation = !self.show_all_automation;
        if !self.show_all_automation {
            self.expanded_auto_owners.clear();
        }
        self.set_status(if self.show_all_automation {
            format!(
                "Showing {} automation curve(s)",
                self.automation_lanes.len()
            )
        } else {
            "Automation curves hidden".into()
        });
    }

    pub fn toggle_owner_automation(&mut self, owner: AutoOwner) {
        if self.show_all_automation {
            // Turning off one lane while global Auto is ON switches to per-owner mode keeping others open
            self.show_all_automation = false;
            for lane in &self.automation_lanes {
                if lane.owner != owner {
                    self.expanded_auto_owners.insert(lane.owner.clone());
                }
            }
            self.expanded_auto_owners.remove(&owner);
            return;
        }
        if !self.expanded_auto_owners.remove(&owner) {
            self.expanded_auto_owners.insert(owner);
        }
    }

    pub fn is_owner_automation_open(&self, owner: &AutoOwner) -> bool {
        self.show_all_automation || self.expanded_auto_owners.contains(owner)
    }

    pub fn automation_lanes_for_track(&self, track_id: &str) -> Vec<&AutomationLane> {
        self.automation_lanes
            .iter()
            .filter(|l| matches!(&l.owner, AutoOwner::Track(id) if id == track_id))
            .collect()
    }

    pub fn automation_lanes_for_bus(&self, bus_id: &str) -> Vec<&AutomationLane> {
        self.automation_lanes
            .iter()
            .filter(|l| matches!(&l.owner, AutoOwner::Bus(id) if id == bus_id))
            .collect()
    }

    /// Return automation lanes attached to a bus folder header:
    /// when collapsed, includes both the bus's own curves and its child tracks' curves;
    /// when expanded, includes only the bus's own curves (child tracks show theirs below each child!).
    pub fn automation_lanes_for_group(
        &self,
        group: &BusGroup,
        collapsed: bool,
    ) -> Vec<&AutomationLane> {
        let mut out = self.automation_lanes_for_bus(&group.bus_id);
        if collapsed {
            for &ti in &group.track_indices {
                if let Some(tr) = self.topology.tracks.get(ti) {
                    out.extend(self.automation_lanes_for_track(&tr.track_id));
                }
            }
        }
        out
    }

    pub fn is_param_automated(&self, node_id: NodeId, param_idx: ParamIdx) -> bool {
        self.automation_lanes.iter().any(|l| {
            matches!(
                l.kind,
                AutoLaneKind::Param {
                    target_node,
                    param_idx: pi,
                } if target_node == node_id && pi == param_idx
            )
        })
    }

    /// Look up the performed bent/wobbled/swelling contour for a Sketch note on `track_idx`.
    pub fn note_contour_for_sketch_note(
        &self,
        track_idx: usize,
        at: ScoreTick,
        midi: f64,
    ) -> Option<&[NoteContourPt]> {
        let clip = self.timeline_clips_for_track(track_idx).iter().find(|c| {
            (c.start.0 - at.0).abs() <= CANONICAL_PPQ / 64 && (c.midi as f64 - midi).abs() < 0.6
        })?;
        let idx = clip.contour_idx? as usize;
        self.clip_contours.get(idx).map(Vec::as_slice)
    }

    /// Compute true per-track audibility matching console-grade `compute_live_mix` semantics
    /// (accounts for direct mute, parent bus chain mute, and global solo `any_solo`).
    pub fn track_audibilities(&self) -> Vec<bool> {
        let mix = crate::mix::compute_live_mix_state(&self.topology, &self.strips);
        let any_solo = self.strips.iter().any(|st| st.solo);
        self.topology
            .tracks
            .iter()
            .enumerate()
            .map(|(ti, tr)| {
                if let Some(out_node) = tr.insert_nodes.last().copied().or(tr.instrument_node)
                    && let Some(ov) = mix.overrides.get(&out_node)
                {
                    return ov.audible;
                }
                let strip_muted = self.strips.get(ti).is_some_and(|st| st.mute);
                let strip_solo = self.strips.get(ti).is_some_and(|st| st.solo);
                let bus_muted = self
                    .strips
                    .iter()
                    .find(|st| st.is_bus && st.id == tr.output_bus)
                    .is_some_and(|b| b.mute);
                let bus_solo = self
                    .strips
                    .iter()
                    .find(|st| st.is_bus && st.id == tr.output_bus)
                    .is_some_and(|b| b.solo);
                if any_solo {
                    strip_solo || (bus_solo && !strip_muted && !bus_muted)
                } else {
                    !strip_muted && !bus_muted
                }
            })
            .collect()
    }

    pub fn is_track_audible(&self, track_idx: usize) -> bool {
        self.track_audibilities()
            .get(track_idx)
            .copied()
            .unwrap_or(true)
    }

    pub fn toggle_bus_group_mute(&mut self, bus_id: &str) {
        if self.frozen_bus_capturing_strip(bus_id).is_some() {
            return;
        }
        if let Some(bi) = self
            .strips
            .iter()
            .position(|st| st.is_bus && st.id == bus_id && st.id != "master")
        {
            self.toggle_mute(bi);
            return;
        }
        // If tracks route straight to master, toggle all tracks in this group
        let indices: Vec<usize> = self
            .topology
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| (t.output_bus == bus_id).then_some(i))
            .collect();
        let any_unmuted = indices
            .iter()
            .any(|&i| self.strips.get(i).is_some_and(|s| !s.mute));
        for i in indices {
            if let Some(st) = self.strips.get_mut(i) {
                st.mute = any_unmuted;
            }
        }
        self.refresh_bus_group_mix();
        self.audio_mix_changed();
        self.push_live_mix();
        self.set_status(format!(
            "{} {}",
            theme::humanize_bus_name(bus_id),
            if any_unmuted { "muted" } else { "unmuted" }
        ));
    }

    pub fn toggle_bus_group_solo(&mut self, bus_id: &str) {
        if self.frozen_bus_capturing_strip(bus_id).is_some() {
            return;
        }
        if let Some(bi) = self
            .strips
            .iter()
            .position(|st| st.is_bus && st.id == bus_id && st.id != "master")
        {
            self.toggle_solo(bi);
            return;
        }
        let indices: Vec<usize> = self
            .topology
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(i, t)| (t.output_bus == bus_id).then_some(i))
            .collect();
        let any_unsoloed = indices
            .iter()
            .any(|&i| self.strips.get(i).is_some_and(|s| !s.solo));
        for i in indices {
            if let Some(st) = self.strips.get_mut(i) {
                st.solo = any_unsoloed;
            }
            if let Some(tr) = self.topology.tracks.get_mut(i) {
                tr.solo = any_unsoloed;
            }
        }
        self.refresh_bus_group_mix();
        self.audio_mix_changed();
        self.push_live_mix();
        self.set_status(format!(
            "{} {}",
            theme::humanize_bus_name(bus_id),
            if any_unsoloed { "soloed" } else { "unsoloed" }
        ));
    }

    // ---- Track & Sketch Truthfulness / Draft Preservation ----

    pub fn select_track(&mut self, track_idx: usize) {
        if track_idx < self.topology.tracks.len() {
            let changed = self.selected_track != track_idx;
            self.selected_track = track_idx;
            self.selection.tracks = vec![track_idx];
            if changed {
                self.sync_note_scope_from_context();
                self.on_selection_or_playhead_changed();
                self.sync_keyboard_to_playhead();
            }
        }
    }

    pub fn is_sketch_dirty(&self) -> bool {
        if self.sketch.notes.len() != self.sketch_baseline_notes.len() {
            return true;
        }
        self.sketch
            .notes
            .iter()
            .zip(&self.sketch_baseline_notes)
            .any(|(a, b)| {
                a.atom.at != b.atom.at
                    || a.atom.dur != b.atom.dur
                    || a.atom.coordinate != b.atom.coordinate
                    || a.atom.accidental_semitones != b.atom.accidental_semitones
                    || a.atom.octave != b.atom.octave
                    || (a.atom.velocity - b.atom.velocity).abs() > 0.01
            })
    }

    pub fn sketch_diff_counts(&self) -> (usize, usize) {
        let base = self.sketch_baseline_notes.len();
        let cur = self.sketch.notes.len();
        let added = cur.saturating_sub(base);
        let removed = base.saturating_sub(cur);
        (added, removed)
    }

    fn sketch_draft_key(&self, roll: &SketchRoll) -> SketchDraftKey {
        SketchDraftKey {
            target: self.compile_target_path.clone(),
            part_id: roll.part_id.clone(),
            span: roll.span,
        }
    }

    pub(crate) fn sync_sketch_draft(&mut self) {
        if self.sketch_view.empty_reason.is_none() {
            let key = self.sketch_draft_key(&self.sketch);
            if !self.is_sketch_dirty() {
                self.sketch_drafts.remove(&key);
                return;
            }
            self.sketch_drafts.insert(key, self.sketch.clone());
        }
    }

    pub(crate) fn undo_sketch_edit(&mut self) {
        if self.sketch.undo() {
            self.sync_sketch_draft();
            self.set_status("Sketch undo");
        }
    }

    pub(crate) fn redo_sketch_edit(&mut self) {
        if self.sketch.redo() {
            self.sync_sketch_draft();
            self.set_status("Sketch redo");
        }
    }

    fn fail_sketch_stage(&mut self, ulid: &str) {
        if let Some((key, _)) = self.pending_stage_drafts.remove(ulid)
            && key == self.sketch_draft_key(&self.sketch)
        {
            self.sync_sketch_draft();
        }
    }

    fn acknowledge_sketch_stage(&mut self, record: &ChangeRecord) {
        let Some((key, version)) = self.pending_stage_drafts.remove(&record.ulid) else {
            return;
        };
        let [ChangeMutation::Score(submitted)] = record.mutations.as_slice() else {
            return;
        };
        let matches = |roll: &SketchRoll| {
            roll.edit_version() == version
                && roll
                    .to_score_override_op()
                    .is_ok_and(|current| current == *submitted)
        };
        if key == self.sketch_draft_key(&self.sketch) {
            if matches(&self.sketch) {
                self.sketch_baseline_notes.clone_from(&self.sketch.notes);
                self.sketch_view.pinned_notice = None;
            }
            self.sync_sketch_draft();
        } else if self.sketch_drafts.get(&key).is_some_and(matches) {
            self.sketch_drafts.remove(&key);
        }
    }

    fn on_selection_or_playhead_changed(&mut self) {
        if self.is_sketch_dirty() {
            // NEVER silently discard a dirty draft! Pin it with an inline banner instead.
            self.sync_sketch_draft();
            self.sketch_view.pinned_notice = Some(format!(
                "Draft pinned to {} · bars {}",
                self.sketch.part_id,
                self.format_span_bars(self.sketch.span)
            ));
        } else {
            self.reload_sketch_for_target(false);
        }
    }

    /// Explicitly load Sketch for the current selected track + selection/playhead,
    /// preserving any saved draft in `sketch_drafts` for that `(part_id, span)`.
    pub fn reload_sketch_for_target(&mut self, force_requested_span: bool) {
        self.sync_sketch_draft();
        self.load_sketch_for_target(force_requested_span);
    }

    fn load_sketch_for_target(&mut self, force_requested_span: bool) {
        self.sketch_view.pinned_notice = None;
        let requested_span = if force_requested_span {
            self.sketch_view.requested_span.or(self.selection.bars)
        } else {
            self.selection.bars
        };
        let built = if force_requested_span {
            build_sketch_exact_span(
                &self.workspace,
                &self.topology,
                self.selected_track,
                requested_span.unwrap_or_else(|| {
                    bar_window_around(
                        &self.topology.spine,
                        self.playhead_tick(),
                        self.sketch_view.window_bars,
                    )
                }),
            )
        } else {
            build_sketch_for_track(
                &self.workspace,
                &self.topology,
                self.selected_track,
                requested_span,
                self.playhead_tick(),
                self.sketch_view.window_bars,
            )
        };

        let key = self.sketch_draft_key(&built.roll);
        self.sketch_baseline_notes = built.roll.notes.clone();
        if let Some(saved) = self.sketch_drafts.get(&key).cloned() {
            self.sketch = saved;
        } else {
            let mut roll = built.roll;
            roll.grid = self.sketch.grid;
            roll.boundary_policy = self.sketch.boundary_policy;
            self.sketch = roll;
        }
        let (b0, b1) = self.span_to_1based_bars(self.sketch.span);
        self.sketch_view.window_bars = (b1.saturating_sub(b0) + 1).max(1);
        self.sketch_view.section_id = built.section_id;
        self.sketch_view.empty_reason = built.empty_reason;
        self.sketch_view.notice = built.notice;
        self.sketch_view.requested_span = built.requested_span;
        self.auto_fit_sketch_camera();
        self.sync_live_bindings();
    }

    /// Explicit switch to another track from Sketch's `[Track ▾]` picker (saves dirty draft first!).
    pub fn sketch_pick_track(&mut self, track_idx: usize) {
        self.sketch_view.track_picker_open = false;
        self.selected_track = track_idx.min(self.topology.tracks.len().saturating_sub(1));
        self.selection.tracks = vec![self.selected_track];
        self.reload_sketch_for_target(false);
        self.sync_keyboard_to_playhead();
    }

    /// Convert an inclusive 1-based bar range `[start_bar ..= end_bar]` to an exact `TickSpan`.
    pub fn bar_span_for_1based(&self, start_bar: u32, end_bar: u32) -> TickSpan {
        let total = self.total_bars().max(1);
        let s_bar = start_bar.clamp(1, total);
        let e_bar = end_bar.clamp(s_bar, total);
        let mut bar_cursor: u32 = 1;
        let mut start_tick = ScoreTick::ZERO;
        let mut end_tick = self.total_ticks();
        let mut found_start = false;
        let mut found_end = false;

        for sec in &self.topology.spine.sections {
            let bt = sec.meter.bar_ticks().0.max(1);
            let sec_bars = ((sec.span.end.0 - sec.span.start.0) / bt).max(1) as u32;
            let sec_end_bar = bar_cursor + sec_bars - 1;
            if !found_start && s_bar >= bar_cursor && s_bar <= sec_end_bar {
                start_tick = ScoreTick(sec.span.start.0 + (s_bar - bar_cursor) as i64 * bt);
                found_start = true;
            }
            if !found_end && e_bar >= bar_cursor && e_bar <= sec_end_bar {
                let raw_end = sec.span.start.0 + (e_bar - bar_cursor + 1) as i64 * bt;
                end_tick = ScoreTick(raw_end.min(sec.span.end.0));
                found_end = true;
            }
            bar_cursor += sec_bars;
        }
        let min_end = ScoreTick((start_tick.0 + CANONICAL_PPQ).min(self.total_ticks().0));
        TickSpan {
            start: start_tick,
            end: end_tick.max(min_end),
        }
    }

    /// Return the inclusive 1-based `(start_bar, end_bar)` covering `span`.
    pub fn span_to_1based_bars(&self, span: TickSpan) -> (u32, u32) {
        let total = self.total_bars().max(1);
        let b0 = self.tick_to_bar_number(span.start).clamp(1, total);
        let end_tick = ScoreTick((span.end.0 - 1).max(span.start.0));
        let b1 = self.tick_to_bar_number(end_tick).clamp(b0, total);
        (b0, b1)
    }

    /// Load ANY arbitrary `TickSpan` (from 1 bar up to the entire piece) verbatim into Sketch,
    /// preserving dirty drafts in `sketch_drafts` and never clamping to 2/4/8 bars.
    pub fn sketch_set_span(&mut self, span: TickSpan) {
        let total = self.total_ticks();
        let bar_ticks = self.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
        let clamped_start = ScoreTick(span.start.0.clamp(0, (total.0 - CANONICAL_PPQ).max(0)));
        let clamped_end = ScoreTick(span.end.0.clamp(
            (clamped_start.0 + CANONICAL_PPQ).min(total.0),
            total.0.max(bar_ticks),
        ));
        let exact = TickSpan {
            start: clamped_start,
            end: clamped_end,
        };
        if exact == self.sketch.span && self.sketch_view.empty_reason.is_none() {
            return;
        }
        self.sync_sketch_draft();
        let built =
            build_sketch_exact_span(&self.workspace, &self.topology, self.selected_track, exact);
        let key = self.sketch_draft_key(&built.roll);
        self.sketch_baseline_notes = built.roll.notes.clone();
        if let Some(saved) = self.sketch_drafts.get(&key).cloned() {
            self.sketch = saved;
        } else {
            let mut roll = built.roll;
            roll.grid = self.sketch.grid;
            roll.boundary_policy = self.sketch.boundary_policy;
            self.sketch = roll;
        }
        let (b0, b1) = self.span_to_1based_bars(self.sketch.span);
        self.sketch_view.window_bars = (b1.saturating_sub(b0) + 1).max(1);
        self.sketch_view.section_id = built.section_id;
        self.sketch_view.empty_reason = built.empty_reason;
        self.sketch_view.notice = None;
        self.sketch_view.requested_span = None;
        self.sketch_view.pinned_notice = None;
        self.auto_fit_sketch_camera();
        self.sync_live_bindings();
    }

    /// Load an arbitrary inclusive 1-based `[start_bar ..= end_bar]` range verbatim into Sketch.
    pub fn sketch_set_bar_range(&mut self, start_bar: u32, end_bar: u32) {
        let span = self.bar_span_for_1based(start_bar, end_bar);
        self.sketch_set_span(span);
    }

    /// Adjust Sketch's start bar independently by `delta` (±1 bar), keeping end bar fixed.
    pub fn sketch_nudge_start_bar(&mut self, delta: i32) {
        let (b0, b1) = self.span_to_1based_bars(self.sketch.span);
        let next_start = (b0 as i32 + delta).clamp(1, b1 as i32) as u32;
        self.sketch_set_bar_range(next_start, b1);
    }

    /// Adjust Sketch's end bar independently by `delta` (±1 bar), keeping start bar fixed.
    pub fn sketch_nudge_end_bar(&mut self, delta: i32) {
        let total = self.total_bars().max(1);
        let (b0, b1) = self.span_to_1based_bars(self.sketch.span);
        let next_end = (b1 as i32 + delta).clamp(b0 as i32, total as i32) as u32;
        self.sketch_set_bar_range(b0, next_end);
    }

    /// Return the span of the active form section (matching playhead or current Sketch start).
    pub fn sketch_active_section_span(&self) -> TickSpan {
        self.active_section()
            .or_else(|| {
                self.topology.spine.sections.iter().find(|s| {
                    self.sketch.span.start >= s.span.start && self.sketch.span.start < s.span.end
                })
            })
            .map(|s| s.span)
            .unwrap_or_else(|| self.sketch_full_piece_span())
    }

    /// Return the full-piece span `1..=total_bars`.
    pub fn sketch_full_piece_span(&self) -> TickSpan {
        TickSpan {
            start: ScoreTick::ZERO,
            end: self.total_ticks(),
        }
    }

    /// Load the entire active form section verbatim into Sketch.
    pub fn sketch_load_active_section(&mut self) {
        let span = self.sketch_active_section_span();
        self.sketch_set_span(span);
        if let Some(sec) = self.topology.spine.sections.iter().find(|s| s.span == span) {
            let name = self.humanized_section_name(&sec.id);
            self.set_status(format!(
                "Sketch loaded {name} (bars {})",
                self.format_span_bars(span)
            ));
        }
    }

    /// Load the entire piece (`1..=total_bars`) verbatim into Sketch.
    pub fn sketch_load_full_piece(&mut self) {
        let span = self.sketch_full_piece_span();
        self.sketch_set_span(span);
        self.set_status(format!(
            "Sketch loaded full piece (bars {})",
            self.format_span_bars(span)
        ));
    }

    /// Load the current arrangement bar selection verbatim into Sketch.
    pub fn sketch_load_selection(&mut self) {
        if let Some(span) = self.selection.bars {
            self.sketch_set_span(span);
            self.set_status(format!(
                "Sketch loaded selection (bars {})",
                self.format_span_bars(span)
            ));
        }
    }

    /// Update Sketch range smoothly while dragging the left/right edge handles of the
    /// Arrangement lane's blue Sketch bracket.
    pub fn sketch_set_span_from_bracket(&mut self, span: TickSpan) {
        if span != self.sketch.span {
            self.sketch_set_span(span);
        }
    }

    /// Shift the current arbitrary-length Sketch window forward or backward by its own bar length.
    pub fn sketch_step_window(&mut self, delta_windows: i64) {
        let total = self.total_bars().max(1) as i64;
        let (b0, b1) = self.span_to_1based_bars(self.sketch.span);
        let len = (b1.saturating_sub(b0) + 1).max(1) as i64;
        let max_start = (total - len + 1).max(1);
        let next_start = (b0 as i64 + delta_windows * len).clamp(1, max_start) as u32;
        let next_end = ((next_start as i64 + len - 1).min(total)) as u32;
        self.sketch_set_bar_range(next_start, next_end);
    }

    /// Resize Sketch window to `bars` bars starting at the current start bar (unclamped up to `total_bars()`).
    pub fn sketch_set_window_bars(&mut self, bars: u32) {
        let total = self.total_bars().max(1);
        let count = bars.clamp(1, total);
        let (b0, _) = self.span_to_1based_bars(self.sketch.span);
        let end_bar = (b0 + count - 1).min(total);
        self.sketch_set_bar_range(b0, end_bar);
    }

    // ---- Sketch Piano-Roll Horizontal Camera & Vertical Auto-Fit ----

    pub fn sketch_total_beats(&self) -> f64 {
        ((self.sketch.span.end.0 - self.sketch.span.start.0).max(CANONICAL_PPQ) as f64)
            / CANONICAL_PPQ as f64
    }

    pub fn sketch_geometry_for(&self, grid_w: f32) -> TimelineGeometry {
        self.sketch_view
            .camera
            .geometry(self.sketch_total_beats(), 0.0, grid_w)
    }

    /// Compute the exact Sketch piano-roll grid width, subtracting the `10.0px` vertical
    /// scrollbar width whenever the fitted pitch rows overflow the available roll height.
    /// Shared by `sketch_view.rs` and `DeskState::sync_live_bindings` so `sketch_playhead`
    /// stays pixel-locked to note onsets (`<= 0.5px` error).
    pub fn effective_sketch_grid_w_for(&self, l: &DeskLayout) -> f32 {
        let pad = 8.0_f32;
        let inner_w = (l.center_w - pad * 2.0).max(160.0);
        let gutter_w = l.sketch_gutter_w;
        let base_grid_w = (inner_w - gutter_w).max(120.0);
        let dock_h = if l.dock_h > 0.0 { l.dock_h } else { 260.0 };
        let header_h = 58.0_f32;
        let has_notice = self.sketch_view.notice.is_some()
            || self.sketch_view.pinned_notice.is_some()
            || self.sketch_view.kept_draft_target.is_some();
        let notice_h = if has_notice { 28.0_f32 } else { 0.0 };
        let viewport_h =
            (dock_h - pad * 2.0 - header_h - notice_h - if has_notice { 10.0 } else { 6.0 })
                .max(72.0);
        let show_hscroll = !self.sketch_geometry_for(base_grid_w).is_fit();
        let bar_ruler_h = 20.0_f32;
        let hscroll_h = if show_hscroll { 12.0 } else { 0.0 };
        let hscroll_gap = if show_hscroll { 4.0 } else { 0.0 };
        let roll_h = (viewport_h - bar_ruler_h - hscroll_h - hscroll_gap).max(72.0);
        let needed_rows = if let Some((n_lo, n_hi)) = self.sketch.pitch_range_midi() {
            ((n_hi - n_lo + 1) + 6).max(8) as usize
        } else {
            14
        };
        let (row_h, min_rows) = if (needed_rows as f32 * 22.0) <= roll_h {
            (22.0_f32, (roll_h / 22.0).floor().max(8.0) as usize)
        } else if (needed_rows as f32 * 16.0) <= roll_h {
            ((roll_h / needed_rows as f32).clamp(16.0, 22.0), needed_rows)
        } else {
            (18.0_f32, (roll_h / 18.0).ceil().max(10.0) as usize)
        };
        let row_count = self
            .sketch
            .describe_chromatic_rows_fitted(self.sketch.span.start, 3, min_rows)
            .len();
        let total_grid_h = (row_count as f32 * row_h).max(roll_h);
        let needs_vscroll = (total_grid_h - roll_h) > 1.0;
        let vscroll_w = if needs_vscroll { 10.0 } else { 0.0 };
        (inner_w - gutter_w - vscroll_w).max(120.0)
    }

    pub fn effective_sketch_grid_w(&self) -> f32 {
        let l = self.layout();
        self.effective_sketch_grid_w_for(&l)
    }

    pub fn sketch_geometry(&self) -> TimelineGeometry {
        self.sketch_geometry_for(self.effective_sketch_grid_w())
    }

    /// Apply a Sketch canvas-local marquee rectangle `(x0, y0) .. (x1, y1)` to `self.sketch`,
    /// preserving `self.sketch_view.marquee_base` when Shift-box-selecting.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_sketch_marquee(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        grid_w: f32,
        row_h: f32,
        scroll_y: f32,
        row_midis: &[f64],
    ) -> usize {
        if row_midis.is_empty() || row_h <= 0.0 {
            return self.sketch.selected_count();
        }
        let g = self.sketch_geometry_for(grid_w);
        let rx0 = x0.min(x1);
        let rx1 = x0.max(x1);
        let ry0 = y0.min(y1);
        let ry1 = y0.max(y1);

        let b0 = g.x_to_beat(rx0);
        let b1 = g.x_to_beat(rx1);
        let t0 = ScoreTick(self.sketch.span.start.0 + (b0 * CANONICAL_PPQ as f64).floor() as i64);
        let t1 = ScoreTick(
            (self.sketch.span.start.0 + (b1 * CANONICAL_PPQ as f64).ceil() as i64).max(t0.0 + 1),
        );

        let max_ri = row_midis.len().saturating_sub(1) as isize;
        let ri_top = (((ry0 + scroll_y) / row_h).floor() as isize).clamp(0, max_ri) as usize;
        let ri_bot = (((ry1 + scroll_y) / row_h).floor() as isize).clamp(0, max_ri) as usize;
        let m_a = row_midis[ri_top];
        let m_b = row_midis[ri_bot];
        let lo = m_a.min(m_b) - 0.5;
        let hi = m_a.max(m_b) + 0.5;

        self.sketch.select_in_span_with_base(
            TickSpan { start: t0, end: t1 },
            (lo, hi),
            &self.sketch_view.marquee_base,
        )
    }

    pub fn auto_fit_sketch_camera(&mut self) {
        let grid_w = self.effective_sketch_grid_w().max(200.0);
        let total_beats = self.sketch_total_beats().max(1.0);
        let fit_ppb = (grid_w as f64) / total_beats;
        if fit_ppb < 22.0 {
            let target_ppb = 28.0_f64.max(fit_ppb);
            self.sketch_view.camera = ArrangementCamera {
                zoom: (target_ppb / fit_ppb).max(1.0) as f32,
                px_per_beat: Some(target_ppb),
                scroll_beat: 0.0,
            };
        } else {
            self.sketch_view.camera = ArrangementCamera::default();
        }
        self.sketch_view.scroll_y = 0.0;
        self.sketch_view.scroll_needs_center = true;
    }

    pub fn zoom_sketch_at_x(&mut self, factor: f32, cursor_x: f32, origin_x: f32, grid_w: f32) {
        let total_beats = self.sketch_total_beats();
        self.sketch_view
            .camera
            .zoom_anchored_at_x(factor, cursor_x, origin_x, grid_w, total_beats);
        self.sync_live_bindings();
    }

    pub fn zoom_sketch_center(&mut self, factor: f32) {
        let grid_w = self.effective_sketch_grid_w().max(200.0);
        self.zoom_sketch_at_x(factor, grid_w * 0.5, 0.0, grid_w);
    }

    pub fn reset_sketch_zoom(&mut self) {
        self.sketch_view.camera = ArrangementCamera::default();
        self.sync_live_bindings();
    }

    pub fn pan_sketch(&mut self, delta_px: f32, grid_w: f32) {
        let total_beats = self.sketch_total_beats();
        if self
            .sketch_view
            .camera
            .pan_by_px(delta_px, grid_w, total_beats)
        {
            self.sync_live_bindings();
        }
    }

    pub fn set_sketch_scroll_beat(&mut self, scroll_beat: f64) {
        let grid_w = self.effective_sketch_grid_w().max(200.0);
        let total_beats = self.sketch_total_beats();
        if self
            .sketch_view
            .camera
            .set_scroll_beat(scroll_beat, grid_w, total_beats)
        {
            self.sync_live_bindings();
        }
    }

    pub fn scroll_sketch_y(&mut self, delta_y: f32, max_scroll_y: f32) {
        self.sketch_view.scroll_needs_center = false;
        self.sketch_view.scroll_y =
            (self.sketch_view.scroll_y + delta_y).clamp(0.0, max_scroll_y.max(0.0));
    }

    pub fn set_sketch_scroll_y(&mut self, scroll_y: f32, max_scroll_y: f32) {
        self.sketch_view.scroll_needs_center = false;
        self.sketch_view.scroll_y = scroll_y.clamp(0.0, max_scroll_y.max(0.0));
    }

    /// Compute the effective vertical pixel scroll inside Sketch: when `sketch_scroll_needs_center`
    /// is true (fresh track/range load), centers the viewport tightly on the sounding notes' median pitch!
    pub fn effective_sketch_scroll_y(
        &self,
        rows: &[muz_sketch::RowDescriptor],
        row_h: f32,
        viewport_h: f32,
    ) -> f32 {
        let total_h = rows.len() as f32 * row_h;
        let max_scroll = (total_h - viewport_h).max(0.0);
        if max_scroll <= 0.5 {
            return 0.0;
        }
        if self.sketch_view.scroll_needs_center {
            if let Some(med) = self.sketch.median_midi() {
                let target_i = med.round() as i16;
                if let Some((ri, _)) = rows
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, rd)| (rd.row_index - target_i).abs())
                {
                    let center_y = ri as f32 * row_h + row_h * 0.5;
                    return (center_y - viewport_h * 0.5).clamp(0.0, max_scroll);
                }
            }
            return (max_scroll * 0.5).clamp(0.0, max_scroll);
        }
        self.sketch_view.scroll_y.clamp(0.0, max_scroll)
    }

    pub fn discard_sketch_draft(&mut self) {
        let key = self.sketch_draft_key(&self.sketch);
        self.sketch_drafts.remove(&key);
        self.sketch.notes = self.sketch_baseline_notes.clone();
        self.sketch_view.pinned_notice = None;
        self.set_status("Sketch draft discarded");
    }

    pub fn open_sketch_on_selection(&mut self) {
        self.shell.stage = Stage::Timeline;
        self.shell.dock = Some(Dock::Sketch);
        if !self.is_sketch_dirty() {
            self.reload_sketch_for_target(false);
        }
        self.set_status("Sketch opened");
        self.sync_live_bindings();
    }

    pub fn sync_keyboard_to_playhead(&mut self) {
        let part_id = self
            .topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.part_id.as_deref())
            .unwrap_or("lead");
        let tick = self.playhead_tick();
        self.keyboard
            .sync_from_spine(&self.topology.spine, part_id, tick);
        self.last_chord_sync = self.active_chord_label();
        self.last_section_sync = self
            .active_section()
            .map(|s| s.id.clone())
            .unwrap_or_default();
    }

    // ---- Live Mixer, Safe Relative Drag, & 1-Record-Per-Control Persistence ----

    pub fn push_live_mix(&self) {
        if self.loading_seq.is_none()
            && let Some(eng) = &self.services.engine
        {
            let mix = compute_live_mix_state(self.mix_reference_topology(), &self.strips);
            eng.send(EngineCmd::SetAllMix {
                overrides: mix.overrides,
                muted_edges: mix.muted_edges,
            });
            self.sync_score_muted_nodes();
        }
    }

    pub fn toggle_mute(&mut self, strip_idx: usize) {
        if self.strip_captured(strip_idx) {
            return;
        }
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.mute = !st.mute;
            let mute = st.mute;
            let id = st.id.clone();
            self.refresh_bus_group_mix();
            self.audio_mix_changed();
            self.push_live_mix();
            self.set_status(format!("{id} {}", if mute { "muted" } else { "unmuted" }));
        }
    }

    pub fn toggle_solo(&mut self, strip_idx: usize) {
        if self.strip_captured(strip_idx) {
            return;
        }
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.solo = !st.solo;
            let solo = st.solo;
            let id = st.id.clone();
            if !st.is_bus
                && let Some(tr) = self.topology.tracks.iter_mut().find(|t| t.track_id == id)
            {
                tr.solo = solo;
            }
            self.refresh_bus_group_mix();
            self.audio_mix_changed();
            self.push_live_mix();
            self.set_status(format!("{id} {}", if solo { "soloed" } else { "unsoloed" }));
        }
    }

    pub fn set_strip_gain_db(&mut self, strip_idx: usize, gain_db: f32, stage_change: bool) {
        if self.strip_captured(strip_idx) {
            return;
        }
        let Some(st) = self.strips.get_mut(strip_idx) else {
            return;
        };
        let previous = st.gain_db;
        st.gain_db = gain_db.clamp(-60.0, 6.0);
        let id = st.id.clone();
        let from_v = st.default_gain_db;
        let to_v = st.gain_db;
        if previous != to_v {
            self.audio_mix_changed();
        }
        self.push_live_mix();
        if stage_change {
            self.stage_or_coalesce_param_override(
                id,
                ParamIdx(0),
                "gain_db".into(),
                from_v,
                to_v,
                format!("{to_v:+.1} dB"),
            );
        }
    }

    pub fn set_strip_pan(&mut self, strip_idx: usize, pan: f32, stage_change: bool) {
        if self.strip_captured(strip_idx) {
            return;
        }
        let Some(st) = self.strips.get_mut(strip_idx) else {
            return;
        };
        let previous = st.pan;
        st.pan = pan.clamp(-1.0, 1.0);
        let id = st.id.clone();
        let from_v = st.default_pan;
        let to_v = st.pan;
        if previous != to_v {
            self.audio_mix_changed();
        }
        self.push_live_mix();
        if stage_change {
            self.stage_or_coalesce_param_override(
                id,
                ParamIdx(1),
                "pan".into(),
                from_v,
                to_v,
                format_pan_short(to_v),
            );
        }
    }

    pub fn set_strip_param_norm(
        &mut self,
        strip_idx: usize,
        param_slot: usize,
        norm: f32,
        stage_change: bool,
    ) {
        if self.strip_captured(strip_idx) {
            return;
        }
        let Some(strip) = self.strips.get_mut(strip_idx) else {
            return;
        };
        let Some(p) = strip.params.get_mut(param_slot) else {
            return;
        };
        let clamped = norm.clamp(0.0, 1.0);
        let value = norm_to_param(clamped, p.scale);
        let previous = p.value;
        p.normalized = clamped;
        p.value = value;
        p.formatted = format_param_value(value, p.scale);

        let node_id = p.node_id;
        let node_path = p.node_path.clone();
        let param_idx = p.param_idx;
        let param_id = p.param_id.clone();
        let from_value = p.default_value;
        let formatted = p.formatted.clone();

        if previous != value {
            self.audio_mix_changed();
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetDeviceParam {
                node_id,
                param: param_idx,
                value,
            });
        }

        if stage_change {
            self.stage_or_coalesce_param_override(
                node_path, param_idx, param_id, from_value, value, formatted,
            );
        }
    }

    /// Stage a parameter, fader or pan move. A control has at most one pending record:
    /// a repeated move stages a new record and supersedes the previous one through the
    /// store (record files are never rewritten or removed), and moving back to the source
    /// value withdraws the pending record.
    ///
    /// Track and bus strips stage `gain_db` / `pan` on the track or bus id; device knobs
    /// stage the `DeviceSpec` parameter id on the device's node path.
    ///
    /// The store write runs on the desk worker, which stages the move from the value the
    /// source on disk has at that moment (see [`crate::desk_worker`]); the card arrives
    /// with its result.
    pub fn stage_or_coalesce_param_override(
        &mut self,
        node_path: String,
        param: ParamIdx,
        param_id: String,
        from_value: f32,
        to_value: f32,
        formatted_to: String,
    ) {
        let held = self
            .changes
            .iter()
            .find(|c| {
                single_param_control(&c.record)
                    .is_some_and(|(n, p)| n == node_path && p == param_id)
            })
            .map(|c| c.record.ulid.clone());
        let summary = format!("{node_path} · {param_id} → {formatted_to}");
        // A move on a bus strip edits that bus on purpose, so it acknowledges that the bus is
        // shared by every track feeding it.
        let root_id = node_path.split('.').next().unwrap_or_default();
        let acknowledged_shared_buses = if self
            .workspace
            .topology
            .buses
            .iter()
            .any(|b| b.bus_id == root_id)
        {
            vec![root_id.to_owned()]
        } else {
            Default::default()
        };
        let record = ChangeRecord {
            ulid: generate_ulid(),
            base_revision: self.revision,
            base_tree_digest: EMBEDDED_TREE_DIGEST.into(),
            summary,
            mutations: vec![ChangeMutation::Param(ParamOverrideOp {
                node_path,
                param,
                param_id,
                from_value,
                to_value,
            })],
            target_file: None,
            acknowledged_shared_buses,
        };
        self.send_desk_command(
            DeskCommand::StageParam {
                record: Box::new(record),
                held,
            },
            None,
        );
    }

    pub fn unsaved_mix_change_count(&self) -> usize {
        self.changes
            .iter()
            .filter(|c| c.lens_grade == LensKind::Iso)
            .count()
    }

    pub fn discard_all_mix_changes(&mut self) {
        let mut idx = self.changes.len();
        while idx > 0 {
            idx -= 1;
            if self
                .changes
                .get(idx)
                .is_some_and(|c| c.lens_grade == LensKind::Iso)
            {
                self.revert_change_card(idx);
            }
        }
        if self.unsaved_mix_change_count() == 0 {
            self.set_status("Discarded unsaved mix edits");
        }
    }

    /// Apply every pending mix edit on the desk worker. Records staged before the source
    /// last changed are rebased first, and each apply moves the tree digest and the
    /// revision, so the store rebases the remaining records between applies. A record that
    /// cannot be applied stays pending and is reported; the others still apply. The source
    /// is recompiled once for the whole batch.
    pub fn apply_all_mix_changes(&mut self) {
        let records: Vec<ChangeRecord> = self
            .changes
            .iter()
            .filter(|c| c.lens_grade == LensKind::Iso)
            .map(|c| c.record.clone())
            .collect();
        if records.is_empty() {
            return;
        }
        self.request_apply(records, true);
    }

    fn request_apply(&mut self, records: Vec<ChangeRecord>, batch: bool) {
        let progress = if records.len() > 1 {
            format!("Applying {} edits…", records.len())
        } else {
            "Applying edit…".to_owned()
        };
        let cmd = if self.project_root.is_some() {
            DeskCommand::Apply {
                records: records.into_iter().map(|r| (r.ulid, r.summary)).collect(),
                rebase_first: batch,
                batch,
            }
        } else {
            DeskCommand::ApplyInMemory {
                workspace: Box::new(self.workspace.clone()),
                records,
                batch,
            }
        };
        self.send_desk_command(cmd, Some(&progress));
    }

    pub fn stage_sketch_override(&mut self) -> Result<String, String> {
        let record = self.stage_sketch_record()?;
        Ok(record.ulid)
    }

    /// Stage the sketch as an edit and apply it at once: both run on the desk worker, in
    /// that order.
    pub fn stage_and_apply_sketch_override(&mut self) -> Result<String, String> {
        let record = self.stage_sketch_record()?;
        let ulid = record.ulid.clone();
        self.request_apply(vec![record], false);
        Ok(ulid)
    }

    /// Build the sketch's change record and send it to the desk worker to stage; the card
    /// arrives with its result.
    fn stage_sketch_record(&mut self) -> Result<ChangeRecord, String> {
        let ulid = generate_ulid();
        let summary = format!(
            "{} · bars {} ({} notes)",
            self.sketch.part_id,
            self.format_span_bars(self.sketch.span),
            self.sketch.notes.len()
        );
        let record = self
            .sketch
            .to_change_record(&ulid, self.revision, EMBEDDED_TREE_DIGEST, summary.clone())
            .map_err(|e| {
                self.set_error(format!("Cannot stage sketch: {e}"));
                e.to_string()
            })?;
        let key = self.sketch_draft_key(&self.sketch);
        self.sync_sketch_draft();
        self.pending_stage_drafts
            .insert(record.ulid.clone(), (key, self.sketch.edit_version()));
        self.send_desk_command(
            DeskCommand::StageRecord {
                record: Box::new(record.clone()),
            },
            None,
        );
        Ok(record)
    }

    /// Apply one card on the desk worker. The result (new revision, recompiled source, or
    /// the reason it was refused) arrives by message; `Err` only when there is no such card.
    pub fn apply_change_card(&mut self, card_idx: usize) -> Result<(), String> {
        let Some(card) = self.changes.get(card_idx) else {
            return Err("change card not found".into());
        };
        let record = card.record.clone();
        self.request_apply(vec![record], false);
        Ok(())
    }

    pub fn rebase_all_changes(&mut self) {
        if self.project_root.is_none() {
            self.set_status("No project folder open for updating edits");
            return;
        }
        self.send_desk_command(DeskCommand::Rebase, Some("Updating pending edits…"));
    }

    /// Discard a card's record through the store on the desk worker; its controls return to
    /// the source value when the store has withdrawn it.
    pub fn revert_change_card(&mut self, card_idx: usize) {
        let Some(card) = self.changes.get(card_idx) else {
            return;
        };
        let cmd = DeskCommand::Withdraw {
            ulid: card.record.ulid.clone(),
            control: single_param_control(&card.record),
        };
        self.send_desk_command(cmd, None);
    }

    // ---- Per-Track Freeze, Measure CPU, & Background Render & Play ----

    pub fn strip_cpu_pct(&self, strip: &StripInfo) -> f32 {
        let mut sum = 0.0_f32;
        for nid in &strip.chain_nodes {
            if let Some(&live) = self.node_cpu_pct.get(nid) {
                sum += live;
            } else if let Some(&meas) = self.measured_cpu_pct.get(nid) {
                sum += meas;
            }
        }
        sum
    }

    pub fn freeze_status_for(&self, track_id: &str) -> FreezeStatus {
        self.freeze_states
            .get(track_id)
            .cloned()
            .unwrap_or(FreezeStatus::Live)
    }

    pub fn active_bg_job(&self) -> Option<&BgJobEntry> {
        self.bg_jobs.last_key_value().map(|(_, job)| job)
    }

    pub fn active_bg_job_of_kind(&self, kind: &BgJobKind) -> Option<&BgJobEntry> {
        self.bg_jobs.values().find(|job| &job.kind == kind)
    }

    pub fn cancel_bg_job_of_kind(&mut self, kind: &BgJobKind) {
        self.cancel_bg_job_kind(kind);
    }

    pub fn toggle_diagnostics_tab(&mut self, tab: DiagnosticsTab) {
        if self.shell.show_diagnostics_popover && self.shell.diagnostics_tab == tab {
            self.shell.show_diagnostics_popover = false;
        } else {
            self.shell.diagnostics_tab = tab;
            self.shell.show_diagnostics_popover = true;
            self.shell.show_engine_popover = false;
        }
    }

    pub(crate) fn register_bg_job(&mut self, kind: BgJobKind, label: String) -> BgJobEntry {
        self.cancel_bg_job_kind(&kind);
        self.next_bg_job_id += 1;
        let job = BgJobEntry {
            stamp: BgJobStamp {
                job_id: self.next_bg_job_id,
                target: self.compile_target_path.clone(),
                source_generation: self.source_generation,
            },
            kind,
            label,
            progress_pct: Arc::new(AtomicU8::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        self.bg_jobs.insert(job.stamp.job_id, job.clone());
        job
    }

    fn spawn_bg_job<T: Send + 'static>(
        &mut self,
        job: BgJobEntry,
        name: &str,
        work: impl FnOnce(&BgJobEntry) -> Result<T, String> + Send + 'static,
        completion: impl FnOnce(BgJobStamp, Result<T, String>) -> BgCompletion + Send + 'static,
    ) {
        let tx = self.services.bg_jobs.sender();
        let waker = self.services.waker.0.clone();
        let stamp = job.stamp.clone();
        let kind = job.kind.clone();
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                if job.cancel.load(Ordering::Relaxed) {
                    return;
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&job)))
                    .unwrap_or_else(|_| Err("background worker panicked".into()));
                if !job.cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(completion(job.stamp, result));
                    if let Some(wake) = waker {
                        wake();
                    }
                }
            });
        if let Err(err) = spawned {
            self.cancel_bg_job(stamp.job_id);
            self.report_bg_job_error(Some(stamp), kind, err.to_string());
        }
    }

    fn report_bg_job_error(&mut self, job: Option<BgJobStamp>, kind: BgJobKind, message: String) {
        self.set_error(&message);
        self.bg_job_errors.push(BgJobError { job, kind, message });
    }

    fn finish_bg_job(&mut self, stamp: &BgJobStamp) -> Option<BgJobEntry> {
        let entry = self.bg_jobs.get(&stamp.job_id)?;
        if entry.stamp != *stamp || entry.cancel.load(Ordering::Relaxed) {
            return None;
        }
        if self.compile_target_path != stamp.target
            || (self.source_generation != stamp.source_generation
                && self.bounce_artifact_job_id() != Some(stamp.job_id))
        {
            self.cancel_bg_job(stamp.job_id);
            return None;
        }
        let entry = self.bg_jobs.remove(&stamp.job_id)?;
        self.clear_bg_job_activity(&entry.kind);
        Some(entry)
    }

    fn clear_bg_job_activity(&mut self, kind: &BgJobKind) {
        match kind {
            BgJobKind::Abx => self.abx.rendering = false,
            BgJobKind::Vocals => self.synthesizing_vocals = false,
            _ => {}
        }
    }

    fn cancel_bg_job_kind(&mut self, kind: &BgJobKind) {
        if let Some((&id, _)) = self.bg_jobs.iter().find(|(_, job)| job.kind == *kind) {
            self.cancel_bg_job(id);
        }
    }

    pub fn cancel_bg_job(&mut self, id: BgJobId) {
        if let Some(job) = self.bg_jobs.remove(&id) {
            job.cancel.store(true, Ordering::Relaxed);
            self.clear_bg_job_activity(&job.kind);
            match job.kind {
                BgJobKind::Freeze(track) => {
                    self.freeze_states.insert(track, FreezeStatus::Live);
                }
                BgJobKind::Bounce => self.mark_bounce_cancelled(id),
                _ => {}
            }
        }
    }

    fn cancel_bg_jobs_except(&mut self, keep: Option<BgJobId>) {
        let ids: Vec<_> = self
            .bg_jobs
            .keys()
            .copied()
            .filter(|id| Some(*id) != keep)
            .collect();
        for id in ids {
            self.cancel_bg_job(id);
        }
    }

    pub fn cancel_active_bg_job(&mut self) {
        if let Some(job) = self.active_bg_job() {
            self.cancel_bg_job(job.stamp.job_id);
        }
    }

    fn poll_freeze_progress(&mut self) -> bool {
        let mut changed = false;
        for job in self.bg_jobs.values() {
            if let BgJobKind::Freeze(track) = &job.kind
                && let Some(status) = self.freeze_states.get_mut(track)
            {
                let pct = job.progress_pct.load(Ordering::Relaxed);
                if pct > 0 && *status != FreezeStatus::Freezing(pct) {
                    *status = FreezeStatus::Freezing(pct);
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn toggle_freeze_track(&mut self, strip_idx: usize) {
        let Some(strip) = self.strips.get(strip_idx) else {
            return;
        };
        let id = strip.id.clone();
        let target = if strip.is_bus {
            FreezeTarget::Bus(id.clone())
        } else {
            FreezeTarget::Track(id.clone())
        };
        match self.freeze_status_for(&id) {
            FreezeStatus::Frozen => {
                if let Err(err) = self.unfreeze(&id) {
                    self.report_bg_job_error(None, BgJobKind::Freeze(id), err.to_string());
                }
            }
            FreezeStatus::Freezing(_) | FreezeStatus::Queued => {
                self.cancel_bg_job_kind(&BgJobKind::Freeze(id))
            }
            FreezeStatus::Live | FreezeStatus::OutOfDate | FreezeStatus::Failed(_) => {
                let _ = self.start_freeze(target);
            }
        }
    }

    pub fn start_freeze_track(&mut self, track_id: String) -> Result<(), FreezeRejectReason> {
        self.start_freeze(FreezeTarget::Track(track_id))
    }

    pub fn start_measure_cpu(&mut self) {
        let ws = self.workspace.clone();
        let sr = self.telemetry.sample_rate.max(DEFAULT_SAMPLE_RATE);
        let job = self.register_bg_job(BgJobKind::MeasureCpu, "Measuring CPU".into());
        self.set_status("Measuring per-track CPU…");
        self.spawn_bg_job(
            job,
            "mz-measure-cpu",
            move |entry| {
                crate::engine::measure_piece_cpu_monitored(
                    &ws,
                    sr,
                    &entry.cancel,
                    &entry.progress_pct,
                )
                .map_err(|e| e.to_string())
            },
            |job, result| BgCompletion::CpuMeasured { job, result },
        );
    }

    pub fn start_render_and_play(&mut self) {
        self.toggle_cached_render_play();
    }

    pub fn stop_render_and_play(&mut self) {
        self.return_to_live_playback();
    }

    // ---- Collaboration Notes & Honest Requests / A/B/X ----

    pub fn sync_note_scope_from_context(&mut self) {
        if self.review.note_scope_cleared {
            return;
        }
        self.review.note_scope_bars = self
            .selection
            .bars
            .or(self.loop_span)
            .or_else(|| self.active_section().map(|s| s.span));
        self.review.note_scope_track = Some(self.selected_track);
    }

    pub fn clear_note_scope(&mut self) {
        self.review.note_scope_cleared = true;
        self.review.note_scope_bars = None;
        self.review.note_scope_track = None;
    }

    pub fn reset_note_scope_to_selection(&mut self) {
        self.review.note_scope_cleared = false;
        self.sync_note_scope_from_context();
    }

    pub fn note_scope_label(&self) -> Option<String> {
        let bars = self
            .review
            .note_scope_bars
            .map(|sp| format!("Bars {}", self.format_span_bars(sp)));
        let track = self
            .review
            .note_scope_track
            .and_then(|ti| self.topology.tracks.get(ti))
            .map(|t| t.track_id.clone());
        match (bars, track) {
            (Some(b), Some(t)) => Some(format!("{b} · {t}")),
            (Some(b), None) => Some(b),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        }
    }

    pub fn save_note(&mut self) {
        let body = self.review.note_draft.text.trim().to_owned();
        if body.is_empty() {
            return;
        }
        let ulid = generate_ulid();
        // Anchor explicitly to the visible scope chip — NEVER the hidden Sketch window!
        let span = self.review.note_scope_bars;
        let section = span
            .and_then(|sp| {
                self.topology
                    .spine
                    .sections
                    .iter()
                    .find(|s| sp.start >= s.span.start && sp.start < s.span.end)
                    .map(|s| s.id.clone())
            })
            .or_else(|| self.active_section().map(|s| s.id.clone()));
        let part_id = self
            .review
            .note_scope_track
            .and_then(|ti| self.topology.tracks.get(ti))
            .and_then(|t| t.part_id.clone().or_else(|| Some(t.track_id.clone())));
        let record = NoteRecord {
            ulid: ulid.clone(),
            base_revision: self.revision,
            section,
            span,
            part_id,
            body,
            attached_changes: self.changes.iter().map(|c| c.record.ulid.clone()).collect(),
        };
        // The store write runs on the desk worker; the draft is cleared when it is saved.
        self.send_desk_command(
            DeskCommand::WriteNote {
                record: Box::new(record),
            },
            Some("Saving note…"),
        );
    }

    pub fn select_request_candidate(&mut self, req_idx: usize, candidate_id: &str) {
        self.review.pending_request_choice = Some((req_idx, candidate_id.to_owned()));
        self.review.confirm_unauditioned_req = None;
    }

    pub fn send_pending_request_answer(&mut self, req_idx: usize) {
        let Some((idx, cand_id)) = self.review.pending_request_choice.clone() else {
            self.set_status("Choose a candidate before sending your answer");
            return;
        };
        if idx != req_idx {
            return;
        }
        let Some(req) = self.requests.get(req_idx) else {
            return;
        };
        // Guard unauditioned answer with a two-press confirmation when audio files exist
        let has_audio = req.candidates.iter().any(|c| c.audio_path.is_some());
        if has_audio
            && !self.review.auditioned_requests.contains(&req.ulid)
            && self.review.confirm_unauditioned_req != Some(req_idx)
        {
            self.review.confirm_unauditioned_req = Some(req_idx);
            self.set_status("Not auditioned yet — press Send answer again to confirm");
            return;
        }
        self.submit_request_answer(req_idx, &cand_id);
        self.review.pending_request_choice = None;
        self.review.confirm_unauditioned_req = None;
    }

    pub fn submit_request_answer(&mut self, req_idx: usize, candidate_id: &str) {
        let Some(req) = self.requests.get(req_idx).cloned() else {
            return;
        };
        let comment = {
            let trimmed = self.review.answer_comment.text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        let ulid = generate_ulid();
        let answer = AnswerRecord {
            ulid,
            request_ulid: req.ulid,
            chosen_candidate_id: Some(candidate_id.to_owned()),
            comment,
        };
        // The store write runs on the desk worker; the comment is cleared when it is saved.
        self.send_desk_command(
            DeskCommand::WriteAnswer {
                answer: Box::new(answer),
            },
            Some("Sending answer…"),
        );
    }

    /// Check whether a request's candidate audio files are present on disk (honest, never substitutes!).
    pub fn request_audio_status(&self, req_idx: usize) -> Result<Vec<(String, PathBuf)>, String> {
        let Some(req) = self.requests.get(req_idx) else {
            return Err("No listening request selected".into());
        };
        if req.candidates.len() < 2 {
            return Err("Request needs at least two candidates to compare".into());
        }
        let base_dir = self
            .project_root
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let mut resolved = Vec::new();
        for cand in &req.candidates {
            let Some(rel) = cand.audio_path.as_deref() else {
                return Err(format!("Candidate {} has no audio file attached", cand.id));
            };
            let full = base_dir.join(rel);
            if !full.is_file() {
                return Err(format!("Audio file missing for candidate {}", cand.id));
            }
            resolved.push((cand.label.clone(), full));
        }
        Ok(resolved)
    }

    /// Load candidate bounces for request `req_idx` asynchronously.
    /// NEVER substitutes live-vs-staged when a candidate audio file is missing!
    pub fn load_abx_for_request(&mut self, req_idx: usize) {
        match self.request_audio_status(req_idx) {
            Err(reason) => {
                self.cancel_bg_job_kind(&BgJobKind::Abx);
                self.abx.disabled_reason = Some(reason.clone());
                self.abx.clips_loaded = false;
                self.abx.compare_active = false;
                self.set_error(reason);
            }
            Ok(files) => {
                let req_ulid = self.requests[req_idx].ulid.clone();
                let job =
                    self.register_bg_job(BgJobKind::Abx, "Loading A/B/X candidate audio".into());
                self.abx.disabled_reason = None;
                self.abx.rendering = true;
                self.abx.active_request_ulid = Some(req_ulid.clone());
                let offset_secs = self
                    .review
                    .note_scope_bars
                    .map(|span| self.topology.spine.ticks_to_seconds(span.start).0)
                    .unwrap_or(0.0);
                self.set_status("Loading A/B/X candidate audio…");
                self.spawn_bg_job(
                    job,
                    "mz-abx-load",
                    move |entry| {
                        let count = files.len();
                        let mut loaded = Vec::new();
                        for (idx, (label, path)) in files.into_iter().enumerate() {
                            if entry.cancel.load(Ordering::Relaxed) {
                                break;
                            }
                            loaded.push(
                                BounceClip::load_file(&label, &path)
                                    .map_err(|err| format!("Failed to load {label}: {err}"))?,
                            );
                            entry
                                .progress_pct
                                .store(((idx + 1) * 100 / count) as u8, Ordering::Relaxed);
                        }
                        Ok(loaded)
                    },
                    move |job, result| BgCompletion::AbxReady {
                        job,
                        request_ulid: Some(req_ulid),
                        offset_secs,
                        result,
                    },
                );
            }
        }
    }

    /// Render an explicit Live-vs-Pending-Edits A/B comparison in the background,
    /// compiling the FULL piece (NEVER `sources[0]`, NEVER substituting A as B on failure!).
    pub fn prepare_live_vs_staged_abx(&mut self) {
        if self.changes.is_empty() {
            let reason = "No pending edits to compare against current source".to_owned();
            self.abx.disabled_reason = Some(reason.clone());
            self.set_status(reason);
            return;
        }
        let span = self
            .selection
            .bars
            .or(self.loop_span)
            .or_else(|| self.active_section().map(|s| s.span))
            .unwrap_or(self.sketch.span);
        let offset_secs = self.topology.spine.ticks_to_seconds(span.start).0;
        let ws_a = self.workspace.clone();
        let changes: Vec<ChangeRecord> = self.changes.iter().map(|c| c.record.clone()).collect();
        let project_root = self.project_root.clone();
        let sr = self.telemetry.sample_rate.max(DEFAULT_SAMPLE_RATE);
        let daemon = self.services.daemon.clone();
        let job = self.register_bg_job(BgJobKind::Abx, "Rendering A/B comparison".into());
        self.abx.rendering = true;
        self.abx.disabled_reason = None;
        self.set_status("Rendering A/B comparison in background…");
        self.spawn_bg_job(
            job,
            "mz-abx-render",
            move |entry| {
                let request = span_clip_request(&ensure_renderable_topology(&ws_a).spine, span, sr);
                let clip_a = match daemon_render(
                    daemon.as_ref(),
                    &ws_a,
                    &request,
                    sr,
                    &entry.cancel,
                    &entry.progress_pct,
                ) {
                    Some(rendered) => rendered.map(|output| {
                        let (l, r) = output.master;
                        BounceClip::from_planar("Current source", &l, &r, sr)
                    }),
                    None => render_workspace_span_monitored(
                        "Current source",
                        &ws_a,
                        span,
                        sr,
                        &entry.cancel,
                        &entry.progress_pct,
                    ),
                }
                .map_err(|e| format!("Failed rendering A: {e}"))?;
                if entry.cancel.load(Ordering::Relaxed) {
                    return Err("render cancelled".into());
                }
                let eval = evaluate_changes(&ws_a, &changes, project_root.as_deref())
                    .map_err(|e| format!("Failed compiling staged B: {e}"))?;
                if let Some((ulid, why)) = eval.failures.first() {
                    return Err(format!("Failed applying edit {ulid} for B: {why}"));
                }
                let clip_b = render_workspace_span_monitored(
                    "Pending edits",
                    &eval.workspace,
                    span,
                    sr,
                    &entry.cancel,
                    &entry.progress_pct,
                )
                .map_err(|e| format!("Failed rendering B: {e}"))?;
                Ok(vec![clip_a, clip_b])
            },
            move |job, result| BgCompletion::AbxReady {
                job,
                request_ulid: None,
                offset_secs,
                result,
            },
        );
    }

    pub fn install_abx_clips(&mut self, clips: Vec<BounceClip>, offset_secs: f64) {
        self.abx.rendering = false;
        self.abx.disabled_reason = None;
        if let Some(a) = clips.first() {
            self.abx.label_a = a.label.clone();
            self.abx.lufs_a = a.integrated_lufs.map(|v| v as f32);
        }
        if let Some(b) = clips.get(1) {
            self.abx.label_b = b.label.clone();
            self.abx.lufs_b = b.integrated_lufs.map(|v| v as f32);
        }
        self.abx.clips_loaded = clips.len() >= 2;
        self.abx.compare_active = self.abx.clips_loaded;
        if let Some(ulid) = self.abx.active_request_ulid.clone() {
            self.review.auditioned_requests.insert(ulid);
        }
        let hidden_x_is_b = self.abx.begin_trial();
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::LoadAbxClips {
                clips,
                offset_secs,
                enabled: self.abx.compare_active,
                hidden_x_is_b,
            });
            eng.send(EngineCmd::SwitchAbx(self.abx.active));
        }
        if let (Some(la), Some(lb)) = (self.abx.lufs_a, self.abx.lufs_b) {
            self.set_status(format!(
                "A/B/X ready · level matched ({la:.1} / {lb:.1} LUFS)"
            ));
        } else {
            self.set_status("A/B/X ready");
        }
    }

    pub fn switch_abx(&mut self, side: AbxSide) {
        self.abx.active = side;
        if let Some(ulid) = self.abx.active_request_ulid.clone() {
            self.review.auditioned_requests.insert(ulid);
        }
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SwitchAbx(side));
        }
        let lufs = self
            .abx
            .active_lufs()
            .map(|v| format!(" ({v:.1} LUFS)"))
            .unwrap_or_default();
        self.set_status(format!("Listening to {}{lufs}", side.label()));
    }

    pub fn toggle_abx_compare(&mut self) {
        if !self.abx.clips_loaded {
            if !self.requests.is_empty() {
                self.load_abx_for_request(
                    self.review
                        .expanded_request_idx
                        .min(self.requests.len() - 1),
                );
            } else {
                self.prepare_live_vs_staged_abx();
            }
            return;
        }
        self.abx.compare_active = !self.abx.compare_active;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxCompareActive(self.abx.compare_active));
        }
        self.set_status(if self.abx.compare_active {
            format!("Listening to {}, a render", self.abx.active.label())
        } else {
            "Returned to live playback".into()
        });
    }

    pub fn stop_abx_compare(&mut self) {
        self.abx.compare_active = false;
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxCompareActive(false));
        }
        self.set_status("Returned to live playback");
    }

    /// Reveal which clip X was; hiding it again starts the next trial with a fresh draw.
    pub fn toggle_abx_reveal(&mut self) {
        if !self.abx.revealed {
            self.abx.revealed = true;
            return;
        }
        let hidden_x_is_b = self.abx.begin_trial();
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::SetAbxHiddenX(hidden_x_is_b));
        }
    }

    // ---- Live Keyboard & Sketch Audition ----

    pub fn selected_instrument_node(&self) -> Option<NodeId> {
        self.topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.instrument_node)
            .or_else(|| self.topology.tracks.first().and_then(|t| t.instrument_node))
    }

    pub fn active_bpm(&self) -> f64 {
        match self.active_section().map(|s| &s.tempo) {
            Some(TempoCurve::ConstantBpm(bpm)) => *bpm,
            Some(TempoCurve::LinearRamp { start_bpm, .. }) => *start_bpm,
            Some(TempoCurve::PiecewisePoints(pts)) => pts.first().map_or(120.0, |p| p.1),
            None => 120.0,
        }
        .clamp(20.0, 360.0)
    }

    pub fn is_track_score_muted(&self, track_idx: usize) -> bool {
        self.topology
            .tracks
            .get(track_idx)
            .is_some_and(|t| self.score_muted_tracks.contains(&t.track_id))
    }

    pub fn is_selected_track_score_muted(&self) -> bool {
        self.is_track_score_muted(self.selected_track)
    }

    pub fn sync_score_muted_nodes(&self) {
        if let Some(eng) = &self.services.engine {
            let nodes: BTreeSet<NodeId> = self
                .topology
                .tracks
                .iter()
                .filter(|t| self.score_muted_tracks.contains(&t.track_id))
                .filter_map(|t| t.instrument_node)
                .collect();
            eng.send(EngineCmd::SetScoreMutedNodes(nodes));
        }
    }

    pub fn toggle_score_mute(&mut self, track_idx: usize) {
        let Some(track_id) = self
            .topology
            .tracks
            .get(track_idx)
            .map(|t| t.track_id.clone())
        else {
            return;
        };
        if self.frozen_bus_capturing_strip(&track_id).is_some() {
            return;
        }
        let muted = if self.score_muted_tracks.contains(&track_id) {
            self.score_muted_tracks.remove(&track_id);
            false
        } else {
            self.score_muted_tracks.insert(track_id.clone());
            true
        };
        self.audio_mix_changed();
        self.sync_score_muted_nodes();
        self.set_status(if muted {
            format!("Muted {track_id}'s written score (instrument & FX live for noodling)")
        } else {
            format!("Restored {track_id}'s written score")
        });
    }

    pub fn toggle_selected_track_score_mute(&mut self) {
        self.toggle_score_mute(self.selected_track);
    }

    pub fn handle_kb_event(&mut self, ev: KeyboardEvent) {
        let bpm = self.active_bpm();
        let tick = self
            .noodle
            .effective_tick(self.playhead_tick(), self.playing, bpm);
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle
                .handle_kb_event(self.services.engine.as_ref(), nid, ev, tick);
        }
        self.set_status(format!("Playing {}", self.selected_track_name()));
    }

    pub fn clear_noodle_buffer(&mut self) {
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::StopNoodleReplay);
        }
        self.noodle_replay_progress = None;
        self.noodle_replay_marquee = None;
        self.noodle.clear();
        self.set_status("Replay buffer cleared");
    }

    pub fn toggle_play_noodle_replay(&mut self) {
        if self.noodle_replay_progress.is_some() {
            if let Some(eng) = &self.services.engine {
                eng.send(EngineCmd::StopNoodleReplay);
            }
            self.noodle_replay_progress = None;
            self.set_status("Stopped replay buffer audition");
            return;
        }
        let payload = self.noodle.replay_payload();
        if payload.is_empty() {
            self.set_status("Replay buffer is empty");
            return;
        }
        let Some(nid) = self.selected_instrument_node() else {
            self.set_status("Selected track has no playable instrument");
            return;
        };
        let count = payload.len();
        let bpm = self.active_bpm();
        if let Some(eng) = &self.services.engine {
            eng.send(EngineCmd::PlayNoodleReplay {
                node_id: nid,
                notes: payload,
                bpm,
            });
        }
        self.noodle_replay_progress = Some(0.0);
        self.set_status(format!(
            "Auditioning {count} replay note(s) on {}",
            self.selected_track_name()
        ));
    }

    pub fn quantize_noodle_buffer(&mut self) {
        let step = self.sketch.grid.ticks().0.max(CANONICAL_PPQ / 16);
        let n = self.noodle.quantize(step);
        if n > 0 {
            self.set_status(format!(
                "Quantized {n} replay note(s) to {}",
                self.sketch.grid.label()
            ));
        }
    }

    pub fn transpose_noodle_buffer(&mut self, semitones: i16) {
        let n = self.noodle.transpose(semitones);
        if n > 0 {
            let dir = if semitones > 0 {
                format!("+{semitones}")
            } else {
                format!("{semitones}")
            };
            self.set_status(format!("Transposed {n} replay note(s) by {dir} st"));
        }
    }

    pub fn trim_noodle_to_selected(&mut self) {
        let dropped = self.noodle.trim_to_selected();
        if dropped > 0 {
            self.set_status(format!(
                "Trimmed replay buffer (kept {}, dropped {dropped})",
                self.noodle.captured.len()
            ));
        }
    }

    pub fn delete_noodle_selected(&mut self) {
        let dropped = self.noodle.delete_selected();
        if dropped > 0 {
            self.set_status(format!("Deleted {dropped} replay note(s)"));
        }
    }

    pub fn drop_last_noodle_note(&mut self) {
        if self.noodle.drop_last() {
            self.set_status(format!(
                "Dropped last replay note ({} remaining)",
                self.noodle.captured.len()
            ));
        }
    }

    pub fn audition_sketch_pitch(&mut self, midi: f64, velocity: f32) {
        let tick = self.playhead_tick();
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle
                .audition_preview(self.services.engine.as_ref(), nid, midi, velocity, tick);
        }
    }

    pub fn release_sketch_pitch(&mut self, midi: f64) {
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle
                .release_preview(self.services.engine.as_ref(), nid, midi);
        }
    }

    pub fn capture_noodle_into_sketch(&mut self) {
        let added = self.noodle.capture_into_sketch(&mut self.sketch);
        if added > 0 {
            self.sync_sketch_draft();
            self.set_status(format!("Sent {added} note(s) to Sketch"));
        } else {
            self.set_status("Play notes on Keys first to send to Sketch");
        }
    }

    pub fn panic_audition(&mut self) {
        let _ = self.keyboard.release_all();
        let _ = self.services.midi_router.release_all();
        self.keyboard.external_held.clear();
        self.noodle.panic(self.services.engine.as_ref());
    }

    /// Takes in how the engine uses the shared telemetry region; a region the desk cannot
    /// create, or another engine owns, is reported in the status line once per change.
    pub fn note_telemetry_region(&mut self, region: TelemetryRegion) -> bool {
        if region == self.services.telemetry_region {
            return false;
        }
        if let Some(text) = region.status_text() {
            self.set_status(text);
        }
        self.services.telemetry_region = region;
        true
    }

    /// Attaches to the daemon of the open project on a background thread, starting one when
    /// none runs (see [`crate::daemon_link`]). Nothing happens without a `daemon_config`, with
    /// attaching turned off, without a project folder, or when the daemon already serves it.
    pub fn start_daemon_attach(&mut self) {
        let Some(config) = self.services.daemon_config.clone().filter(|c| c.attach) else {
            return;
        };
        let Some(root) = self.project_root.clone().filter(|r| r.is_dir()) else {
            self.services.daemon = None;
            return;
        };
        let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
        if self
            .services
            .daemon
            .as_ref()
            .is_some_and(|d| d.root() == canonical)
        {
            return;
        }
        self.services.daemon = None;
        self.services.daemon_attach_seq += 1;
        let seq = self.services.daemon_attach_seq;
        let tx = self.services.bg_jobs.sender();
        let waker = self.services.waker.0.clone();
        let _ = std::thread::Builder::new()
            .name("mz-desk-daemon-attach".into())
            .spawn(move || {
                let result = DaemonLink::attach(&root, &config).map_err(|e| unattached_text(&e));
                let _ = tx.send(BgCompletion::DaemonAttached { seq, root, result });
                if let Some(w) = waker {
                    w();
                }
            });
    }

    /// Whether the desk can restart the daemon: it looks for one and may start one, and a
    /// project folder is open.
    pub fn can_restart_daemon(&self) -> bool {
        self.services
            .daemon_config
            .as_ref()
            .is_some_and(|c| c.attach && c.spawn.is_some())
            && self.project_root.as_ref().is_some_and(|r| r.is_dir())
    }

    /// A restart started by [`Self::restart_daemon`] has not finished yet.
    pub fn daemon_restarting(&self) -> bool {
        self.services.daemon_restarting
    }

    /// Stops the daemon on the desk's socket, whatever build it is and whatever it is doing
    /// (running jobs are cancelled), then starts a new one for the open project and attaches
    /// to it, on a background thread. Applies and renders run in the desk until it is back.
    pub fn restart_daemon(&mut self) {
        if !self.can_restart_daemon() || self.services.daemon_restarting {
            return;
        }
        let (Some(config), Some(root)) = (
            self.services.daemon_config.clone(),
            self.project_root.clone(),
        ) else {
            return;
        };
        self.services.daemon = None;
        self.use_daemon_in_worker();
        self.services.daemon_restarting = true;
        self.services.daemon_attach_seq += 1;
        let seq = self.services.daemon_attach_seq;
        self.set_status("Restarting mz-daemon…");
        let tx = self.services.bg_jobs.sender();
        let waker = self.services.waker.0.clone();
        let _ = std::thread::Builder::new()
            .name("mz-desk-daemon-restart".into())
            .spawn(move || {
                let result = restart_daemon_link(&root, &config);
                let _ = tx.send(BgCompletion::DaemonAttached { seq, root, result });
                if let Some(w) = waker {
                    w();
                }
            });
    }

    /// Uses `config` from now on and, when it attaches, attaches on the calling thread
    /// (headless checks and tests; a running desk attaches in [`Self::start_daemon_attach`]).
    pub fn attach_daemon_now(&mut self, config: DaemonLinkConfig) -> Result<(), String> {
        self.services.daemon_config = Some(config.clone());
        self.services.daemon = None;
        self.services.daemon_attach_seq += 1;
        if !config.attach {
            self.use_daemon_in_worker();
            return Ok(());
        }
        let Some(root) = self.project_root.clone() else {
            return Err("no project folder is open".into());
        };
        let result = DaemonLink::attach(&root, &config).map_err(|e| unattached_text(&e));
        let ok = result.as_ref().map(|_| ()).map_err(Clone::clone);
        self.finish_daemon_attach(root, result);
        ok
    }

    fn finish_daemon_attach(&mut self, root: PathBuf, result: Result<DaemonLink, String>) {
        if self.project_root.as_deref() != Some(root.as_path()) {
            return;
        }
        match result {
            Ok(link) => {
                self.set_status(link.status_text());
                self.services.daemon = Some(link);
            }
            Err(text) => {
                self.services.daemon = None;
                self.set_status(text);
            }
        }
        self.use_daemon_in_worker();
    }

    fn use_daemon_in_worker(&mut self) {
        // Applies go through the daemon from now on (or keep refusing to bypass it), after
        // the commands the worker already holds.
        self.send_desk_command(
            DeskCommand::UseDaemon {
                link: self.services.daemon.clone(),
                config: self.services.daemon_config.clone(),
            },
            None,
        );
    }

    /// Record the audio producer's scheduling; a refusal of real-time priority is reported
    /// once in the status line. Returns `true` when it changed.
    pub fn note_audio_scheduling(&mut self, sched: RealtimeScheduling) -> bool {
        if sched == self.services.audio_scheduling {
            return false;
        }
        self.services.audio_scheduling = sched;
        match sched {
            RealtimeScheduling::Denied { errno, rlimit } => {
                self.set_status(format!(
                    "Audio runs without real-time priority (errno {errno}, RLIMIT_RTPRIO {})",
                    rlimit.map_or_else(|| "unlimited".to_owned(), |l| l.to_string())
                ));
            }
            RealtimeScheduling::Unsupported => {
                self.set_status("Audio runs without real-time priority on this platform");
            }
            RealtimeScheduling::NotRequested | RealtimeScheduling::Fifo { .. } => {}
        }
        true
    }

    // ---- Hardware MIDI Input ----

    /// Open the hardware MIDI input the session asked for, unless one is already open.
    /// A silent session never opens it; asking for it there is reported, not ignored.
    pub fn ensure_midi_input(&mut self, waker: Option<Waker>) {
        let Some(req) = self.services.midi_input_request.clone() else {
            return;
        };
        if self.services.midi_input.is_some() {
            return;
        }
        if self.silent {
            self.services.midi_input_request = None;
            self.set_error("Hardware MIDI input is off in a silent session");
            return;
        }
        match MidiInputLink::open(&req, waker) {
            Ok(link) => {
                self.services.midi_router = MidiInputRouter::new(req.channel);
                self.set_status(format!("MIDI input from {}", link.sources().join(", ")));
                self.services.midi_input = Some(link);
            }
            Err(e) => {
                self.services.midi_input_request = None;
                self.set_error(e.to_string());
            }
        }
    }

    /// Route everything the hardware MIDI input queued onto the keyboard path. Returns
    /// `true` when anything arrived.
    pub fn poll_midi_input(&mut self) -> bool {
        let Some(link) = self.services.midi_input.clone() else {
            return false;
        };
        let events = link.drain();
        if events.is_empty() {
            return false;
        }
        for ev in events {
            match ev {
                MidiInputEvent::Message(msg) => match self.services.midi_router.route(msg) {
                    MidiRoute::Events(kb_events) => {
                        for kb in kb_events {
                            self.play_midi_keyboard_event(kb);
                        }
                    }
                    MidiRoute::OtherChannel => {}
                    MidiRoute::Unsupported(msg) => {
                        self.services.midi_ignored += 1;
                        if self.services.midi_ignored == 1 {
                            let kind = match msg {
                                muz_kb::MidiMsg::PitchBend { .. } => "pitch bend".to_owned(),
                                muz_kb::MidiMsg::Cc { controller, .. } => {
                                    format!("controller {controller}")
                                }
                                _ => "message".to_owned(),
                            };
                            self.set_status(format!(
                                "MIDI {kind} is not played by the desk keyboard"
                            ));
                        }
                    }
                },
                MidiInputEvent::Failed(e) => {
                    for kb in self.services.midi_router.release_all() {
                        self.play_midi_keyboard_event(kb);
                    }
                    self.services.midi_input = None;
                    self.services.midi_input_request = None;
                    self.set_error(format!(
                        "MIDI input stopped: {} failed (errno {})",
                        e.func, e.errno
                    ));
                    break;
                }
            }
        }
        true
    }

    fn play_midi_keyboard_event(&mut self, ev: KeyboardEvent) {
        match ev {
            KeyboardEvent::NoteOn { pitch, .. } => self.keyboard.set_external_note(pitch, true),
            KeyboardEvent::NoteOff { pitch } => self.keyboard.set_external_note(pitch, false),
            KeyboardEvent::SustainPedal { .. } => {}
        }
        self.handle_kb_event(ev);
    }

    // ---- Sketch Controls ----

    pub fn switch_sketch_space(&mut self, space: SketchCoordinateSpace) {
        if self.sketch.switch_space(space).is_ok() {
            self.sync_sketch_draft();
            self.set_status(format!("Sketch notation: {space:?}"));
        }
    }

    pub fn set_sketch_highlight(&mut self, hl: SketchHighlight) {
        self.sketch_view.highlight = hl;
        let lbl = match hl {
            SketchHighlight::Off => "Off",
            SketchHighlight::Scale => "Scale",
            SketchHighlight::Chord => "Chord",
        };
        self.set_status(format!("Sketch highlight: {lbl}"));
    }

    pub fn cycle_sketch_grid(&mut self) {
        let cur = GridDivision::ALL
            .iter()
            .position(|&g| g == self.sketch.grid)
            .unwrap_or(4);
        self.sketch.grid = GridDivision::ALL[(cur + 1) % GridDivision::ALL.len()];
        self.set_status(format!("Snap grid: {}", self.sketch.grid.label()));
    }

    pub fn toggle_boundary_policy(&mut self) {
        self.sketch.boundary_policy = match self.sketch.boundary_policy {
            BoundaryPolicy::ForbidCrossingSustains => BoundaryPolicy::ClipIncomingSustainsAtStart,
            BoundaryPolicy::ClipIncomingSustainsAtStart => BoundaryPolicy::ForbidCrossingSustains,
        };
        let msg = match self.sketch.boundary_policy {
            BoundaryPolicy::ClipIncomingSustainsAtStart => {
                "Held notes entering window will be trimmed"
            }
            BoundaryPolicy::ForbidCrossingSustains => "Held notes entering window are protected",
        };
        self.set_status(msg);
    }

    // ---- Piece-First Source Tree ----

    pub fn source_tree_groups(&self) -> Vec<SourceTreeGroup> {
        let entry_path = pick_default_source_path(
            &self.workspace,
            self.project_root.as_deref(),
            self.compile_target_path.as_deref(),
        );
        let mut piece_files = Vec::new();
        let mut project_modules = Vec::new();
        let mut std_files = Vec::new();
        let mut pack_files = Vec::new();

        for path in self.workspace.sources.keys() {
            let norm = path.to_string_lossy().replace('\\', "/");
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.mz")
                .to_owned();
            let is_entry = entry_path.as_ref() == Some(path);

            let is_std = norm.contains("/std/") || norm.starts_with("std/");
            let is_pack = norm.contains("/packs/") || norm.starts_with("packs/");

            if is_std {
                let rel = norm
                    .find("std/")
                    .map(|i| norm[i..].to_owned())
                    .unwrap_or_else(|| file_name.clone());
                std_files.push(SourceTreeFile {
                    path: path.clone(),
                    display_name: file_name,
                    rel_path: rel,
                    is_entry: false,
                });
            } else if is_pack {
                let rel = norm
                    .find("packs/")
                    .map(|i| norm[i..].to_owned())
                    .unwrap_or_else(|| file_name.clone());
                pack_files.push(SourceTreeFile {
                    path: path.clone(),
                    display_name: file_name,
                    rel_path: rel,
                    is_entry: false,
                });
            } else if let Some(root) = &self.project_root
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel_s = rel.to_string_lossy().replace('\\', "/");
                let depth = rel.components().count();
                let item = SourceTreeFile {
                    path: path.clone(),
                    display_name: if depth > 1 { rel_s.clone() } else { file_name },
                    rel_path: rel_s,
                    is_entry,
                };
                if is_entry || depth <= 2 {
                    piece_files.push(item);
                } else {
                    project_modules.push(item);
                }
            } else {
                let item = SourceTreeFile {
                    path: path.clone(),
                    display_name: file_name.clone(),
                    rel_path: file_name,
                    is_entry,
                };
                if is_entry || self.project_root.is_none() {
                    piece_files.push(item);
                } else {
                    project_modules.push(item);
                }
            }
        }

        // Sort piece files with entry file FIRST, then alphabetical
        piece_files.sort_by(|a, b| {
            b.is_entry
                .cmp(&a.is_entry)
                .then_with(|| a.rel_path.cmp(&b.rel_path))
        });
        project_modules.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        std_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        pack_files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut groups = Vec::new();
        groups.push(SourceTreeGroup {
            id: "piece",
            title: "This piece",
            files: piece_files,
        });
        if !project_modules.is_empty() {
            groups.push(SourceTreeGroup {
                id: "modules",
                title: "Project modules",
                files: project_modules,
            });
        }
        if !std_files.is_empty() {
            groups.push(SourceTreeGroup {
                id: "std",
                title: "Standard library",
                files: std_files,
            });
        }
        if !pack_files.is_empty() {
            groups.push(SourceTreeGroup {
                id: "packs",
                title: "Sample packs",
                files: pack_files,
            });
        }
        groups
    }

    pub fn active_source_entry(&self) -> Option<(&PathBuf, &String)> {
        if let Some(p) = &self.shell.source_file_path
            && let Some(src) = self.workspace.sources.get(p)
        {
            return Some((p, src));
        }
        let fallback = pick_default_source_path(
            &self.workspace,
            self.project_root.as_deref(),
            self.compile_target_path.as_deref(),
        )?;
        self.workspace.sources.get_key_value(&fallback)
    }

    pub fn active_source_rel_path(&self) -> String {
        let Some((path, _)) = self.active_source_entry() else {
            return "piece.mz".into();
        };
        if let Some(root) = &self.project_root
            && let Ok(rel) = path.strip_prefix(root)
        {
            return rel.to_string_lossy().replace('\\', "/");
        }
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("piece.mz")
            .to_owned()
    }

    pub fn dismiss_bg_job_error(&mut self, idx: usize) {
        if idx < self.bg_job_errors.len() {
            self.bg_job_errors.remove(idx);
        }
        if self.compile_diagnostics.is_empty() && self.bg_job_errors.is_empty() {
            self.shell.show_diagnostics_popover = false;
        }
    }

    fn resolve_diagnostic_source_path(&self, file: &str) -> Option<PathBuf> {
        if file.is_empty() {
            return None;
        }
        let target = Path::new(file);
        if self.workspace.sources.contains_key(target) {
            return Some(target.to_path_buf());
        }
        if let Ok(canon) = std::fs::canonicalize(target)
            && self.workspace.sources.contains_key(&canon)
        {
            return Some(canon);
        }
        if let Some(root) = &self.project_root {
            let joined = root.join(target);
            if self.workspace.sources.contains_key(&joined) {
                return Some(joined);
            }
            if let Ok(canon) = std::fs::canonicalize(&joined)
                && self.workspace.sources.contains_key(&canon)
            {
                return Some(canon);
            }
        }
        let norm = file.replace('\\', "/");
        if let Some(found) = self.workspace.sources.keys().find(|p| {
            let ps = p.to_string_lossy().replace('\\', "/");
            ps == norm || ps.ends_with(&format!("/{norm}")) || norm.ends_with(&format!("/{ps}"))
        }) {
            return Some(found.clone());
        }
        if target.is_file() {
            return Some(target.to_path_buf());
        }
        if let Some(root) = &self.project_root {
            let joined = root.join(target);
            if joined.is_file() {
                return Some(joined);
            }
        }
        None
    }

    /// Resolve a `Diagnostic`'s `ByteSpan` to 1-based `(line, col)` using active workspace
    /// sources or on-disk file text.
    pub fn diagnostic_line_col(&self, diag: &Diagnostic) -> (usize, usize) {
        let offset = diag.span.start as usize;
        let path = self.resolve_diagnostic_source_path(&diag.file);
        let owned_text;
        let src: Option<&str> = match path.as_ref() {
            Some(p) => {
                if let Some(text) = self.workspace.sources.get(p) {
                    Some(text.as_str())
                } else if let Ok(text) = std::fs::read_to_string(p) {
                    owned_text = text;
                    Some(owned_text.as_str())
                } else {
                    None
                }
            }
            None => None,
        };
        let Some(src) = src else {
            return (1, 1);
        };
        let clamped = offset.min(src.len());
        let prefix = &src[..src.floor_char_boundary(clamped)];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix
            .rsplit('\n')
            .next()
            .map_or(1, |tail| tail.chars().count() + 1);
        (line, col)
    }

    /// Format a concise `file:line` location label for a diagnostic row.
    pub fn diagnostic_location_label(&self, diag: &Diagnostic) -> String {
        let (line, _) = self.diagnostic_line_col(diag);
        if diag.file.is_empty() {
            return format!("line {line}");
        }
        let p = Path::new(&diag.file);
        let display = if let Some(root) = &self.project_root
            && let Ok(rel) = p.strip_prefix(root)
        {
            rel.to_string_lossy().replace('\\', "/")
        } else {
            p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&diag.file)
                .to_owned()
        };
        format!("{display}:{line}")
    }

    /// Open `Stage::Source` at the file and line of `self.compile_diagnostics[diag_idx]`,
    /// scroll to center that line, and close the Diagnostics popover.
    pub fn jump_to_diagnostic(&mut self, diag_idx: usize, tx: &mut Tx) {
        let Some(diag) = self.compile_diagnostics.get(diag_idx).cloned() else {
            return;
        };
        let (line_1based, _) = self.diagnostic_line_col(&diag);
        let line_0based = line_1based.saturating_sub(1);
        if let Some(path) = self.resolve_diagnostic_source_path(&diag.file) {
            if !self.workspace.sources.contains_key(&path)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                self.workspace.sources.insert(path.clone(), text);
                self.cancel_bg_job_kind(&BgJobKind::Gates);
                self.cancel_bg_job_kind(&BgJobKind::Bounce);
                self.gates_stale = true;
                self.source_generation = self.source_generation.wrapping_add(1);
            }
            self.shell.source_file_path = Some(path);
        }
        self.shell.source_focus_line = Some(line_0based);
        self.shell.stage = Stage::Source;
        self.shell.source_tab = SourceTab::Source;
        self.shell.show_diagnostics_popover = false;
        self.set_status(format!(
            "Opened {} ({})",
            self.diagnostic_location_label(&diag),
            diag.code.as_str()
        ));
        self.sync_live_bindings();
        crate::source_view::reveal_source_line(tx, line_0based);
    }

    /// Open `Stage::Source` at the source location of `self.gates_report.metrics[metric_idx]`,
    /// scroll to center that line, and close the Diagnostics & Gates popover.
    pub fn jump_to_gate_metric(&mut self, metric_idx: usize, tx: &mut Tx) {
        let Some(metric) = self
            .gates_report
            .as_ref()
            .and_then(|r| r.metrics.get(metric_idx))
            .cloned()
        else {
            return;
        };
        let Some(raw_file) = metric.source_file.as_ref() else {
            return;
        };
        let line_1based = metric.source_line.unwrap_or(1).max(1);
        let line_0based = line_1based.saturating_sub(1);
        let resolved = if self.workspace.sources.contains_key(raw_file) {
            Some(raw_file.clone())
        } else {
            self.resolve_diagnostic_source_path(&raw_file.to_string_lossy())
        };
        let display_name = resolved
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .or_else(|| raw_file.file_name().and_then(|n| n.to_str()))
            .unwrap_or("source")
            .to_owned();
        if let Some(path) = resolved {
            if !self.workspace.sources.contains_key(&path)
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                self.workspace.sources.insert(path.clone(), text);
                self.source_generation = self.source_generation.wrapping_add(1);
            }
            self.shell.source_file_path = Some(path);
        }
        self.shell.source_focus_line = Some(line_0based);
        self.shell.stage = Stage::Source;
        self.shell.source_tab = SourceTab::Source;
        self.shell.show_diagnostics_popover = false;
        self.set_status(format!(
            "Opened gate {} ({display_name}:{line_1based})",
            metric.id
        ));
        self.sync_live_bindings();
        crate::source_view::reveal_source_line(tx, line_0based);
    }

    pub fn select_source_file(&mut self, path: PathBuf) {
        self.shell.source_file_path = Some(path);
        self.shell.source_focus_line = None;
    }

    pub fn toggle_source_group(&mut self, group_id: &str) {
        if self.shell.collapsed_source_groups.contains(group_id) {
            self.shell.collapsed_source_groups.remove(group_id);
        } else {
            self.shell
                .collapsed_source_groups
                .insert(group_id.to_owned());
        }
    }

    /// Jump straight to `track <id>`, `bus <id>`, `patch <id>`, or `part <id>` declaration
    /// in Source stage (`G` or `↗ Source`), preferring piece files first and matching exact
    /// identifier word boundaries, and scroll the code viewport to centre that line.
    pub fn jump_to_source_for_id(&mut self, needle_id: &str, tx: &mut Tx) {
        let matches_decl = |line: &str| -> bool {
            let t = line.trim_start();
            for kw in ["track", "bus", "patch", "part"] {
                if let Some(rest) = t.strip_prefix(kw)
                    && rest.starts_with(char::is_whitespace)
                {
                    let ident = rest.trim_start();
                    if let Some(after) = ident.strip_prefix(needle_id) {
                        let boundary = after.is_empty()
                            || !after
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                        if boundary {
                            return true;
                        }
                    }
                }
            }
            false
        };

        // Search piece files first (in tree order: This piece -> Project modules -> std -> packs)
        let ordered_paths: Vec<PathBuf> = self
            .source_tree_groups()
            .into_iter()
            .flat_map(|g| g.files.into_iter().map(|f| f.path))
            .collect();

        for path in &ordered_paths {
            if let Some(src) = self.workspace.sources.get(path) {
                for (li, line) in src.lines().enumerate() {
                    if matches_decl(line) {
                        self.shell.source_file_path = Some(path.clone());
                        self.shell.source_focus_line = Some(li);
                        self.shell.stage = Stage::Source;
                        self.shell.source_tab = SourceTab::Source;
                        self.set_status(format!("Opened source for {needle_id} (line {})", li + 1));
                        self.sync_live_bindings();
                        crate::source_view::reveal_source_line(tx, li);
                        return;
                    }
                }
            }
        }
        self.shell.stage = Stage::Source;
        self.shell.source_tab = SourceTab::Source;
        self.sync_live_bindings();
    }

    /// Return the active sounding provenance line (when playing) or active section's
    /// matching source line in the currently open `.mz` file when `Follow playback`
    /// (`source_follow_playhead`) is enabled.
    pub fn active_source_playback_line(&self) -> Option<usize> {
        if !self.shell.source_follow_playhead {
            return None;
        }
        let (path, src) = self.active_source_entry()?;
        if self.playing
            && let Some(line_1based) = self
                .active_provenance_lines
                .get(path)
                .and_then(|lines| lines.first().copied())
        {
            return Some(line_1based.saturating_sub(1));
        }
        let sec = self.active_section()?;
        crate::source_view::find_section_line_in_source(src, &sec.id)
    }

    // ---- Shell Transitions & Esc Ladder ----

    pub fn is_listen_mode(&self) -> bool {
        self.shell.stage == Stage::Timeline
            && self.shell.dock.is_none()
            && self.shell.rail.is_none()
            && !self.shell.keys_open
    }

    /// Return to pure Listen mode (`1`).
    pub fn enter_listen_mode(&mut self) {
        self.shell.stage = Stage::Timeline;
        self.shell.dock = None;
        self.shell.rail = None;
        self.shell.dock_maximized = false;
        self.shell.keys_open = false;
        self.selected_flow_node = None;
        self.sketch_view.track_picker_open = false;
        self.shell.show_shortcuts_popup = false;
        self.shell.show_engine_popover = false;
        self.shell.show_diagnostics_popover = false;
        if self.qwerty_armed {
            self.qwerty_armed = false;
            self.panic_audition();
        }
        self.set_status("Listen view");
        self.sync_live_bindings();
    }

    pub fn toggle_dock(&mut self, target: Dock) {
        if self.shell.stage == Stage::Source {
            self.shell.stage = Stage::Timeline;
        }
        if self.shell.dock == Some(target) {
            self.shell.dock = None;
            self.shell.dock_maximized = false;
            if self.shell.rail == Some(Rail::Inspector) {
                self.shell.rail = None;
                self.selected_flow_node = None;
            }
            self.set_status("Closed dock");
        } else {
            self.shell.dock = Some(target);
            self.shell.dock_maximized = target == Dock::Flow;
            if target == Dock::Sketch && !self.is_sketch_dirty() {
                self.reload_sketch_for_target(false);
            }
            let name = match target {
                Dock::Mix => "Mix",
                Dock::Flow => "Signal flow",
                Dock::Sketch => "Sketch",
            };
            self.set_status(format!("{name} opened"));
        }
        self.sync_live_bindings();
    }

    pub fn toggle_mix(&mut self) {
        self.toggle_dock(Dock::Mix);
    }

    pub fn toggle_flow(&mut self) {
        self.toggle_dock(Dock::Flow);
    }

    pub fn toggle_sketch(&mut self) {
        self.toggle_dock(Dock::Sketch);
    }

    pub fn toggle_keys(&mut self) {
        self.shell.keys_open = !self.shell.keys_open;
        // Do not auto-arm QWERTY note entry when a hardware MIDI input is already connected.
        self.qwerty_armed = self.shell.keys_open && self.services.midi_input.is_none();
        if !self.shell.keys_open {
            self.panic_audition();
        }
        self.set_status(if self.shell.keys_open {
            if self.qwerty_armed {
                "Keys opened · computer keyboard armed (Esc to disarm)"
            } else {
                "Keys opened · MIDI input active"
            }
        } else {
            "Keys closed"
        });
        self.sync_live_bindings();
    }

    pub fn toggle_source(&mut self) {
        if self.shell.stage == Stage::Source {
            self.shell.stage = Stage::Timeline;
            self.set_status("Arrangement view");
        } else {
            self.shell.stage = Stage::Source;
            self.shell.source_tab = SourceTab::Source;
            self.set_status(format!("Source · {}", self.active_source_rel_path()));
        }
        self.sync_live_bindings();
    }

    pub fn toggle_review(&mut self) {
        if self.shell.rail == Some(Rail::Review) {
            self.shell.rail = None;
            self.set_status("Review closed");
        } else {
            self.shell.rail = Some(Rail::Review);
            self.set_status("Review opened");
        }
        self.sync_live_bindings();
    }

    pub fn open_inspector_for_node(&mut self, nid: NodeId) {
        self.selected_flow_node = Some(nid);
        self.shell.rail = Some(Rail::Inspector);
        if let Some(ti) = self
            .strips
            .iter()
            .position(|st| !st.is_bus && st.node_id == nid)
        {
            self.select_track(ti);
        }
        self.sync_live_bindings();
    }

    pub fn close_rail(&mut self) {
        if self.shell.rail == Some(Rail::Inspector) {
            self.selected_flow_node = None;
        }
        self.shell.rail = None;
        self.sync_live_bindings();
    }

    pub fn toggle_library_drawer(&mut self) {
        self.library.drawer_open = !self.library.drawer_open;
        self.sync_live_bindings();
    }

    pub fn refresh_library(&mut self) {
        self.library_scanning = true;
        self.library_scan_seq = self.library_scan_seq.wrapping_add(1);
        let seq = self.library_scan_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(old) = self.library_scan_cancel.replace(cancel.clone()) {
            old.store(true, Ordering::Relaxed);
        }
        let query = self.library_query.clone();
        let tx = self.services.bg_jobs.sender();
        let waker = self.services.waker.0.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("mz-desk-library".into())
            .spawn(move || {
                let Some((mut index, launch)) = query.scan_until(&cancel) else {
                    return;
                };
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let watcher =
                    LibraryWatcher::start(std::mem::take(&mut index.watched_dirs), waker.clone())
                        .ok();
                let _ = tx.send(BgCompletion::LibraryScanned {
                    seq,
                    index,
                    launch,
                    watcher,
                });
                if let Some(wake) = waker {
                    wake();
                }
            })
        {
            if self.awaiting_library_target {
                self.loading_piece_label = None;
            }
            self.library_scan_cancel = None;
            self.library_scanning = false;
            self.awaiting_library_target = false;
            self.set_error(err.to_string());
        }
    }

    /// Esc ladder — one clean step per press, capped at clearing selection so repeated
    /// `Esc` presses never unexpectedly close the Library drawer, docks, or side rails:
    /// 1. close popup/popover -> 2. disarm Keys & stop notes -> 3. clear Sketch/Arrangement selection.
    pub fn handle_escape_step(&mut self) -> bool {
        if self.library.picker.is_some() {
            self.library.close_picker();
            return true;
        }
        if self.shell.show_diagnostics_popover {
            self.shell.show_diagnostics_popover = false;
            return true;
        }
        if self.shell.show_engine_popover {
            self.shell.show_engine_popover = false;
            return true;
        }
        if self.shell.show_shortcuts_popup {
            self.shell.show_shortcuts_popup = false;
            return true;
        }
        if self.sketch_view.track_picker_open {
            self.sketch_view.track_picker_open = false;
            return true;
        }
        if self.qwerty_armed {
            self.qwerty_armed = false;
            self.panic_audition();
            self.set_status("Computer keyboard disarmed · all notes off");
            return true;
        }
        if self.shell.dock == Some(Dock::Sketch)
            && (self.sketch_view.marquee.is_some() || self.sketch.selected_count() > 0)
        {
            self.sketch_view.marquee = None;
            self.sketch_view.marquee_base.clear();
            self.sketch.clear_selection();
            self.set_status("Sketch selection cleared");
            return true;
        }
        if self.selection.bars.is_some() {
            self.clear_selection();
            self.set_status("Selection cleared");
            return true;
        }
        self.panic_audition();
        false
    }

    // ---- Queries & Derived Readouts ----

    pub fn selected_track_name(&self) -> &str {
        self.topology
            .tracks
            .get(self.selected_track)
            .map(|t| t.track_id.as_str())
            .unwrap_or("track")
    }

    pub fn playhead_tick(&self) -> ScoreTick {
        ScoreTick(self.telemetry.current_tick.max(0))
    }

    pub fn total_ticks(&self) -> ScoreTick {
        self.topology
            .spine
            .sections
            .last()
            .map(|s| s.span.end)
            .unwrap_or(ScoreTick(CANONICAL_PPQ * 16))
    }

    pub fn total_bars(&self) -> u32 {
        self.topology
            .spine
            .sections
            .iter()
            .map(|sec| {
                let bt = sec.meter.bar_ticks().0.max(1);
                ((sec.span.end.0 - sec.span.start.0) / bt).max(1) as u32
            })
            .sum()
    }

    pub fn total_duration_label(&self) -> String {
        let secs = self
            .topology
            .spine
            .ticks_to_seconds(self.total_ticks())
            .0
            .max(0.0);
        let mins = (secs / 60.0).floor() as u32;
        let rem = (secs % 60.0).round() as u32;
        format!("{mins}:{rem:02}")
    }

    pub fn ring_out_seconds(&self) -> f64 {
        if !self.playing {
            return 0.0;
        }
        let rate = f64::from(self.audio_sample_rate());
        let cur_secs = self.telemetry.current_frame as f64 / rate;
        let end_secs = self.topology.spine.ticks_to_seconds(self.total_ticks()).0;
        (cur_secs - end_secs).max(0.0)
    }

    pub fn playhead_seconds(&self) -> Seconds {
        let tail = self.ring_out_seconds();
        if tail > 0.0 {
            Seconds(self.topology.spine.ticks_to_seconds(self.total_ticks()).0 + tail)
        } else {
            self.topology.spine.ticks_to_seconds(self.playhead_tick())
        }
    }

    pub fn tick_to_bar_number(&self, tick: ScoreTick) -> u32 {
        let mut bar_num: u32 = 1;
        for sec in &self.topology.spine.sections {
            let b_ticks = sec.meter.bar_ticks().0.max(1);
            if tick < sec.span.end {
                let rel = (tick.0 - sec.span.start.0).max(0);
                return bar_num + (rel / b_ticks) as u32;
            }
            bar_num += ((sec.span.end.0 - sec.span.start.0) / b_ticks).max(1) as u32;
        }
        bar_num
    }

    pub fn format_span_bars(&self, span: TickSpan) -> String {
        let b0 = self.tick_to_bar_number(span.start);
        let end_tick = ScoreTick((span.end.0 - 1).max(span.start.0));
        let b1 = self.tick_to_bar_number(end_tick).max(b0);
        if b0 == b1 {
            format!("{b0}")
        } else {
            format!("{b0}–{b1}")
        }
    }

    pub fn playhead_bar_beat(&self) -> String {
        let tail = self.ring_out_seconds();
        if tail > 0.05 {
            return format!("Tail +{tail:.1}s");
        }
        let tick = self.playhead_tick();
        let mut bar_num: u32 = 1;
        for sec in &self.topology.spine.sections {
            let b_ticks = sec.meter.bar_ticks().0.max(1);
            if tick < sec.span.end {
                let rel = (tick.0 - sec.span.start.0).max(0);
                let bars_in = (rel / b_ticks) as u32;
                let rem = rel % b_ticks;
                let beat_ticks = (CANONICAL_PPQ * 4) / sec.meter.unit.max(1) as i64;
                let beat = (rem / beat_ticks) + 1;
                let sub = ((rem % beat_ticks) * 10) / beat_ticks;
                return format!("{:02}:{beat}.{sub}", bar_num + bars_in);
            }
            let sec_bars = ((sec.span.end.0 - sec.span.start.0) / b_ticks) as u32;
            bar_num += sec_bars;
        }
        format!("{bar_num:02}:1.0")
    }

    /// Format any score tick as compact `bar:beat` (e.g. `"05:1"`), used for vocal phrases.
    pub fn format_tick_bar_beat_short(&self, tick: ScoreTick) -> String {
        let mut bar_num: u32 = 1;
        for sec in &self.topology.spine.sections {
            let b_ticks = sec.meter.bar_ticks().0.max(1);
            if tick < sec.span.end {
                let rel = (tick.0 - sec.span.start.0).max(0);
                let bars_in = (rel / b_ticks) as u32;
                let rem = rel % b_ticks;
                let beat_ticks = (CANONICAL_PPQ * 4) / sec.meter.unit.max(1) as i64;
                let beat = (rem / beat_ticks) + 1;
                return format!("{:02}:{beat}", bar_num + bars_in);
            }
            let sec_bars = ((sec.span.end.0 - sec.span.start.0) / b_ticks) as u32;
            bar_num += sec_bars;
        }
        format!("{bar_num:02}:1")
    }

    pub fn active_section(&self) -> Option<&SectionSpine> {
        let tick = self.playhead_tick();
        self.topology
            .spine
            .sections
            .iter()
            .find(|s| tick >= s.span.start && tick < s.span.end)
            .or_else(|| self.topology.spine.sections.first())
    }

    pub fn humanized_section_name(&self, raw_id: &str) -> String {
        let base = raw_id.rsplit_once('#').map(|(b, _)| b).unwrap_or(raw_id);
        let count = self
            .topology
            .spine
            .sections
            .iter()
            .filter(|s| s.id.rsplit_once('#').map(|(b, _)| b).unwrap_or(&s.id) == base)
            .count();
        theme::humanize_section_id(raw_id, count)
    }

    pub fn active_meter(&self) -> Meter {
        self.active_section()
            .map(|s| s.meter)
            .unwrap_or(Meter { beats: 4, unit: 4 })
    }

    pub fn active_tempo_label(&self) -> String {
        match self.active_section().map(|s| &s.tempo) {
            Some(TempoCurve::ConstantBpm(bpm)) => format!("{bpm:.0} BPM"),
            Some(TempoCurve::LinearRamp { start_bpm, end_bpm }) => {
                format!("{start_bpm:.0}→{end_bpm:.0} BPM")
            }
            Some(TempoCurve::PiecewisePoints(pts)) => {
                let first = pts.first().map(|p| p.1).unwrap_or(120.0);
                let last = pts.last().map(|p| p.1).unwrap_or(first);
                if (first - last).abs() < 0.05 {
                    format!("{first:.0} BPM")
                } else {
                    format!("{first:.0}–{last:.0} BPM")
                }
            }
            None => "120 BPM".into(),
        }
    }

    pub fn active_chord_label(&self) -> String {
        let part = self
            .topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.part_id.as_deref())
            .unwrap_or("gtr_rhythm");
        self.topology
            .spine
            .chord_at(part, self.playhead_tick())
            .map(|c| c.symbol.clone())
            .unwrap_or_else(|| "—".into())
    }

    /// Return the next distinct chord symbol after the playhead (for "Now · Next" readout).
    pub fn next_chord_label(&self) -> Option<String> {
        self.next_chord_with_bar().map(|(sym, _)| sym)
    }

    /// Return the next distinct `(chord_symbol, 1-based bar_number)` after the playhead.
    pub fn next_chord_with_bar(&self) -> Option<(String, u32)> {
        let cur_tick = self.playhead_tick();
        let cur_sym = self.active_chord_label();
        for sec in &self.topology.spine.sections {
            if sec.span.end <= cur_tick {
                continue;
            }
            for (tick, ch) in &sec.harmony {
                let Some(ch) = ch else { continue };
                if *tick > cur_tick && ch.symbol != cur_sym {
                    return Some((ch.symbol.clone(), self.tick_to_bar_number(*tick)));
                }
            }
        }
        None
    }

    pub fn open_requests_count(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| !self.answers.iter().any(|a| a.request_ulid == r.ulid))
            .count()
    }

    pub fn answer_for_request(&self, req_ulid: &str) -> Option<&AnswerRecord> {
        self.answers.iter().find(|a| a.request_ulid == req_ulid)
    }

    /// Orange badge on `Review` counts UNANSWERED requests ONLY!
    pub fn review_badge_count(&self) -> usize {
        self.open_requests_count()
    }

    pub fn has_pending_review_action(&self) -> bool {
        self.open_requests_count() > 0
    }

    pub fn layout(&self) -> DeskLayout {
        DeskLayout::compute(
            self.viewport,
            self.library.drawer_open,
            self.shell.drawer_width_override,
            self.shell.stage,
            self.shell.dock,
            self.shell.rail,
            self.shell.keys_open,
            self.shell.dock_ratio,
            self.shell.dock_maximized,
        )
    }

    /// Lightweight fingerprint of formatted values on currently visible automation sub-lanes,
    /// used during playback to repaint only when a displayed readout actually changes.
    pub fn visible_automation_readout_hash(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        if self.automation_lanes.is_empty()
            || (!self.show_all_automation && self.expanded_auto_owners.is_empty())
        {
            return 0;
        }
        let tick = self.playhead_tick();
        let mut h = DefaultHasher::new();
        for lane in &self.automation_lanes {
            if self.show_all_automation || self.expanded_auto_owners.contains(&lane.owner) {
                lane.format_value(lane.evaluate(tick)).hash(&mut h);
            }
        }
        h.finish()
    }

    /// Active vocal phrase index in the currently inspected vocal track (if Inspector is open).
    pub fn active_inspector_vocal_phrase(&self) -> Option<usize> {
        if self.shell.rail != Some(Rail::Inspector) {
            return None;
        }
        let si = self
            .selected_flow_node
            .and_then(|nid| self.strips.iter().position(|st| st.node_id == nid))
            .unwrap_or(self.selected_track);
        let st = self.strips.get(si)?;
        let vt = (!st.is_bus)
            .then(|| self.vocals.track_by_index(si))
            .flatten()
            .or_else(|| self.vocals.track_by_node(st.node_id))?;
        let ph_tick = self.playhead_tick();
        vt.phrases
            .iter()
            .position(|ph| ph_tick >= ph.start_tick && ph_tick < ph.end_tick)
    }

    pub fn sync_live_bindings(&self) {
        let l = self.layout();
        let map_w = if self.shell.stage == Stage::Source || l.stage_h <= 84.0 {
            (l.center_w - 16.0).max(200.0)
        } else {
            l.timeline_w
        };
        let geom = self.timeline_geometry_for(0.0, map_w);
        let arr_x = geom
            .tick_to_x(self.playhead_tick())
            .clamp(-10.0, map_w + 10.0);
        let overview_x = self
            .overview_geometry_for(map_w)
            .tick_to_x(self.playhead_tick())
            .clamp(0.0, map_w);
        let ph = self.playhead_tick().0;
        let sketch_grid_w = self.effective_sketch_grid_w_for(&l);
        let sketch_x = if ph >= self.sketch.span.start.0 && ph <= self.sketch.span.end.0 {
            let sg = self.sketch_geometry_for(sketch_grid_w);
            let rel_beat = (ph - self.sketch.span.start.0) as f64 / CANONICAL_PPQ as f64;
            let sx = sg.beat_to_x(rel_beat);
            (sx >= -2.0 && sx <= sketch_grid_w + 2.0).then_some(sx)
        } else {
            None
        };
        let bb = self.playhead_bar_beat();
        let secs = self.playhead_seconds().0;
        let lyric = self
            .vocals
            .line_at(self.playhead_tick())
            .unwrap_or_default();
        self.live.sync_from_telemetry(
            &self.telemetry,
            &bb,
            secs,
            &lyric,
            arr_x,
            overview_x,
            sketch_x,
            l.lane_meter_w,
            l.fader_h,
            l.top_master_w,
            l.vw < 1200.0,
        );
    }
}

/// Rune `AppSpec::setup` hook.
pub fn setup(s: &mut DeskState, waker: Waker) {
    s.start_runtime(Some(waker), false);
}

/// Rune `AppSpec::poll` hook: polls file watcher, background Freeze/Render/ABX jobs,
/// `.muzdesk/` rescan, and 60fps audio telemetry.
pub fn poll(s: &mut DeskState, _t_sec: f64, tx: &mut Tx) -> bool {
    let mut structural_change = false;

    // 0a. Keep Library tree focus visual state & pending scroll/blur actions synced with Rune focus
    let tree_focused = tx.focused() == Some(crate::library_tree::LIBRARY_TREE_KEY);
    if s.library.tree_focused != tree_focused {
        s.library.tree_focused = tree_focused;
        structural_change = true;
    }
    if let Some(row_key) = s.library.pending_scroll_row_key.take() {
        tx.scroll_into_view_in(crate::library_tree::LIBRARY_TREE_KEY, row_key);
    }
    if std::mem::take(&mut s.library.pending_blur_after_open)
        && tx.focused() == Some(crate::library_tree::LIBRARY_TREE_KEY)
    {
        tx.blur();
        s.library.tree_focused = false;
        structural_change = true;
    }

    // 0. Route hardware MIDI input onto the keyboard path
    if s.poll_midi_input() {
        structural_change = true;
    }

    // 0b. Keep the engine playing the pending records' evaluation (see `crate::audition`)
    if s.poll_audition_load() {
        structural_change = true;
    }
    s.sync_audition();
    if s.audition.is_settling() {
        tx.wake_after(Duration::from_millis(40));
    }

    // 1. Drain background worker completions (PieceCompiled, EngineLoadReady, Freeze, Render & Play, Measure CPU, A/B/X, Vocals)
    if s.poll_background_jobs() {
        structural_change = true;
    }

    if s.is_piece_loading() {
        tx.wake_after(Duration::from_millis(40));
    }
    if s.synthesizing_vocals {
        tx.wake_after(Duration::from_millis(80));
    }

    if !s.bg_jobs.is_empty() {
        structural_change |= s.poll_freeze_progress();
        structural_change |= s.poll_bounce_progress();
        tx.wake_after(Duration::from_millis(80));
    }

    // 2. Drain file watcher events
    let watch_events = s
        .services
        .watcher
        .as_ref()
        .map(WorkspaceWatcher::drain)
        .unwrap_or_default();
    for ev in watch_events {
        match ev {
            WatchEvent::Compiled(source) => {
                if s.auto_follow {
                    s.install_prepared_source(
                        *source,
                        false,
                        false,
                        "Followed source changes".to_owned(),
                    );
                } else {
                    s.clear_compile_error();
                    s.pending_workspace = Some(source);
                    s.set_status("Source updated · click Update to load");
                }
                structural_change = true;
            }
            WatchEvent::CompileError(diagnostics) => {
                let message = diagnostics
                    .first()
                    .map(|diag| diag.message.clone())
                    .unwrap_or_default();
                s.set_compile_error(diagnostics, format!("Compile error: {message}"));
                structural_change = true;
            }
            WatchEvent::CollabChanged => {
                if let Some(scanner) = &s.services.collab_scanner {
                    scanner.request();
                }
            }
        }
    }

    // 3. Ingest the newest `.muzdesk/` snapshot read by the background scanner (it rescans
    //    every second and on watcher events; nothing here touches the disk).
    if s.ingest_collab_scans() {
        structural_change = true;
    }

    // 4. Poll live engine telemetry & per-node CPU
    if let Some(eng) = s.services.engine.clone() {
        if s.note_audio_scheduling(eng.realtime_scheduling()) {
            structural_change = true;
        }
        if s.note_telemetry_region(eng.telemetry_region()) {
            structural_change = true;
        }
        let seq = eng.telemetry_seq();
        let replay_prog = eng.noodle_replay_progress();
        if replay_prog != s.noodle_replay_progress {
            s.noodle_replay_progress = replay_prog;
            structural_change = true;
        }
        if seq != s.last_telemetry_seq && (!s.is_piece_loading() || s.is_compatible_switch) {
            s.last_telemetry_seq = seq;
            let snap = eng.telemetry();
            let was_playing = s.playing;
            s.telemetry = snap;
            s.playing = snap.playing != 0;
            let now = std::time::Instant::now();
            structural_change |= s.update_bounce_prompt(&eng, now, was_playing);
            structural_change |= s.refresh_provenance(now, s.playing != was_playing);
            if s.playing != was_playing {
                structural_change = true;
            }
            if s.update_follow_playhead() {
                structural_change = true;
            }
            if s.shell.dock == Some(Dock::Flow) && seq % 6 == 0 {
                s.node_cpu_pct = eng.node_cpu_pct();
                structural_change = true;
            }
            s.sync_live_bindings();

            let cur_chord = s.active_chord_label();
            let cur_sec = s
                .active_section()
                .map(|sec| sec.id.clone())
                .unwrap_or_default();
            if cur_chord != s.last_chord_sync || cur_sec != s.last_section_sync {
                s.sync_keyboard_to_playhead();
                structural_change = true;
            }
            let auto_hash = s.visible_automation_readout_hash();
            if auto_hash != s.last_auto_readout_hash {
                s.last_auto_readout_hash = auto_hash;
                structural_change = true;
            }
            let active_phrase = s.active_inspector_vocal_phrase();
            if active_phrase != s.last_inspector_vocal_phrase {
                s.last_inspector_vocal_phrase = active_phrase;
                structural_change = true;
            }
        }

        if eng.is_active() || s.playing {
            tx.wake_after(Duration::from_millis(16));
        }
    }

    structural_change
}

// ============================================================================
// Helpers: Strip, Clip, Sketch, Source Entry, & Full-Piece Recompile
// ============================================================================

pub fn format_pan_short(pan: f32) -> String {
    if pan.abs() < 0.02 {
        "C".into()
    } else if pan < 0.0 {
        format!("L{:02}", (-pan * 100.0).round() as u32)
    } else {
        format!("R{:02}", (pan * 100.0).round() as u32)
    }
}

/// Choose the piece's own entry `.mz` file (NEVER alphabetically first `packs/*.mz`!).
pub fn pick_default_source_path(
    ws: &CompiledWorkspace,
    project_root: Option<&Path>,
    compile_target: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(target) = compile_target {
        if ws.sources.contains_key(target) {
            return Some(target.to_path_buf());
        }
        if let Ok(canon) = target.canonicalize()
            && ws.sources.contains_key(&canon)
        {
            return Some(canon);
        }
        // Check by filename inside project_root if target was a directory
        if target.is_dir() {
            for candidate in ["spine.mz", "song.mz", "piece.mz"] {
                let p = target.join(candidate);
                if ws.sources.contains_key(&p) {
                    return Some(p);
                }
                if let Ok(c) = p.canonicalize()
                    && ws.sources.contains_key(&c)
                {
                    return Some(c);
                }
            }
        }
    }

    // Prefer files under project_root (excluding std/ and packs/), prioritizing spine.mz/song.mz/piece.mz
    let mut piece_candidates: Vec<&PathBuf> = ws
        .sources
        .keys()
        .filter(|p| {
            let s = p.to_string_lossy().replace('\\', "/");
            let is_lib = s.contains("/std/")
                || s.starts_with("std/")
                || s.contains("/packs/")
                || s.starts_with("packs/");
            if is_lib {
                return false;
            }
            project_root.is_none_or(|root| p.starts_with(root))
        })
        .collect();

    piece_candidates.sort_by_key(|p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let prio = match name {
            "spine.mz" | "song.mz" | "piece.mz" => 0,
            _ => 1,
        };
        (prio, p.components().count(), name.to_owned())
    });

    if let Some(first) = piece_candidates.first() {
        return Some((*first).clone());
    }

    // Fallback: any non-std, non-pack source
    ws.sources
        .keys()
        .find(|p| {
            let s = p.to_string_lossy().replace('\\', "/");
            !s.contains("/std/") && !s.contains("/packs/")
        })
        .or_else(|| ws.sources.keys().next())
        .cloned()
}

/// Compile a mutated `CompiledWorkspace` cleanly using the piece's own entry file
/// (writing multi-file workspaces into an isolated temp directory when needed).
pub(crate) fn compile_mutated_workspace(
    ws: &CompiledWorkspace,
) -> Result<CompiledWorkspace, String> {
    muz_score::CompileSession::new()
        .compile_sources(
            ws.root_dir.clone(),
            ws.target_path.clone(),
            ws.loaded_files.clone(),
            ws.sources.clone(),
        )
        .map_err(|diagnostics| format!("{diagnostics:?}"))
}

/// The compiler's post-insert `<track>.out` fader/pan stage (kit pads included).
fn is_track_fader_stage(tr: &TrackBinding, dev: &DeviceInstanceSpec) -> bool {
    Some(dev.node_id) != tr.instrument_node && dev.path == format!("{}.out", tr.track_id)
}

/// A bus's own input or fader stage: the bus node itself (`<bus>`, or the unity summing
/// input `<bus>.in` when the bus has inserts) and the post-insert fader stage `<bus>`.
fn is_bus_fader_stage(bus: &BusBinding, dev: &DeviceInstanceSpec) -> bool {
    dev.node_id == bus.node_id || dev.path == bus.bus_id
}

pub(crate) fn build_strips_from_topology(topo: &SessionTopology) -> Vec<StripInfo> {
    let mut strips = Vec::new();

    for (ti, tr) in topo.tracks.iter().enumerate() {
        let mut params = Vec::new();
        let mut device_label = String::new();
        let mut horizon = RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: 48_000,
        };

        let mut node_ids = Vec::new();
        if let Some(inst) = tr.instrument_node {
            node_ids.push(inst);
        }
        node_ids.extend(tr.insert_nodes.iter().copied());

        for (di, nid) in node_ids.iter().enumerate() {
            if let Some(dev) = topo.devices.iter().find(|d| d.node_id == *nid) {
                // The `<track>.out` fader/pan stage is the strip's own fader and pan, staged
                // as `gain_db` / `pan` on the track id. It is not a device written in the
                // source, so it offers no knobs: an edit staged on it could never apply.
                if is_track_fader_stage(tr, dev) {
                    continue;
                }
                if device_label.is_empty() {
                    device_label = dev.spec.type_id.clone();
                }
                if !dev.spec.supports_exact_checkpoint {
                    horizon = RenderHorizon::OpaqueCachedStem {
                        input_digest: nid.0 as u64,
                    };
                } else if dev.spec.type_id == "fx.gain" {
                    horizon = RenderHorizon::ExactFiniteHistory { frames: 0 };
                }
                let group_title = if Some(*nid) == tr.instrument_node {
                    format!("Instrument: {}", dev.spec.type_id)
                } else {
                    let ins_idx = tr
                        .insert_nodes
                        .iter()
                        .position(|id| id == nid)
                        .map(|i| i + 1)
                        .unwrap_or(di);
                    format!("Insert {ins_idx}: {}", dev.spec.type_id)
                };
                for pspec in &dev.spec.params {
                    let explicit = dev.param_values.iter().find(|(idx, _)| *idx == pspec.index);
                    let val = explicit.map(|(_, v)| *v).unwrap_or(pspec.default_value);
                    params.push(StripParamReadout {
                        node_id: dev.node_id,
                        node_path: dev.path.clone(),
                        device_group: group_title.clone(),
                        device_index: di,
                        explicitly_set: explicit.is_some(),
                        param_idx: pspec.index,
                        param_id: pspec.id.clone(),
                        label: pspec.label.clone(),
                        scale: pspec.scale,
                        value: val,
                        default_value: val,
                        formatted: format_param_value(val, pspec.scale),
                        normalized: param_to_norm(val, pspec.scale),
                    });
                }
            }
        }

        let out_node = tr
            .insert_nodes
            .last()
            .copied()
            .or(tr.instrument_node)
            .unwrap_or(NodeId(0));
        strips.push(StripInfo {
            id: tr.track_id.clone(),
            node_id: out_node,
            chain_nodes: node_ids,
            device_label: if device_label.is_empty() {
                "synth.studio".into()
            } else {
                device_label
            },
            is_bus: false,
            output_target: tr.output_bus.clone(),
            horizon,
            gain_db: tr.send_gain_db,
            default_gain_db: tr.send_gain_db,
            pan: tr.pan,
            default_pan: tr.pan,
            mute: false,
            solo: tr.solo,
            telemetry_index: Some(ti),
            params,
        });
    }

    let mut bus_tel_idx = topo.tracks.len();
    for bus in &topo.buses {
        let is_master = bus.bus_id == "master";
        let out_node = bus.insert_nodes.last().copied().unwrap_or(bus.node_id);
        let mut chain_nodes = vec![bus.node_id];
        chain_nodes.extend(bus.insert_nodes.iter().copied());
        let mut params = Vec::new();
        let mut dev_label = String::new();
        for (di, &nid) in chain_nodes.iter().enumerate() {
            if let Some(dev) = topo.devices.iter().find(|d| d.node_id == nid) {
                // The bus input (`<bus>.in`, a unity summing node when the bus has inserts)
                // and the bus fader stage (`<bus>`) are not devices written in the source:
                // the bus fader and pan are the strip's own, staged as `gain_db` / `pan` on
                // the bus id. They offer no knobs, since an edit staged on them could never
                // apply.
                if is_bus_fader_stage(bus, dev) {
                    continue;
                }
                if dev_label.is_empty() {
                    dev_label = dev.spec.type_id.clone();
                }
                let ins_idx = bus
                    .insert_nodes
                    .iter()
                    .position(|id| *id == nid)
                    .map(|i| i + 1)
                    .unwrap_or(di);
                let group_title = format!("Insert {ins_idx}: {}", dev.spec.type_id);
                for pspec in &dev.spec.params {
                    let explicit = dev.param_values.iter().find(|(idx, _)| *idx == pspec.index);
                    let val = explicit.map(|(_, v)| *v).unwrap_or(pspec.default_value);
                    params.push(StripParamReadout {
                        node_id: dev.node_id,
                        node_path: dev.path.clone(),
                        device_group: group_title.clone(),
                        device_index: di,
                        explicitly_set: explicit.is_some(),
                        param_idx: pspec.index,
                        param_id: pspec.id.clone(),
                        label: pspec.label.clone(),
                        scale: pspec.scale,
                        value: val,
                        default_value: val,
                        formatted: format_param_value(val, pspec.scale),
                        normalized: param_to_norm(val, pspec.scale),
                    });
                }
            }
        }
        let tel_idx = if is_master {
            None
        } else {
            let idx = bus_tel_idx;
            bus_tel_idx += 1;
            Some(idx)
        };
        strips.push(StripInfo {
            id: bus.bus_id.clone(),
            node_id: out_node,
            chain_nodes,
            device_label: if dev_label.is_empty() {
                "bus.stereo".into()
            } else {
                dev_label
            },
            is_bus: true,
            output_target: bus.output_bus.clone().unwrap_or_else(|| "out".into()),
            horizon: if is_master {
                RenderHorizon::ExactFiniteHistory { frames: 2048 }
            } else {
                RenderHorizon::ExactCheckpoint {
                    prefix_digest: out_node.0 as u64,
                    max_interval_frames: 48_000,
                }
            },
            gain_db: bus.gain_db,
            default_gain_db: bus.gain_db,
            pan: bus.pan,
            default_pan: bus.pan,
            mute: false,
            solo: false,
            telemetry_index: tel_idx,
            params,
        });
    }

    strips
}

fn is_drum_name_hint(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "drum"
                | "drums"
                | "kit"
                | "perc"
                | "percussion"
                | "kick"
                | "bd"
                | "snare"
                | "sd"
                | "clap"
                | "handclap"
                | "hat"
                | "hats"
                | "hihat"
                | "hihats"
                | "hh"
                | "chh"
                | "ohh"
                | "cymbal"
                | "cymbals"
                | "crash"
                | "ride"
                | "splash"
                | "china"
                | "tom"
                | "toms"
                | "rim"
                | "rimshot"
                | "sidestick"
                | "shaker"
                | "tamb"
                | "tambourine"
                | "cowbell"
                | "break"
                | "breaks"
                | "breakbeat"
                | "overhead"
                | "overheads"
                | "oh"
                | "tops"
                | "top"
        ) {
            // Avoid matching generic "top" unless paired with perc/drum/hat/snare context
            if tok == "top" {
                if lower.contains("snare")
                    || lower.contains("loop")
                    || lower.contains("drum")
                    || lower.contains("perc")
                    || lower.contains("hat")
                {
                    return true;
                }
            } else {
                return true;
            }
        }
    }
    false
}

fn is_melodic_name_hint(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if matches!(
            tok,
            "bass"
                | "sub"
                | "gtr"
                | "guitar"
                | "lead"
                | "pad"
                | "synth"
                | "arp"
                | "keys"
                | "piano"
                | "rhodes"
                | "organ"
                | "vox"
                | "vocal"
                | "vocals"
                | "strings"
                | "brass"
                | "choir"
                | "flute"
                | "horn"
                | "cello"
                | "violin"
                | "fx"
                | "sfx"
                | "riser"
                | "sweep"
                | "impact"
                | "noise"
                | "stab"
                | "stabs"
                | "reese"
                | "pluck"
                | "chord"
                | "chords"
        ) {
            return true;
        }
    }
    false
}

fn drum_band_from_name(name: &str) -> Option<DrumBand> {
    let lower = name.to_ascii_lowercase();
    for tok in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        match tok {
            "kick" | "bd" | "bassdrum" => return Some(DrumBand::Low),
            "snare" | "sd" | "clap" | "handclap" | "rim" | "rimshot" | "sidestick" | "tom"
            | "toms" | "floor" | "conga" | "bongo" => return Some(DrumBand::Mid),
            "hat" | "hats" | "hihat" | "hihats" | "hh" | "chh" | "ohh" | "cymbal" | "cymbals"
            | "crash" | "ride" | "splash" | "china" | "bell" | "shaker" | "tamb" | "tambourine"
            | "cowbell" | "overhead" | "overheads" | "oh" | "tops" => return Some(DrumBand::High),
            _ => {}
        }
    }
    None
}

/// Classify a GM drum MIDI note number into Low (kick), Mid (snare/clap/tom), or High (hats/cymbals).
pub fn classify_drum_midi(midi: f64) -> DrumBand {
    let note = midi.round() as i32;
    match note {
        ..=36 => DrumBand::Low,
        37..=41 | 43 | 45 | 47 | 48 | 50 | 60..=68 => DrumBand::Mid,
        _ => DrumBand::High,
    }
}

/// Detect drum/percussion tracks using source `: Drums` declarations, instrument device types
/// (`synth.drums`, `kit`, etc.), track/part/bus names, and short GM-drum hit statistics.
pub fn detect_drum_tracks(ws: &CompiledWorkspace, topo: &SessionTopology) -> Vec<bool> {
    // Collect any part IDs explicitly declared with `: Drums` in workspace sources
    let mut declared_drum_parts: BTreeSet<String> = BTreeSet::new();
    for src in ws.sources.values() {
        for line in src.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("part ")
                && (rest.contains(": Drums") || rest.contains(":Drums"))
                && let Some(pid) = rest.split_whitespace().next()
            {
                declared_drum_parts.insert(pid.to_owned());
            }
        }
    }

    topo.tracks
        .iter()
        .map(|tr| {
            // 1. Explicit `: Drums` part declaration
            if let Some(pid) = tr.part_id.as_deref()
                && declared_drum_parts.contains(pid)
            {
                return true;
            }
            // 2. Instrument device spec (`synth.drums`, `sampler.kit`, drum/perc plugins)
            if let Some(inst_nid) = tr.instrument_node
                && let Some(dev) = topo.devices.iter().find(|d| d.node_id == inst_nid)
            {
                let tid_low = dev.spec.type_id.to_ascii_lowercase();
                if tid_low.contains("drum")
                    || tid_low.contains("kit")
                    || tid_low.contains("perc")
                    || tid_low.contains("808")
                    || tid_low.contains("909")
                {
                    return true;
                }
            }
            // 3. Track / part / bus naming conventions
            if is_drum_name_hint(&tr.track_id)
                || tr.part_id.as_deref().is_some_and(is_drum_name_hint)
                || is_drum_name_hint(&tr.output_bus)
            {
                return true;
            }
            // 4. Short-hit GM drum range heuristic (35..=81) for unnamed percussion tracks
            if !is_melodic_name_hint(&tr.track_id)
                && !is_melodic_name_hint(&tr.output_bus)
                && let Some(pid) = tr.part_id.as_deref()
                && !is_melodic_name_hint(pid)
                && let Some(part) = ws.parts.get(pid)
                && part.events.len() >= 8
            {
                let mut durs: Vec<i64> = Vec::with_capacity(part.events.len());
                let mut distinct_notes: BTreeSet<i32> = BTreeSet::new();
                let mut all_in_gm_drum_range = true;
                for ev in &part.events {
                    let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                    if tones.is_empty() {
                        continue;
                    }
                    durs.push(dur.0);
                    for tone in tones {
                        if let Ok(m) = resolve_pitch(&tone.pitch, pid, *at, &topo.spine) {
                            let r = m.round() as i32;
                            if !(35..=81).contains(&r) {
                                all_in_gm_drum_range = false;
                            }
                            distinct_notes.insert(r);
                        }
                    }
                }
                if all_in_gm_drum_range && !durs.is_empty() && distinct_notes.len() <= 8 {
                    durs.sort_unstable();
                    let median = durs[durs.len() / 2];
                    if median <= CANONICAL_PPQ / 2 {
                        return true;
                    }
                }
            }
            false
        })
        .collect()
}

// Clips, note contours and section bounds come out of one walk over the parts.
#[allow(clippy::type_complexity)]
fn build_bus_groups(topo: &SessionTopology, strips: &[StripInfo]) -> Vec<BusGroup> {
    let mut indices = BTreeMap::new();
    let mut groups: Vec<BusGroup> = Vec::new();
    for (track_idx, track) in topo.tracks.iter().enumerate() {
        let group_idx = *indices.entry(track.output_bus.as_str()).or_insert_with(|| {
            let color_idx = groups.len();
            groups.push(BusGroup {
                bus_id: track.output_bus.clone(),
                display_name: theme::humanize_bus_name(&track.output_bus),
                bus_strip_idx: strips
                    .iter()
                    .position(|strip| strip.is_bus && strip.id == track.output_bus),
                track_indices: Vec::new(),
                color_idx,
                mute: false,
                solo: false,
            });
            color_idx
        });
        groups[group_idx].track_indices.push(track_idx);
    }
    groups
}

fn index_timeline_clips(clips: &[TimelineClip], track_count: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = vec![0..0; track_count];
    let mut start = 0;
    while start < clips.len() {
        let track_idx = clips[start].track_index;
        let end = start + clips[start..].partition_point(|clip| clip.track_index == track_idx);
        ranges[track_idx] = start..end;
        start = end;
    }
    ranges
}

struct TimelineClips {
    clips: Vec<TimelineClip>,
    contours: Vec<Vec<NoteContourPt>>,
    pitch_ranges: Vec<(f32, f32)>,
}

fn build_timeline_clips(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    drum_tracks: &[bool],
) -> TimelineClips {
    let mut clips = Vec::new();
    let mut contours: Vec<Vec<NoteContourPt>> = Vec::new();
    let mut track_pitch_ranges = vec![(48.0_f32, 72.0_f32); topo.tracks.len()];

    for (ti, tr) in topo.tracks.iter().enumerate() {
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(part) = ws.parts.get(part_id) else {
            continue;
        };
        let is_drum = drum_tracks.get(ti).copied().unwrap_or(false);
        if is_drum {
            let name_band = drum_band_from_name(&tr.track_id)
                .or_else(|| drum_band_from_name(part_id))
                .or_else(|| drum_band_from_name(&tr.output_bus));
            let mut distinct_pitches: BTreeSet<i32> = BTreeSet::new();
            for ev in &part.events {
                let ScoreEvent::Voicing { at, tones, .. } = ev;
                for tone in tones {
                    if let Ok(m) = resolve_pitch(&tone.pitch, part_id, *at, &topo.spine) {
                        distinct_pitches.insert(m.round() as i32);
                        if distinct_pitches.len() > 2 {
                            break;
                        }
                    }
                }
                if distinct_pitches.len() > 2 {
                    break;
                }
            }
            let single_voice_track = distinct_pitches.len() <= 1;

            for ev in &part.events {
                let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                for tone in tones {
                    let midi =
                        resolve_pitch(&tone.pitch, part_id, *at, &topo.spine).unwrap_or(38.0);
                    let band = if single_voice_track {
                        name_band.unwrap_or_else(|| classify_drum_midi(midi))
                    } else {
                        classify_drum_midi(midi)
                    };
                    let pitch_norm = match band {
                        DrumBand::Low => 0.20,
                        DrumBand::Mid => 0.50,
                        DrumBand::High => 0.80,
                    };
                    clips.push(TimelineClip {
                        track_index: ti,
                        start: *at,
                        dur: *dur,
                        pitch_norm,
                        midi: midi as f32,
                        velocity: tone.velocity.clamp(0.15, 1.0),
                        drum_band: Some(band),
                        contour_idx: None,
                    });
                }
            }
            continue;
        }

        let perf = ws.part_performance.get(part_id);
        let vibrato = perf.and_then(|p| {
            p.all_modifiers().find_map(|m| match m {
                PerformModifier::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                } if *depth_cents > 0.1 && *rate_hz > 0.05 => {
                    Some((*rate_hz, *depth_cents, *delay_s))
                }
                _ => None,
            })
        });
        let slur_glide_s = perf.and_then(|p| {
            p.all_modifiers().find_map(|m| match m {
                PerformModifier::Slur { glide_s } if *glide_s > 1e-4 => Some(*glide_s),
                _ => None,
            })
        });
        let mut score_bends: Vec<(ScoreTick, f32)> = perf
            .map(|p| {
                p.gestures
                    .iter()
                    .filter_map(|g| match g {
                        ScoreGesture::PitchBend { at, semitones } => Some((*at, *semitones)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        score_bends.sort_by_key(|(t, _)| t.0);

        let mut raw_notes: Vec<(ScoreTick, ScoreTick, f32, f32, Option<u32>)> = Vec::new();
        let mut min_midi = f32::INFINITY;
        let mut max_midi = f32::NEG_INFINITY;
        let mut prev_note_end_midi: Option<(ScoreTick, f32)> = None;

        for ev in &part.events {
            let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
            if tones.is_empty() {
                continue;
            }
            let note_end = ScoreTick(at.0 + dur.0);
            let t0_s = topo.spine.ticks_to_seconds(*at).0;
            let t1_s = topo.spine.ticks_to_seconds(note_end).0;
            let dur_s = (t1_s - t0_s).max(1e-4);

            // Preserve individual chord tones (up to 6 distinct semitones per voicing)
            let mut emitted_semitones: [i32; 6] = [i32::MIN; 6];
            let mut emitted_n = 0usize;
            for tone in tones {
                let midi =
                    resolve_pitch(&tone.pitch, part_id, *at, &topo.spine).unwrap_or(60.0) as f32;
                let semi = midi.round() as i32;
                if emitted_semitones[..emitted_n].contains(&semi) {
                    continue;
                }
                if emitted_n >= emitted_semitones.len() {
                    break;
                }
                emitted_semitones[emitted_n] = semi;
                emitted_n += 1;

                let meta = perf.and_then(|p| p.tone_meta.get(&tone.id));
                let slur_from_delta = if let Some(glide_s) = slur_glide_s
                    && tones.len() == 1
                    && let Some((prev_end, prev_m)) = prev_note_end_midi
                    && (at.0 - prev_end.0).abs() <= CANONICAL_PPQ / 2
                    && (prev_m - midi).abs() > 0.2
                    && (prev_m - midi).abs() <= 14.0
                {
                    Some((prev_m - midi, glide_s))
                } else {
                    None
                };

                let contour_opt = sample_note_contour(
                    *at,
                    *dur,
                    dur_s,
                    meta,
                    vibrato,
                    slur_from_delta,
                    &score_bends,
                );
                let contour_idx = contour_opt.map(|pts| {
                    for pt in &pts {
                        min_midi = min_midi.min(midi + pt.pitch_offset_st);
                        max_midi = max_midi.max(midi + pt.pitch_offset_st);
                    }
                    let idx = contours.len() as u32;
                    contours.push(pts);
                    idx
                });

                min_midi = min_midi.min(midi);
                max_midi = max_midi.max(midi);
                raw_notes.push((*at, *dur, midi, tone.velocity.clamp(0.2, 1.0), contour_idx));
                if tones.len() == 1 {
                    prev_note_end_midi = Some((note_end, midi));
                }
            }
        }

        if raw_notes.is_empty() {
            continue;
        }
        let (lo_midi, hi_midi) = compute_fitted_pitch_range(min_midi, max_midi);
        track_pitch_ranges[ti] = (lo_midi, hi_midi);
        let span = (hi_midi - lo_midi).max(1.0);
        for (at, dur, midi, velocity, contour_idx) in raw_notes {
            let pitch_norm = ((midi - lo_midi) / span).clamp(0.04, 0.96);
            clips.push(TimelineClip {
                track_index: ti,
                start: at,
                dur,
                pitch_norm,
                midi,
                velocity,
                drum_band: None,
                contour_idx,
            });
        }
    }
    TimelineClips {
        clips,
        contours,
        pitch_ranges: track_pitch_ranges,
    }
}

/// Sample a compact performed contour `(t, pitch_offset_st, thickness, brightness)` for a note
/// that carries pitch bend, slur glide, vibrato, expression swell, or brightness shaping.
/// Returns `None` for plain flat notes so they render as fast single rectangles.
pub fn sample_note_contour(
    at: ScoreTick,
    dur: ScoreTick,
    dur_s: f64,
    meta: Option<&muz_score::TonePerformanceMeta>,
    vibrato: Option<(f64, f64, f64)>,
    slur_from: Option<(f32, f64)>,
    score_bends: &[(ScoreTick, f32)],
) -> Option<Vec<NoteContourPt>> {
    let note_end = ScoreTick(at.0 + dur.0);
    let pitch_expr = meta.and_then(|m| m.express.get("pitch").or_else(|| m.express.get("tuning")));
    let swell_expr = meta.and_then(|m| {
        m.express
            .get("expression")
            .or_else(|| m.express.get("expr"))
            .or_else(|| m.express.get("volume"))
            .or_else(|| m.express.get("level"))
            .or_else(|| m.express.get("pressure"))
            .or_else(|| m.express.get("aftertouch"))
    });
    let bright_expr = meta.and_then(|m| {
        m.express
            .get("brightness")
            .or_else(|| m.express.get("timbre"))
    });
    let tone_bend = meta
        .and_then(|m| m.bend_semitones)
        .filter(|b| b.abs() > 0.02);

    // Check whether any ScoreGesture::PitchBend is active during this note
    let mut active_bends: Vec<(ScoreTick, f32)> = Vec::new();
    let mut initial_bend = 0.0_f32;
    for &(bt, st) in score_bends {
        if bt <= at {
            initial_bend = st;
        } else if bt < note_end {
            active_bends.push((bt, st));
        } else {
            break;
        }
    }
    let has_score_bend = initial_bend.abs() > 0.02 || !active_bends.is_empty();
    let has_vibrato = vibrato.is_some_and(|(_, depth, delay)| depth > 0.1 && dur_s > delay + 0.03);
    let has_slur = slur_from.is_some();
    let has_pitch_expr = pitch_expr.is_some();
    let has_swell = swell_expr.is_some();
    let has_bright = bright_expr.is_some();

    if !(tone_bend.is_some()
        || has_score_bend
        || has_vibrato
        || has_slur
        || has_pitch_expr
        || has_swell
        || has_bright)
    {
        return None;
    }

    let vib_cycles = vibrato
        .map(|(rate, _, delay)| ((dur_s - delay).max(0.0) * rate).ceil() as usize)
        .unwrap_or(0);
    let num_pts = if has_vibrato {
        (vib_cycles * 6).clamp(10, 28)
    } else if has_slur || has_pitch_expr || has_score_bend {
        12
    } else {
        8
    };

    let eval_score_bend = |tick: ScoreTick| -> f32 {
        let mut cur = initial_bend;
        for &(bt, st) in &active_bends {
            if tick >= bt {
                cur = st;
            } else {
                break;
            }
        }
        cur
    };

    let mut pts = Vec::with_capacity(num_pts + 1);
    for i in 0..=num_pts {
        let t = i as f32 / num_pts as f32;
        let t_sec = t as f64 * dur_s;
        let tick = ScoreTick(at.0 + (t as f64 * dur.0 as f64).round() as i64);

        let mut offset_st = tone_bend.unwrap_or(0.0) + eval_score_bend(tick);
        if let Some(pe) = pitch_expr {
            offset_st += pe.sample(t);
        }
        if let Some((delta_st, glide_s)) = slur_from {
            let glide_frac = (glide_s / dur_s.max(1e-4)).clamp(0.05, 0.75) as f32;
            if t < glide_frac {
                let u = (t / glide_frac).clamp(0.0, 1.0);
                // Smooth ease-out from previous note pitch into target note pitch
                let ease = 1.0 - u * u * (3.0 - 2.0 * u);
                offset_st += delta_st * ease;
            }
        }
        if let Some((rate_hz, depth_cents, delay_s)) = vibrato
            && t_sec > delay_s
        {
            let elapsed = t_sec - delay_s;
            let fade = (elapsed / 0.10).clamp(0.0, 1.0);
            let phase = std::f64::consts::TAU * rate_hz * elapsed;
            offset_st += ((depth_cents / 100.0) * fade * phase.sin()) as f32;
        }

        let thickness = match swell_expr {
            Some(se) => {
                let v = se.sample(t).clamp(0.0, 1.0);
                (0.35 + 1.30 * v).clamp(0.35, 1.65)
            }
            None => 1.0,
        };
        let brightness = match bright_expr {
            Some(be) => be.sample(t).clamp(0.0, 1.0),
            None => 0.5,
        };

        pts.push(NoteContourPt {
            t,
            pitch_offset_st: offset_st,
            thickness,
            brightness,
        });
    }
    Some(pts)
}

/// Extract and index ALL compiled parameter automation curves (`topo.automations`) plus
/// per-track CC, score-level pitch-bend, and MPE expression curves for Arrangement sub-lanes.
pub fn build_automation_lanes(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
) -> Vec<AutomationLane> {
    let mut lanes = Vec::new();

    // Map node_id -> AutoOwner for tracks & buses
    let mut node_owner: BTreeMap<NodeId, AutoOwner> = BTreeMap::new();
    let track_ids: BTreeSet<&str> = topo.tracks.iter().map(|t| t.track_id.as_str()).collect();
    let bus_ids: BTreeSet<&str> = topo.buses.iter().map(|b| b.bus_id.as_str()).collect();

    for tr in &topo.tracks {
        let owner = AutoOwner::Track(tr.track_id.clone());
        if let Some(inst) = tr.instrument_node {
            node_owner.insert(inst, owner.clone());
        }
        for &ins in &tr.insert_nodes {
            node_owner.insert(ins, owner.clone());
        }
    }
    for bus in &topo.buses {
        let owner = AutoOwner::Bus(bus.bus_id.clone());
        node_owner.insert(bus.node_id, owner.clone());
        for &ins in &bus.insert_nodes {
            node_owner.insert(ins, owner.clone());
        }
    }

    let resolve_owner = |target_node: NodeId, node_path: &str| -> AutoOwner {
        if let Some(o) = node_owner.get(&target_node) {
            return o.clone();
        }
        let head = node_path.split('.').next().unwrap_or(node_path);
        if track_ids.contains(head) {
            return AutoOwner::Track(head.to_owned());
        }
        if bus_ids.contains(head) {
            return AutoOwner::Bus(head.to_owned());
        }
        // Fallback: inspect incoming edge to find owning track/bus
        for edge in &topo.edges {
            if edge.to == target_node
                && !edge.is_sidechain
                && let Some(o) = node_owner.get(&edge.from)
            {
                return o.clone();
            }
        }
        AutoOwner::Bus("master".into())
    };

    // 1. Group `topo.automations` by `(target_node, param)`
    let mut grouped: BTreeMap<(NodeId, ParamIdx), Vec<&AutomationSegment>> = BTreeMap::new();
    for seg in &topo.automations {
        grouped
            .entry((seg.target_node, seg.param))
            .or_default()
            .push(seg);
    }

    for ((target_node, param_idx), mut segs) in grouped {
        segs.sort_by_key(|s| s.span.start.0);
        let first = segs[0];
        let owner = resolve_owner(target_node, &first.node_path);
        let dev = topo.devices.iter().find(|d| d.node_id == target_node);
        let pspec = dev.and_then(|d| d.spec.params.iter().find(|p| p.index == param_idx));
        let param_id = pspec
            .map(|p| p.id.clone())
            .unwrap_or_else(|| format!("p{}", param_idx.0));
        let owner_prefix = match &owner {
            AutoOwner::Track(id) | AutoOwner::Bus(id) => id.as_str(),
        };
        let suffix = first
            .node_path
            .strip_prefix(owner_prefix)
            .and_then(|r| r.strip_prefix('.'))
            .unwrap_or("");
        let label = format_automation_param_label(suffix, &param_id);

        let mut points: Vec<AutoPoint> = Vec::new();
        for seg in &segs {
            let seg_interp = if seg.smooth {
                AutoInterp::Smooth
            } else {
                AutoInterp::Linear
            };
            if !seg.waypoints.is_empty() {
                for (wi, &(tick, val, ramp)) in seg.waypoints.iter().enumerate() {
                    let interp = if wi + 1 < seg.waypoints.len() {
                        if ramp { seg_interp } else { AutoInterp::Step }
                    } else {
                        AutoInterp::Step
                    };
                    if let Some(last) = points.last_mut()
                        && last.tick == tick
                    {
                        last.value = val;
                        last.interp_to_next = interp;
                    } else {
                        points.push(AutoPoint {
                            tick,
                            value: val,
                            interp_to_next: interp,
                        });
                    }
                }
            } else {
                if let Some(last) = points.last_mut()
                    && last.tick == seg.span.start
                {
                    last.value = seg.from_value;
                    last.interp_to_next = seg_interp;
                } else {
                    points.push(AutoPoint {
                        tick: seg.span.start,
                        value: seg.from_value,
                        interp_to_next: seg_interp,
                    });
                }
                points.push(AutoPoint {
                    tick: seg.span.end,
                    value: seg.to_value,
                    interp_to_next: AutoInterp::Step,
                });
            }
        }
        if points.is_empty() {
            continue;
        }
        let mut p_min = f32::INFINITY;
        let mut p_max = f32::NEG_INFINITY;
        for pt in &points {
            p_min = p_min.min(pt.value);
            p_max = p_max.max(pt.value);
        }
        let default_value = dev
            .and_then(|d| {
                d.param_values
                    .iter()
                    .find(|(idx, _)| *idx == param_idx)
                    .map(|(_, v)| *v)
            })
            .or_else(|| pspec.map(|p| p.default_value))
            .unwrap_or(points[0].value);

        let scale = pspec.map(|p| p.scale).unwrap_or_else(|| {
            if param_id.contains("db") || param_id.contains("gain") || label == "mute" {
                ParamScale::Decibel {
                    min_db: p_min.min(-60.0),
                    max_db: p_max.max(6.0),
                }
            } else if param_id.contains("hz")
                || param_id.contains("freq")
                || param_id.contains("cutoff")
            {
                ParamScale::LogHz {
                    min_hz: p_min.clamp(20.0, 80.0),
                    max_hz: p_max.max(16_000.0),
                }
            } else {
                ParamScale::Linear {
                    min: p_min.min(0.0),
                    max: p_max.max(1.0),
                }
            }
        });
        let (min_val, max_val) = match scale {
            ParamScale::Linear { min, max } => (min.min(p_min), max.max(p_max)),
            ParamScale::LogHz { min_hz, max_hz } => {
                (min_hz.min(p_min.max(20.0)), max_hz.max(p_max))
            }
            ParamScale::Decibel { min_db, max_db } => (min_db.min(p_min), max_db.max(p_max)),
            ParamScale::Stepped { steps } => (0.0, steps.saturating_sub(1).max(1) as f32),
            ParamScale::Boolean => (0.0, 1.0),
        };
        let bipolar = param_id == "pan"
            || (min_val < -0.01 && max_val > 0.01 && (min_val + max_val).abs() < 0.05);

        lanes.push(AutomationLane {
            owner,
            kind: AutoLaneKind::Param {
                target_node,
                param_idx,
            },
            label,
            scale,
            bipolar,
            default_value,
            min_val,
            max_val,
            points,
        });
    }

    // 2. Per-track CC, Pitch Bend, and MPE Expression sub-lanes from `PartPerformanceData`
    for tr in &topo.tracks {
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(perf) = ws.part_performance.get(part_id) else {
            continue;
        };
        let part = ws.parts.get(part_id);
        let owner = AutoOwner::Track(tr.track_id.clone());

        // 2a. Control Change (CC) lanes (`CC64 sustain`, `CC1 mod`, etc.)
        let mut cc_map: BTreeMap<u8, Vec<AutoPoint>> = BTreeMap::new();
        for g in &perf.gestures {
            if let ScoreGesture::ControlChange { at, cc, value } = g {
                let norm_v = if *value > 1.0 {
                    (*value / 127.0).clamp(0.0, 1.0)
                } else {
                    value.clamp(0.0, 1.0)
                };
                cc_map.entry(*cc).or_default().push(AutoPoint {
                    tick: *at,
                    value: norm_v,
                    interp_to_next: if *cc == 64 || *cc == 67 {
                        AutoInterp::Step
                    } else {
                        AutoInterp::Linear
                    },
                });
            }
        }
        if let Some(part) = part {
            for ev in &part.events {
                let ScoreEvent::Voicing { at, tones, .. } = ev;
                for tone in tones {
                    if let Some(meta) = perf.tone_meta.get(&tone.id) {
                        for &(cc, value) in &meta.cc {
                            let norm_v = if value > 1.0 {
                                (value / 127.0).clamp(0.0, 1.0)
                            } else {
                                value.clamp(0.0, 1.0)
                            };
                            cc_map.entry(cc).or_default().push(AutoPoint {
                                tick: *at,
                                value: norm_v,
                                interp_to_next: AutoInterp::Step,
                            });
                        }
                    }
                }
            }
            // Also materialize `PerformModifier::Pedal` as CC sustain pulses when no explicit CC exists
            for m in perf.all_modifiers() {
                if let PerformModifier::Pedal { cc, half_pedal, .. } = m
                    && !cc_map.contains_key(cc)
                {
                    let mut pts = Vec::new();
                    let mut last_at = i64::MIN;
                    let mut last_end = ScoreTick::ZERO;
                    for ev in &part.events {
                        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                        if tones.is_empty() {
                            continue;
                        }
                        if at.0 - last_at >= CANONICAL_PPQ / 2 {
                            if !pts.is_empty() {
                                let lift = ScoreTick((at.0 - CANONICAL_PPQ / 16).max(last_at + 1));
                                pts.push(AutoPoint {
                                    tick: lift,
                                    value: 0.0,
                                    interp_to_next: AutoInterp::Step,
                                });
                            }
                            pts.push(AutoPoint {
                                tick: *at,
                                value: half_pedal.clamp(0.0, 1.0),
                                interp_to_next: AutoInterp::Step,
                            });
                            last_at = at.0;
                        }
                        last_end = last_end.max(ScoreTick(at.0 + dur.0));
                    }
                    if !pts.is_empty() {
                        pts.push(AutoPoint {
                            tick: last_end,
                            value: 0.0,
                            interp_to_next: AutoInterp::Step,
                        });
                        cc_map.insert(*cc, pts);
                    }
                }
            }
        }
        for (cc, mut pts) in cc_map {
            pts.sort_by_key(|p| p.tick.0);
            if pts.is_empty() {
                continue;
            }
            let label = match cc {
                1 => "CC1 mod".into(),
                7 => "CC7 vol".into(),
                11 => "CC11 expr".into(),
                64 => "CC64 sustain".into(),
                67 => "CC67 soft".into(),
                n => format!("CC{n}"),
            };
            lanes.push(AutomationLane {
                owner: owner.clone(),
                kind: AutoLaneKind::ControlChange { cc },
                label,
                scale: ParamScale::Linear { min: 0.0, max: 1.0 },
                bipolar: false,
                default_value: 0.0,
                min_val: 0.0,
                max_val: 1.0,
                points: pts,
            });
        }

        // 2b. Pitch Bend sub-lane (when part has explicit ScoreGesture::PitchBend or tone bends)
        let mut bend_pts: Vec<AutoPoint> = Vec::new();
        for g in &perf.gestures {
            if let ScoreGesture::PitchBend { at, semitones } = g {
                bend_pts.push(AutoPoint {
                    tick: *at,
                    value: *semitones,
                    interp_to_next: AutoInterp::Linear,
                });
            }
        }
        if let Some(part) = part {
            for ev in &part.events {
                let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                for tone in tones {
                    if let Some(meta) = perf.tone_meta.get(&tone.id) {
                        if let Some(st) = meta.bend_semitones
                            && st.abs() > 0.02
                        {
                            bend_pts.push(AutoPoint {
                                tick: *at,
                                value: st,
                                interp_to_next: AutoInterp::Step,
                            });
                            bend_pts.push(AutoPoint {
                                tick: ScoreTick(at.0 + dur.0),
                                value: 0.0,
                                interp_to_next: AutoInterp::Step,
                            });
                        }
                        if let Some(pe) = meta
                            .express
                            .get("pitch")
                            .or_else(|| meta.express.get("tuning"))
                        {
                            append_express_curve_points(&mut bend_pts, *at, *dur, pe);
                        }
                    }
                }
            }
        }
        if !bend_pts.is_empty() {
            bend_pts.sort_by_key(|p| p.tick.0);
            let max_abs = bend_pts
                .iter()
                .map(|p| p.value.abs())
                .fold(2.0_f32, f32::max)
                .ceil();
            lanes.push(AutomationLane {
                owner: owner.clone(),
                kind: AutoLaneKind::PitchBend,
                label: "pitch bend".into(),
                scale: ParamScale::Linear {
                    min: -max_abs,
                    max: max_abs,
                },
                bipolar: true,
                default_value: 0.0,
                min_val: -max_abs,
                max_val: max_abs,
                points: bend_pts,
            });
        }

        // 2c. Per-note MPE Expression sub-lanes (`expression`, `volume`, `level`, `brightness`, etc.)
        if let Some(part) = part {
            let mut expr_map: BTreeMap<String, Vec<AutoPoint>> = BTreeMap::new();
            for ev in &part.events {
                let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
                for tone in tones {
                    if let Some(meta) = perf.tone_meta.get(&tone.id) {
                        for (ename, curve) in &meta.express {
                            if matches!(
                                ename.as_str(),
                                "pitch" | "tuning" | "nudge_ms" | "timing_ms" | "offset_ms"
                            ) {
                                continue;
                            }
                            let pts = expr_map.entry(ename.clone()).or_default();
                            append_express_curve_points(pts, *at, *dur, curve);
                        }
                    }
                }
            }
            for (ename, mut pts) in expr_map {
                pts.sort_by_key(|p| p.tick.0);
                if pts.is_empty() {
                    continue;
                }
                let bipolar = ename == "pan";
                let (min_val, max_val) = if bipolar { (-1.0, 1.0) } else { (0.0, 1.0) };
                lanes.push(AutomationLane {
                    owner: owner.clone(),
                    kind: AutoLaneKind::Expression {
                        lane_name: ename.clone(),
                    },
                    label: ename,
                    scale: ParamScale::Linear {
                        min: min_val,
                        max: max_val,
                    },
                    bipolar,
                    default_value: if bipolar { 0.0 } else { 0.5 },
                    min_val,
                    max_val,
                    points: pts,
                });
            }
        }
    }

    lanes
}

/// Format a clean, stutter-free automation lane label from a stripped `node_path` suffix and
/// parameter ID (e.g. `out.gain_db` + `gain_db` -> `gain`, `morph.cutoff_hz` + `cutoff_hz` ->
/// `morph · cutoff`, `morph.morph` + `morph` -> `morph`).
fn format_automation_param_label(suffix: &str, param_id: &str) -> String {
    if suffix == "mute" {
        return "mute".to_owned();
    }
    if suffix.starts_with("send.") {
        return suffix.trim_end_matches(".gain_db").to_owned();
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in suffix.split('.').filter(|s| !s.is_empty()) {
        if parts.last().copied() != Some(seg) {
            parts.push(seg);
        }
    }
    if !param_id.is_empty() && parts.last().copied() != Some(param_id) {
        parts.push(param_id);
    }
    // Collapse redundant leading `out` or `gain` wrapper before `gain_db`
    if parts.len() == 2
        && (parts[0] == "out" || parts[0] == "gain")
        && (parts[1] == "gain_db" || parts[1] == "gain")
    {
        return "gain".to_owned();
    }
    if parts.len() == 1 && parts[0] == "gain_db" {
        return "gain".to_owned();
    }
    let cleaned: Vec<&str> = parts
        .into_iter()
        .filter(|&p| p != "out")
        .map(|p| match p {
            "gain_db" => "gain",
            "cutoff_hz" => "cutoff",
            other => other,
        })
        .collect();
    // Final consecutive dedup after normalizing `gain_db` -> `gain`
    let mut final_parts: Vec<&str> = Vec::new();
    for p in cleaned {
        if final_parts.last().copied() != Some(p) {
            final_parts.push(p);
        }
    }
    if final_parts.is_empty() {
        param_id.to_owned()
    } else {
        final_parts.join(" · ")
    }
}

fn append_express_curve_points(
    out: &mut Vec<AutoPoint>,
    at: ScoreTick,
    dur: ScoreTick,
    curve: &ExpressCurve,
) {
    match curve {
        ExpressCurve::Scalar(v) => {
            out.push(AutoPoint {
                tick: at,
                value: *v,
                interp_to_next: AutoInterp::Step,
            });
            out.push(AutoPoint {
                tick: ScoreTick(at.0 + dur.0),
                value: *v,
                interp_to_next: AutoInterp::Step,
            });
        }
        ExpressCurve::Piecewise(pts) => {
            for (i, &(t_norm, v)) in pts.iter().enumerate() {
                let tick =
                    ScoreTick(at.0 + (t_norm.clamp(0.0, 1.0) as f64 * dur.0 as f64).round() as i64);
                let interp = if i + 1 < pts.len() {
                    AutoInterp::Linear
                } else {
                    AutoInterp::Step
                };
                out.push(AutoPoint {
                    tick,
                    value: v,
                    interp_to_next: interp,
                });
            }
        }
    }
}

/// Compute a per-track (or per-group) auto-fitted pitch range `[lo, hi]` padded by `±2`
/// semitones with a minimum span of `12` semitones so single-note pedal tones sit calmly
/// centered while melodic contours fill their lane height gracefully.
pub fn compute_fitted_pitch_range(min_midi: f32, max_midi: f32) -> (f32, f32) {
    if !min_midi.is_finite() || !max_midi.is_finite() || min_midi > max_midi {
        return (48.0, 72.0);
    }
    let center = (min_midi + max_midi) * 0.5;
    let padded_span = ((max_midi - min_midi) + 4.0).max(12.0);
    (center - padded_span * 0.5, center + padded_span * 0.5)
}

struct SketchBuildResult {
    roll: SketchRoll,
    section_id: String,
    empty_reason: Option<String>,
    notice: Option<String>,
    requested_span: Option<TickSpan>,
}

fn bar_window_around(
    spine: &muz_types::FormSpine,
    focus_tick: ScoreTick,
    window_bars: u32,
) -> TickSpan {
    let sec = spine
        .sections
        .iter()
        .find(|s| focus_tick >= s.span.start && focus_tick < s.span.end)
        .or_else(|| spine.sections.first());
    let total_end = spine
        .sections
        .last()
        .map(|s| s.span.end)
        .unwrap_or(ScoreTick(CANONICAL_PPQ * 16));
    if let Some(s) = sec {
        let bar = s.meter.bar_ticks().0.max(CANONICAL_PPQ);
        let rel = (focus_tick.0 - s.span.start.0).max(0);
        let bar_start = s.span.start.0 + (rel / bar) * bar;
        let end = (bar_start + bar * window_bars.max(1) as i64)
            .min(total_end.0)
            .max(bar_start + bar);
        TickSpan {
            start: ScoreTick(bar_start),
            end: ScoreTick(end),
        }
    } else {
        TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 4 * window_bars.max(1) as i64),
        }
    }
}

fn bar_num_in_spine(spine: &muz_types::FormSpine, tick: ScoreTick) -> u32 {
    let mut bar_num: u32 = 1;
    for sec in &spine.sections {
        let bt = sec.meter.bar_ticks().0.max(1);
        if tick < sec.span.end {
            return bar_num + ((tick.0 - sec.span.start.0).max(0) / bt) as u32;
        }
        bar_num += ((sec.span.end.0 - sec.span.start.0) / bt).max(1) as u32;
    }
    bar_num
}

fn fmt_bars_in_spine(spine: &muz_types::FormSpine, span: TickSpan) -> String {
    let a = bar_num_in_spine(spine, span.start);
    let b = bar_num_in_spine(spine, ScoreTick((span.end.0 - 1).max(span.start.0))).max(a);
    if a == b {
        format!("{a}")
    } else {
        format!("{a}–{b}")
    }
}

/// Truthful Sketch loader:
/// 1. NEVER falls back to another track's part!
/// 2. Always defaults to Chromatic coordinate space.
/// 3. If the track is silent in the requested window, auto-locates the nearest sounding bars
///    and returns an explicit inline notice (`"<track> is silent in bars A–B. Showing bars C–D."`).
fn build_sketch_for_track(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    track_idx: usize,
    explicit_span: Option<TickSpan>,
    focus_tick: ScoreTick,
    window_bars: u32,
) -> SketchBuildResult {
    let track = topo.tracks.get(track_idx);
    let track_name = track
        .map(|t| t.track_id.clone())
        .unwrap_or_else(|| "track".into());
    let req_span =
        explicit_span.unwrap_or_else(|| bar_window_around(&topo.spine, focus_tick, window_bars));

    let Some(part_id) = track.and_then(|t| t.part_id.clone()) else {
        let sec_id = topo
            .spine
            .sections
            .iter()
            .find(|s| req_span.start >= s.span.start && req_span.start < s.span.end)
            .map(|s| s.id.clone())
            .unwrap_or_else(|| "section#1".into());
        let roll = SketchRoll::new(
            track_name.clone(),
            OccurrencePath(vec![sec_id.clone()]),
            req_span,
            topo.spine.clone(),
            SketchCoordinateSpace::Chromatic,
        );
        return SketchBuildResult {
            roll,
            section_id: sec_id,
            empty_reason: Some(format!(
                "Track `{track_name}` has no note part to sketch. Pick a melodic or drum track above."
            )),
            notice: None,
            requested_span: None,
        };
    };

    let Some(part) = ws.parts.get(&part_id) else {
        let sec_id = topo
            .spine
            .sections
            .first()
            .map(|s| s.id.clone())
            .unwrap_or_else(|| "section#1".into());
        let roll = SketchRoll::new(
            part_id.clone(),
            OccurrencePath(vec![sec_id.clone()]),
            req_span,
            topo.spine.clone(),
            SketchCoordinateSpace::Chromatic,
        );
        return SketchBuildResult {
            roll,
            section_id: sec_id,
            empty_reason: Some(format!("Part `{part_id}` has no compiled note events.")),
            notice: None,
            requested_span: None,
        };
    };

    // Check if the part plays inside req_span
    let has_in_req = part.events.iter().any(|ev| {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        !tones.is_empty() && *at < req_span.end && ScoreTick(at.0 + dur.0) > req_span.start
    });

    let (actual_span, notice, requested_span) = if has_in_req || explicit_span.is_some() {
        (req_span, None, None)
    } else if let Some(nearest_tick) = part
        .events
        .iter()
        .filter_map(|ev| {
            let ScoreEvent::Voicing { at, tones, .. } = ev;
            (!tones.is_empty()).then_some(*at)
        })
        .min_by_key(|t| (t.0 - req_span.start.0).abs())
    {
        let jumped = bar_window_around(&topo.spine, nearest_tick, window_bars);
        let msg = format!(
            "{track_name} is silent in bars {}. Showing bars {}.",
            fmt_bars_in_spine(&topo.spine, req_span),
            fmt_bars_in_spine(&topo.spine, jumped)
        );
        (jumped, Some(msg), Some(req_span))
    } else {
        (
            req_span,
            Some(format!("{track_name} has no notes in this piece yet.")),
            None,
        )
    };

    let sec_id = topo
        .spine
        .sections
        .iter()
        .find(|s| actual_span.start >= s.span.start && actual_span.start < s.span.end)
        .or_else(|| topo.spine.sections.first())
        .map(|s| s.id.clone())
        .unwrap_or_else(|| "section#1".into());

    let mut roll = SketchRoll::from_part_score(
        part,
        OccurrencePath(vec![sec_id.clone()]),
        actual_span,
        topo.spine.clone(),
        SketchCoordinateSpace::Chromatic,
    );
    roll.grid = GridDivision::Sixteenth;
    roll.boundary_policy = BoundaryPolicy::ClipIncomingSustainsAtStart;
    if let Some(first) = roll.notes.first_mut() {
        first.selected = true;
    }

    SketchBuildResult {
        roll,
        section_id: sec_id,
        empty_reason: None,
        notice,
        requested_span,
    }
}

fn build_sketch_exact_span(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    track_idx: usize,
    span: TickSpan,
) -> SketchBuildResult {
    build_sketch_for_track(ws, topo, track_idx, Some(span), span.start, 2)
}

/// The control a single-parameter record moves, if it is one.
fn single_param_control(rec: &ChangeRecord) -> Option<ControlKey> {
    match rec.mutations.as_slice() {
        [ChangeMutation::Param(p)] => Some((p.node_path.clone(), p.param_id.clone())),
        _ => None,
    }
}

fn classify_change_lens(rec: &ChangeRecord) -> LensKind {
    if rec.mutations.is_empty() {
        return LensKind::Opaque;
    }
    if rec
        .mutations
        .iter()
        .all(|m| matches!(m, ChangeMutation::Param(_)))
    {
        LensKind::Iso
    } else {
        LensKind::Proj
    }
}

fn compatible_bars(old: &muz_types::FormSpine, new: &muz_types::FormSpine) -> bool {
    old.pickup_ticks == new.pickup_ticks
        && !old.sections.is_empty()
        && old.sections.len() == new.sections.len()
        && old
            .sections
            .iter()
            .zip(&new.sections)
            .all(|(a, b)| a.id == b.id && a.span == b.span && a.bars() == b.bars())
}

fn compiled_local_spine(ws: &CompiledWorkspace) -> Option<PathBuf> {
    let spine = ws.root_dir.join("spine.mz").canonicalize().ok()?;
    ws.loaded_files
        .iter()
        .filter(|file| file.file_name().is_some_and(|name| name == "spine.mz"))
        .any(|file| file.canonicalize().ok().as_ref() == Some(&spine))
        .then_some(spine)
}

fn target_spine(target: &Path) -> Option<PathBuf> {
    let dir = if target.is_dir() {
        target
    } else {
        target.parent()?
    };
    dir.join("spine.mz").canonicalize().ok()
}

fn same_piece_root(active: Option<&Path>, target: &Path) -> bool {
    fn piece_root(path: &Path) -> Option<&Path> {
        let dir = if path.is_dir() { path } else { path.parent()? };
        if let Some(root) = dir.ancestors().find_map(|ancestor| {
            (ancestor.file_name().is_some_and(|name| name == "revisions"))
                .then(|| ancestor.parent())
                .flatten()
        }) {
            return Some(root);
        }
        // A folder containing independent standalone .mz files is a library.
        // Structured piece markers and revision folders identify a project root.
        (path.is_dir() || crate::library::is_piece_dir(dir) || dir.join("revisions").is_dir())
            .then_some(dir)
    }
    active == Some(target)
        || active
            .and_then(piece_root)
            .is_some_and(|root| Some(root) == piece_root(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_collaboration_from_disk_only_reports_actual_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let notes_dir = tmp.path().join(".muzdesk/notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        let note_path = notes_dir.join("01TESTNOTE.toml");
        std::fs::write(
            &note_path,
            "ulid = \"01TESTNOTE\"\nbase_revision = 0\nbody = \"first\"\nattached_changes = []\n",
        )
        .unwrap();

        let mut st = DeskState::demo_session(true);
        assert!(
            st.reload_collaboration_from_disk(tmp.path()),
            "initial load of new .muzdesk/ note must report changed=true"
        );
        assert_eq!(st.notes.len(), 1);
        assert!(
            !st.reload_collaboration_from_disk(tmp.path()),
            "rescanning unchanged .muzdesk/ must return changed=false"
        );

        std::fs::write(
            &note_path,
            "ulid = \"01TESTNOTE\"\nbase_revision = 0\nbody = \"edited\"\nattached_changes = []\n",
        )
        .unwrap();
        assert!(
            st.reload_collaboration_from_disk(tmp.path()),
            "editing an existing note body must report changed=true even when counts match"
        );
        assert_eq!(st.notes[0].body, "edited");
        assert!(
            !st.reload_collaboration_from_disk(tmp.path()),
            "subsequent rescan after ingesting edit must return changed=false"
        );
    }
    #[test]
    fn compile_worker_serializes_and_replaces_queued_requests_even_after_a_panic() {
        let (requests, recv) = mpsc::channel();
        let (completions, results) = mpsc::channel();
        let (started, started_rx) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            CompileWorker::run(recv, completions, |path| {
                started.send(path.to_path_buf()).unwrap();
                if path == Path::new("first.mz") {
                    released.recv().unwrap();
                    panic!("test compile panic");
                }
                Err(vec![compile_worker_error(path, "test compile failure")])
            })
        });
        let queue = |seq, path| {
            requests
                .send(CompileRequest {
                    seq,
                    path: PathBuf::from(path),
                    waker: None,
                })
                .unwrap();
        };
        let timeout = Duration::from_secs(5);
        queue(1, "first.mz");
        assert_eq!(
            started_rx.recv_timeout(timeout).unwrap(),
            Path::new("first.mz")
        );
        queue(2, "second.mz");
        queue(3, "third.mz");
        assert!(started_rx.try_recv().is_err());
        release.send(()).unwrap();
        assert!(matches!(
            results.recv_timeout(timeout).unwrap(),
            BgCompletion::PieceCompiled { seq: 1, result: Err(diags), .. } if diags[0].message.contains("panicked")
        ));
        assert_eq!(
            started_rx.recv_timeout(timeout).unwrap(),
            Path::new("third.mz")
        );
        assert!(matches!(
            results.recv_timeout(timeout).unwrap(),
            BgCompletion::PieceCompiled { seq: 3, .. }
        ));
        drop(requests);
        worker.join().unwrap();
        assert!(started_rx.try_recv().is_err());
    }

    #[test]
    fn background_completions_from_a_previous_target_are_ignored() {
        let mut desk = DeskState::demo_session(true);
        let freeze = desk
            .register_bg_job(BgJobKind::Freeze("lead".into()), String::new())
            .stamp;
        let render = desk.register_bg_job(BgJobKind::Bounce, String::new()).stamp;
        let abx = desk.register_bg_job(BgJobKind::Abx, String::new()).stamp;
        let cpu = desk
            .register_bg_job(BgJobKind::MeasureCpu, String::new())
            .stamp;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("piece.mz");
        std::fs::write(
            &target,
            "piece next\nmeter 4/4\ntempo 120bpm\nform main:1\n",
        )
        .unwrap();
        desk.open_piece_path_sync(&target);
        let tx = desk.services.bg_jobs.sender();
        let clip = || BounceClip::from_planar("stale", &[0.0; 16], &[0.0; 16], DEFAULT_SAMPLE_RATE);
        tx.send(BgCompletion::FreezeCacheDone {
            job: freeze,
            cut: FreezeCut::test_cut("lead"),
            result: Err("stale".into()),
        })
        .unwrap();
        tx.send(BgCompletion::BounceDone {
            job: render,
            result: Err("stale".into()),
        })
        .unwrap();
        tx.send(BgCompletion::AbxReady {
            job: abx,
            request_ulid: Some("old".into()),
            offset_secs: 0.0,
            result: Ok(vec![clip(), clip()]),
        })
        .unwrap();
        tx.send(BgCompletion::CpuMeasured {
            job: cpu,
            result: Ok([(NodeId(1), 1.0)].into()),
        })
        .unwrap();
        desk.poll_background_jobs();
        assert!(desk.bg_jobs.is_empty());
        assert!(desk.freeze_states.is_empty());
        assert!(!desk.render_play_active);
        assert!(!desk.abx.clips_loaded);
        assert!(desk.abx.active_request_ulid.is_none());
        assert!(desk.measured_cpu_pct.is_empty());
        assert!(desk.bg_job_errors.is_empty());
        desk.shutdown();
    }

    #[test]
    fn concurrent_freeze_progress_and_cancellation_are_per_track_and_reload_invalidates_pcm() {
        let mut desk = DeskState::demo_session(true);
        let a = desk.register_bg_job(BgJobKind::Freeze("a".into()), String::new());
        let b = desk.register_bg_job(BgJobKind::Freeze("b".into()), String::new());
        desk.freeze_states.extend([
            ("a".into(), FreezeStatus::Queued),
            ("b".into(), FreezeStatus::Queued),
        ]);
        a.progress_pct.store(20, Ordering::Relaxed);
        b.progress_pct.store(65, Ordering::Relaxed);
        assert!(desk.poll_freeze_progress());
        assert_eq!(desk.freeze_status_for("a"), FreezeStatus::Freezing(20));
        assert_eq!(desk.freeze_status_for("b"), FreezeStatus::Freezing(65));
        desk.cancel_bg_job(a.stamp.job_id);
        assert!(a.cancel.load(Ordering::Relaxed));
        assert!(!b.cancel.load(Ordering::Relaxed));
        assert_eq!(desk.freeze_status_for("a"), FreezeStatus::Live);

        desk.apply_workspace_hot(desk.workspace.clone(), false, false, "reload".into());
        desk.services
            .bg_jobs
            .sender()
            .send(BgCompletion::FreezeCacheDone {
                job: b.stamp,
                cut: FreezeCut::test_cut("b"),
                result: Err("stale".into()),
            })
            .unwrap();
        desk.poll_background_jobs();
        assert_eq!(desk.freeze_status_for("b"), FreezeStatus::OutOfDate);
        assert!(desk.bg_jobs.is_empty());
    }

    #[test]
    fn successful_source_reload_does_not_erase_an_unrelated_job_error() {
        let mut desk = DeskState::demo_session(true);
        let job = desk.register_bg_job(BgJobKind::Gates, String::new()).stamp;
        desk.services
            .bg_jobs
            .sender()
            .send(BgCompletion::GatesDone {
                job,
                result: Err("render problem".into()),
            })
            .unwrap();
        desk.poll_background_jobs();
        desk.set_compile_error(
            vec![compile_worker_error(
                Path::new("piece.mz"),
                "compile problem",
            )],
            "compile problem".into(),
        );
        desk.apply_workspace_hot(desk.workspace.clone(), false, false, "reload".into());
        assert!(desk.compile_diagnostics.is_empty());
        assert_eq!(desk.bg_job_errors.len(), 1);
        assert_eq!(desk.bg_job_errors[0].kind, BgJobKind::Gates);
        assert!(
            desk.error_banner
                .as_deref()
                .is_some_and(|message| message.contains("render problem"))
        );
    }
}
