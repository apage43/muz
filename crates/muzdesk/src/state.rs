//! Live studio session state for `mz desk`: real `CompiledWorkspace`,
//! `DeskAudioEngine`, 60fps `LiveBindings`, `FormSpine` timeline & camera,
//! `SketchRoll`, `KeyboardState` + `NoodleBuffer`, `LibraryState`, `WorkspaceWatcher`,
//! A/B/X `BouncePlayer`, and `.muzdesk/{notes,requests,answers,changes}` CAS workflow.

use crate::clock::{Every, LiveBindings};
use crate::engine::{
    DEFAULT_SAMPLE_RATE, EngineCmd, EngineHandle, compile_concrete_target,
    compile_default_or_target, compile_embedded_centrifuge, ensure_renderable_topology,
    first_sounding_tick, render_workspace_span_clip,
};
use crate::library::{DeskConfig, LibraryState, env_library_var, resolve_launch_target};
use crate::mix::{compute_live_mix_overrides, format_param_value, norm_to_param, param_to_norm};
use crate::noodle::NoodleBuffer;
use crate::player::BounceClip;
use crate::watcher::{WatchEvent, WorkspaceWatcher};
use muz_kb::{KeyboardEvent, KeyboardState};
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp,
    RequestRecord, ShmTelemetrySnapshot, SketchCoordinateSpace,
};
use muz_score::{CompiledWorkspace, ScoreEvent, apply_change_to_workspace, resolve_pitch};
use muz_sketch::{GridDivision, SketchRoll};
use muz_types::{
    BoundaryPolicy, CANONICAL_PPQ, LensKind, Meter, NodeId, OccurrencePath, ParamIdx, ParamScale,
    RenderHorizon, ScoreTick, Seconds, SectionSpine, SessionTopology, TempoCurve, TickSpan,
};
use muz_workspace::{CollaborationStore, compute_mz_tree_digest, generate_ulid};
use rune::{TextEdit, Tx, Waker};
use std::path::{Path, PathBuf};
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

/// Blind A/B/X listening comparator state.
#[derive(Clone, Debug)]
pub struct AbxState {
    pub active: AbxSide,
    pub hidden_x_is_b: bool,
    pub revealed: bool,
    pub compare_active: bool,
    pub clips_loaded: bool,
    pub label_a: String,
    pub label_b: String,
    pub lufs_a: f32,
    pub lufs_b: f32,
}

impl AbxState {
    pub fn effective_is_b(&self) -> bool {
        match self.active {
            AbxSide::A => false,
            AbxSide::B => true,
            AbxSide::X => self.hidden_x_is_b,
        }
    }

    pub fn active_lufs(&self) -> f32 {
        if self.effective_is_b() {
            self.lufs_b
        } else {
            self.lufs_a
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockMode {
    ChannelStrips,
    SignalFlow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailTab {
    Overview,
    Collab,
    CstInspector,
    Source,
}

/// Active sub-view inside the explicit `Source` drawer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceTab {
    Source,
    CstDiff,
}

/// Progressive-disclosure panel toggles. All studio drawers start collapsed (`false`)
/// so `mz desk` opens in a calm Listen-first arrangement view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeskPanels {
    pub mix: bool,
    pub sketch: bool,
    pub keys: bool,
    pub source: bool,
    pub review: bool,
}

impl DeskPanels {
    pub fn any_open(self) -> bool {
        self.mix || self.sketch || self.keys || self.source || self.review
    }

    pub fn close_all(&mut self) {
        *self = Self::default();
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
    pub pad: f32,
    pub gap: f32,
    pub drawer_w: f32,
    pub right_w: f32,
    pub body_h: f32,
    pub center_w: f32,
    pub arr_h: f32,
    pub sketch_h: f32,
    pub mix_h: f32,
    pub keys_h: f32,
    pub arr_inner_pad: f32,
    pub lane_hdr_w: f32,
    pub timeline_w: f32,
    pub sketch_gutter_w: f32,
    pub sketch_grid_w: f32,
    pub lane_meter_w: f32,
    pub fader_h: f32,
    pub top_master_w: f32,
}

impl DeskLayout {
    pub fn compute(viewport: (f32, f32), drawer_open: bool, panels: DeskPanels) -> Self {
        let (vw, vh) = viewport;
        let compact = vw < 1420.0 || vh < 860.0;
        let bar_h = if compact { 42.0 } else { 46.0 };
        let pad = if compact { 8.0 } else { 10.0 };
        let gap = if compact { 6.0 } else { 8.0 };
        let drawer_w = if drawer_open {
            if compact { 216.0 } else { 244.0 }
        } else {
            0.0
        };
        let right_w = if panels.source {
            if compact { 370.0 } else { 460.0 }
        } else if panels.review {
            if compact { 326.0 } else { 392.0 }
        } else {
            0.0
        };
        let h_gaps = (if drawer_open { 1.0 } else { 0.0 }) + (if right_w > 0.0 { 1.0 } else { 0.0 });
        let body_h = (vh - bar_h - pad * 2.0).max(320.0);
        let center_w = (vw - drawer_w - right_w - pad * 2.0 - gap * h_gaps).max(460.0);

        let keys_h = if panels.keys {
            if compact { 96.0 } else { 108.0 }
        } else {
            0.0
        };
        let active_v_panels = 1
            + usize::from(panels.sketch)
            + usize::from(panels.mix)
            + usize::from(panels.keys);
        let v_gaps = (active_v_panels.saturating_sub(1)) as f32 * gap;
        let avail = (body_h - keys_h - v_gaps).max(220.0);

        let (arr_h, sketch_h, mix_h) = match (panels.mix, panels.sketch) {
            (false, false) => (avail, 0.0, 0.0),
            (true, false) => {
                let mh = (avail * 0.44).round().clamp(210.0, 360.0).min(avail - 160.0).max(160.0);
                ((avail - mh).max(160.0), 0.0, mh)
            }
            (false, true) => {
                let sh = (avail * 0.56).round().clamp(220.0, 480.0).min(avail - 150.0).max(160.0);
                ((avail - sh).max(150.0), sh, 0.0)
            }
            (true, true) => {
                let ah = (avail * 0.32).round().max(148.0);
                let sh = (avail * 0.36).round().max(164.0);
                let mh = (avail - ah - sh).max(160.0);
                (ah, sh, mh)
            }
        };

        let arr_inner_pad = if panels.any_open() { 8.0 } else { 12.0 };
        let lane_hdr_w = if compact { 156.0 } else { 180.0 };
        let timeline_w = (center_w - arr_inner_pad * 2.0 - lane_hdr_w).max(200.0);
        let sketch_gutter_w = if compact { 78.0 } else { 90.0 };
        let sketch_grid_w = (center_w - 12.0 - sketch_gutter_w).max(220.0);
        let lane_meter_w = if compact { 24.0 } else { 36.0 };
        let fader_h = if mix_h > 0.0 {
            ((mix_h - 156.0) * 0.60).round().clamp(44.0, 108.0)
        } else {
            58.0
        };
        let top_master_w = if compact { 38.0 } else { 48.0 };

        Self {
            vw,
            vh,
            compact,
            bar_h,
            pad,
            gap,
            drawer_w,
            right_w,
            body_h,
            center_w,
            arr_h,
            sketch_h,
            mix_h,
            keys_h,
            arr_inner_pad,
            lane_hdr_w,
            timeline_w,
            sketch_gutter_w,
            sketch_grid_w,
            lane_meter_w,
            fader_h,
            top_master_w,
        }
    }
}

/// A staged `.muzdesk/changes/<ulid>.toml` record annotated with its static lens grade.
#[derive(Clone, Debug)]
pub struct ChangeCard {
    pub record: ChangeRecord,
    pub lens_grade: LensKind,
    pub target_file: String,
    pub needs_generalize: bool,
}

/// Live interactive parameter readout bound to a real `DeviceInstanceSpec` node & `ParamSpec`.
#[derive(Clone, Debug)]
pub struct StripParamReadout {
    pub node_id: NodeId,
    pub node_path: String,
    pub param_idx: ParamIdx,
    pub param_id: String,
    pub label: String,
    pub scale: ParamScale,
    pub value: f32,
    pub default_value: f32,
    pub formatted: String,
    pub normalized: f32,
}

/// Render horizon & device control summary for a mixer strip or signal-flow node.
#[derive(Clone, Debug)]
pub struct StripInfo {
    pub id: String,
    pub node_id: NodeId,
    pub device_label: String,
    pub is_bus: bool,
    pub output_target: String,
    pub horizon: RenderHorizon,
    pub gain_db: f32,
    pub default_gain_db: f32,
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    pub telemetry_index: Option<usize>,
    pub params: Vec<StripParamReadout>,
}

/// Simplified note/clip block for rendering the arrangement timeline lanes.
#[derive(Clone, Copy, Debug)]
pub struct TimelineClip {
    pub track_index: usize,
    pub start: ScoreTick,
    pub dur: ScoreTick,
    pub pitch_norm: f32,
    pub velocity: f32,
}

/// Horizontal zoom/pan camera for the arrangement timeline.
#[derive(Clone, Copy, Debug)]
pub struct ArrangementCamera {
    /// Zoom factor (`1.0` = full piece fits timeline width; `> 1.0` zooms in).
    pub zoom: f32,
    /// Normalized horizontal scroll offset in `0.0..=(1.0 - 1.0/zoom)`.
    pub scroll_norm: f32,
}

impl Default for ArrangementCamera {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            scroll_norm: 0.0,
        }
    }
}

impl ArrangementCamera {
    /// Map a `ScoreTick` to X coordinate in `0..timeline_w`.
    pub fn tick_to_x(self, tick: ScoreTick, total_ticks: f32, timeline_w: f32) -> f32 {
        let norm = tick.0 as f32 / total_ticks.max(1.0);
        (norm - self.scroll_norm) * self.zoom * timeline_w
    }

    /// Map an X coordinate inside `0..timeline_w` back to `ScoreTick`.
    pub fn x_to_tick(self, x: f32, total_ticks: f32, timeline_w: f32) -> ScoreTick {
        let norm = (self.scroll_norm + (x / (self.zoom * timeline_w.max(1.0)))).clamp(0.0, 1.0);
        ScoreTick((norm * total_ticks.max(1.0)).round() as i64)
    }

    pub fn clamp_scroll(&mut self) {
        let max_scroll = (1.0 - 1.0 / self.zoom.max(1.0)).max(0.0);
        self.scroll_norm = self.scroll_norm.clamp(0.0, max_scroll);
    }
}

/// Wrapper around `Option<Waker>` implementing `Debug` so `DeskState` stays `#[derive(Debug)]`.
#[derive(Clone, Default)]
pub struct DeskWaker(pub Option<Waker>);

impl std::fmt::Debug for DeskWaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DeskWaker").field(&self.0.is_some()).finish()
    }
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
    pub lease_epoch: u64,
    pub lease_status: String,
    pub playing: bool,
    pub looping: bool,
    pub loop_span: Option<TickSpan>,
    pub camera: ArrangementCamera,
    pub abx: AbxState,
    pub panels: DeskPanels,
    pub dock_mode: DockMode,
    pub rail_tab: RailTab,
    pub source_tab: SourceTab,
    pub selected_track: usize,
    pub selected_flow_node: Option<NodeId>,
    pub sketch: SketchRoll,
    pub sketch_section_id: String,
    pub keyboard: KeyboardState,
    pub qwerty_armed: bool,
    pub noodle: NoodleBuffer,
    pub notes: Vec<NoteRecord>,
    pub requests: Vec<RequestRecord>,
    pub answers: Vec<AnswerRecord>,
    pub changes: Vec<ChangeCard>,
    pub note_draft: TextEdit,
    pub answer_comment: TextEdit,
    pub source_file_idx: usize,
    pub strips: Vec<StripInfo>,
    pub timeline_clips: Vec<TimelineClip>,
    pub library: LibraryState,
    pub auto_follow: bool,
    pub pending_workspace: Option<CompiledWorkspace>,
    pub live: LiveBindings,
    pub engine: Option<EngineHandle>,
    pub watcher: Option<WorkspaceWatcher>,
    pub waker: DeskWaker,
    pub last_status: String,
    pub last_telemetry_seq: u64,
    pub last_chord_sync: String,
    pub last_section_sync: String,
    pub collab_poll: Every<1000>,
    pub drag_snapshot: Option<(f32, f32)>,
}

impl DeskState {
    /// Fallback default initializer for `AppSpec::new` (live runs inject state via `App::init`).
    pub fn default_init() -> Self {
        Self::load_default_or_path(None, false)
    }

    /// Construct a live session from the embedded/on-disk `examples/centrifuge_band.mz` piece.
    pub fn demo_session(silent: bool) -> Self {
        let ws = compile_embedded_centrifuge();
        Self::from_compiled_workspace(ws, None, None, silent, "Loaded centrifuge_band.mz".into())
    }

    /// Resolve and load either an explicit path (piece file, piece dir, or multi-piece
    /// library dir) or the default target (`desk.toml` `default_library` -> `$MUZ_LIBRARY`
    /// -> CWD piece -> `examples/centrifuge_band.mz` -> embedded fallback).
    pub fn load_default_or_path(path: Option<&Path>, silent: bool) -> Self {
        let cfg = DeskConfig::load();
        let env_lib = env_library_var();
        let cwd = std::env::current_dir().ok();
        Self::load_with_env(path, silent, &cfg, env_lib.as_deref(), cwd.as_deref())
    }

    /// Fully parameterized loader used by `load_default_or_path` and unit tests.
    pub fn load_with_env(
        path: Option<&Path>,
        silent: bool,
        config: &DeskConfig,
        env_library: Option<&str>,
        cwd: Option<&Path>,
    ) -> Self {
        let resolved = resolve_launch_target(path, config, env_library, cwd);
        let (ws, root, status) =
            compile_concrete_target(resolved.compile_target.as_deref(), resolved.status_hint);
        let target_path = resolved.compile_target.clone().or_else(|| {
            let p = PathBuf::from("examples/centrifuge_band.mz");
            p.is_file().then_some(p)
        });
        let mut st = Self::from_compiled_workspace(ws, root.clone(), target_path, silent, status);
        st.primary_library_root = resolved.primary_library_root.clone();
        st.library = LibraryState::scan_with_roots(
            resolved.primary_library_root.as_deref(),
            root.as_deref(),
            config,
            env_library,
            cwd,
        );
        // When explicitly pointed at a multi-piece library directory, open the Library drawer
        // so the user immediately sees their discovered pieces alongside the Listen canvas.
        if resolved.launched_on_library_dir {
            st.library.drawer_open = true;
        }
        if let Some(dir) = &root {
            st.reload_collaboration_from_disk(dir);
        }
        st.sync_live_bindings();
        st
    }

    /// Load a project file or directory (including `.muzdesk/{notes,requests,answers,changes}`).
    pub fn load_project_dir(path: &Path, silent: bool) -> Self {
        Self::load_default_or_path(Some(path), silent)
    }

    /// Hydrate complete `DeskState` dynamically from a real `CompiledWorkspace`.
    pub fn from_compiled_workspace(
        ws: CompiledWorkspace,
        project_root: Option<PathBuf>,
        compile_target_path: Option<PathBuf>,
        silent: bool,
        status: String,
    ) -> Self {
        let topo = ensure_renderable_topology(&ws);
        let initial_tick = first_sounding_tick(&ws);
        let initial_secs = topo.spine.ticks_to_seconds(initial_tick).0;
        let initial_frame = (initial_secs * DEFAULT_SAMPLE_RATE as f64).round().max(0.0) as u64;

        let strips = build_strips_from_topology(&topo);
        let timeline_clips = build_timeline_clips(&ws, &topo);

        // Pick first track that has a real PartScore (preferring gtr_rhythm or non-drum melodic part for sketch roll)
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

        let (sketch, sketch_section_id) =
            build_sketch_for_track(&ws, &topo, selected_track, initial_tick, SketchCoordinateSpace::ChordDegree);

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

        let library = LibraryState::scan(project_root.as_deref());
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

        let st = Self {
            workspace: ws,
            topology: topo,
            project_root,
            compile_target_path,
            primary_library_root: None,
            telemetry,
            viewport: (1680.0, 980.0),
            silent,
            revision: 1,
            lease_epoch: 1,
            lease_status: "local".into(),
            playing: false,
            looping: true,
            loop_span: None,
            camera: ArrangementCamera::default(),
            abx: AbxState {
                active: AbxSide::A,
                hidden_x_is_b: true,
                revealed: false,
                compare_active: false,
                clips_loaded: false,
                label_a: "Live Mix".into(),
                label_b: "Staged / Cand B".into(),
                lufs_a: -14.0,
                lufs_b: -14.0,
            },
            panels: DeskPanels::default(),
            dock_mode: DockMode::ChannelStrips,
            rail_tab: RailTab::Overview,
            source_tab: SourceTab::Source,
            selected_track,
            selected_flow_node: None,
            sketch,
            sketch_section_id,
            keyboard,
            qwerty_armed: false,
            noodle: NoodleBuffer::default(),
            notes: Vec::new(),
            requests: Vec::new(),
            answers: Vec::new(),
            changes: Vec::new(),
            note_draft: TextEdit::new(""),
            answer_comment: TextEdit::new(""),
            source_file_idx: 0,
            strips,
            timeline_clips,
            library,
            auto_follow: true,
            pending_workspace: None,
            live,
            engine: None,
            watcher: None,
            waker: DeskWaker(None),
            last_status: status,
            last_telemetry_seq: 0,
            last_chord_sync: last_chord,
            last_section_sync: last_section,
            collab_poll: Every::default(),
            drag_snapshot: None,
        };
        st.sync_live_bindings();
        st
    }

    /// Start the live audio engine and file watcher (called by Rune `AppSpec::setup` or tests).
    pub fn start_runtime(&mut self, waker: Option<Waker>, fast_null_sink: bool) {
        self.waker = DeskWaker(waker.clone());
        if self.engine.is_none() {
            match EngineHandle::start(
                self.workspace.clone(),
                self.playhead_tick(),
                self.silent,
                fast_null_sink,
                waker.clone(),
            ) {
                Ok(handle) => {
                    handle.send(EngineCmd::SetLooping(self.looping));
                    handle.send(EngineCmd::SetLoop(self.loop_span));
                    let mix = compute_live_mix_overrides(&self.topology, &self.strips);
                    handle.send(EngineCmd::SetAllMix(mix));
                    self.engine = Some(handle);
                }
                Err(e) => {
                    self.last_status = format!("Audio engine error: {e}");
                }
            }
        }
        self.restart_watcher(waker);
    }

    pub fn restart_watcher(&mut self, waker: Option<Waker>) {
        self.watcher = None;
        if let Some(root) = &self.project_root
            && root.is_dir()
        {
            let target = self
                .compile_target_path
                .clone()
                .unwrap_or_else(|| root.clone());
            if let Ok(w) = WorkspaceWatcher::start(root.clone(), target, waker) {
                self.watcher = Some(w);
            }
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(eng) = self.engine.take() {
            eng.shutdown();
        }
        self.watcher = None;
    }

    /// Reload `.muzdesk/{notes,requests,answers,changes}` from disk.
    pub fn reload_collaboration_from_disk(&mut self, repo_root: &Path) {
        let desk_dir = repo_root.join(".muzdesk");
        if !desk_dir.is_dir() {
            return;
        }
        if let Ok(store) = CollaborationStore::open(repo_root)
            && let Ok(rev) = store.revision()
        {
            self.revision = rev;
            self.lease_status = format!("rev {rev}");
        }
        if let Ok(loaded_notes) = load_toml_dir::<NoteRecord>(&desk_dir.join("notes")) {
            self.notes = loaded_notes;
        }
        if let Ok(loaded_reqs) = load_toml_dir::<RequestRecord>(&desk_dir.join("requests")) {
            if let Some(req) = loaded_reqs.first() {
                if let Some(a) = req.candidates.first() {
                    self.abx.label_a = a.label.clone();
                }
                if let Some(b) = req.candidates.get(1) {
                    self.abx.label_b = b.label.clone();
                }
            }
            self.requests = loaded_reqs;
        }
        if let Ok(loaded_ans) = load_toml_dir::<AnswerRecord>(&desk_dir.join("answers")) {
            self.answers = loaded_ans;
        }
        if let Ok(loaded_changes) = load_toml_dir::<ChangeRecord>(&desk_dir.join("changes")) {
            self.changes = loaded_changes
                .into_iter()
                .map(|record| {
                    let lens_grade = classify_change_lens(&record);
                    ChangeCard {
                        target_file: format!(".muzdesk/changes/{}.toml", record.ulid),
                        needs_generalize: lens_grade == LensKind::Opaque,
                        record,
                        lens_grade,
                    }
                })
                .collect();
        }
    }

    /// Open a different `.mz` piece or directory, hot-swapping the live audio engine & UI.
    pub fn open_piece_path(&mut self, path: &Path) {
        let (ws, root, status) = compile_default_or_target(Some(path));
        self.project_root = root.clone();
        self.compile_target_path = Some(path.to_path_buf());
        self.apply_workspace_hot(ws, true, status);
        if let Some(dir) = &root {
            self.reload_collaboration_from_disk(dir);
        } else {
            self.notes.clear();
            self.requests.clear();
            self.answers.clear();
            self.changes.clear();
        }
        self.restart_watcher(self.waker.0.clone());
    }

    /// Hot-swap a newly compiled workspace, preserving playhead position unless `reset_playhead` is true.
    pub fn apply_workspace_hot(
        &mut self,
        ws: CompiledWorkspace,
        reset_playhead: bool,
        status: String,
    ) {
        let topo = ensure_renderable_topology(&ws);
        let prev_tick = if reset_playhead {
            first_sounding_tick(&ws)
        } else {
            self.playhead_tick().min(
                topo.spine
                    .sections
                    .last()
                    .map(|s| s.span.end)
                    .unwrap_or(ScoreTick::ZERO),
            )
        };
        let mut new_strips = build_strips_from_topology(&topo);
        // Preserve mute/solo/gain/pan across hot-reloads by strip ID
        for ns in &mut new_strips {
            if let Some(old) = self.strips.iter().find(|s| s.id == ns.id && s.is_bus == ns.is_bus) {
                ns.mute = old.mute;
                ns.solo = old.solo;
            }
        }
        let new_clips = build_timeline_clips(&ws, &topo);

        self.workspace = ws.clone();
        self.topology = topo;
        self.strips = new_strips;
        self.timeline_clips = new_clips;
        self.selected_track = self
            .selected_track
            .min(self.topology.tracks.len().saturating_sub(1));
        self.live.ensure_strip_count(self.strips.len());
        self.pending_workspace = None;
        self.source_file_idx = 0;

        let secs = self.topology.spine.ticks_to_seconds(prev_tick).0;
        self.telemetry.current_tick = prev_tick.0;
        self.telemetry.current_frame = (secs * self.telemetry.sample_rate.max(DEFAULT_SAMPLE_RATE) as f64)
            .round()
            .max(0.0) as u64;

        self.reseed_sketch_for_selection();
        self.sync_keyboard_to_playhead();

        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::LoadWorkspace(Box::new(ws)));
            if reset_playhead {
                eng.send(EngineCmd::SeekTick(prev_tick));
            }
            let mix = compute_live_mix_overrides(&self.topology, &self.strips);
            eng.send(EngineCmd::SetAllMix(mix));
        }

        self.last_status = status;
        self.sync_live_bindings();
    }

    pub fn apply_pending_workspace(&mut self) {
        if let Some(ws) = self.pending_workspace.take() {
            self.revision = self.revision.saturating_add(1);
            self.apply_workspace_hot(ws, false, format!("Switched to rev {}", self.revision));
        }
    }

    // ---- Transport & Navigation ----

    pub fn play(&mut self) {
        self.playing = true;
        self.telemetry.playing = 1;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::Play);
        }
        self.last_status = format!("Playing {} @ {}", self.topology.piece_name, self.playhead_bar_beat());
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.telemetry.playing = 0;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::Pause);
        }
        self.last_status = format!("Paused @ {}", self.playhead_bar_beat());
    }

    pub fn toggle_play(&mut self) {
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn seek_to_tick(&mut self, tick: ScoreTick) {
        let clamped = ScoreTick(tick.0.clamp(0, self.total_ticks().0));
        let secs = self.topology.spine.ticks_to_seconds(clamped).0;
        self.telemetry.current_tick = clamped.0;
        self.telemetry.current_frame =
            (secs * self.telemetry.sample_rate.max(DEFAULT_SAMPLE_RATE) as f64).round().max(0.0) as u64;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SeekTick(clamped));
        }
        self.sync_keyboard_to_playhead();
        self.sync_live_bindings();
    }

    pub fn seek_to_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.topology.spine.sections.get(sec_idx).cloned() {
            self.seek_to_tick(sec.span.start);
            self.reseed_sketch_for_section(&sec);
            self.last_status = format!("Section {}", sec.id);
        }
    }

    pub fn loop_section(&mut self, sec_idx: usize) {
        if let Some(sec) = self.topology.spine.sections.get(sec_idx).cloned() {
            self.looping = true;
            self.set_loop_span(Some(sec.span));
            self.seek_to_tick(sec.span.start);
            self.reseed_sketch_for_section(&sec);
            self.last_status = format!("Looping {}", sec.id);
        }
    }

    pub fn set_loop_span(&mut self, span: Option<TickSpan>) {
        self.loop_span = span;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SetLoop(span));
            eng.send(EngineCmd::SetLooping(self.looping));
        }
    }

    pub fn toggle_loop(&mut self) {
        self.looping = !self.looping;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SetLooping(self.looping));
        }
        self.last_status = if self.looping { "Loop ON".into() } else { "Loop OFF".into() };
    }

    pub fn jump_home(&mut self) {
        self.seek_to_tick(ScoreTick::ZERO);
        if let Some(sec) = self.topology.spine.sections.first().cloned() {
            self.reseed_sketch_for_section(&sec);
        }
        self.last_status = "Jumped to bar 1".into();
    }

    pub fn jump_section(&mut self, delta: isize) {
        let len = self.topology.spine.sections.len();
        if len == 0 {
            return;
        }
        let cur_idx = self
            .active_section()
            .and_then(|a| self.topology.spine.sections.iter().position(|s| s.id == a.id))
            .unwrap_or(0);
        let next = (cur_idx as isize + delta).clamp(0, len as isize - 1) as usize;
        self.seek_to_section(next);
    }

    pub fn step_bars(&mut self, delta_bars: i64) {
        let bar_ticks = self.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
        let target = ScoreTick((self.playhead_tick().0 + delta_bars * bar_ticks).max(0));
        self.seek_to_tick(target);
    }

    // ---- Camera Zoom & Pan ----

    pub fn zoom_arrangement(&mut self, factor: f32, anchor_ratio: f32) {
        let old_zoom = self.camera.zoom.max(1.0);
        let new_zoom = (old_zoom * factor).clamp(1.0, 12.0);
        let anchor = anchor_ratio.clamp(0.0, 1.0);
        let world_at_anchor = self.camera.scroll_norm + anchor / old_zoom;
        self.camera.zoom = new_zoom;
        self.camera.scroll_norm = world_at_anchor - anchor / new_zoom;
        self.camera.clamp_scroll();
        self.sync_live_bindings();
    }

    pub fn pan_arrangement(&mut self, delta_px: f32, timeline_w: f32) {
        if self.camera.zoom <= 1.0 {
            return;
        }
        let norm_delta = delta_px / (self.camera.zoom * timeline_w.max(1.0));
        self.camera.scroll_norm += norm_delta;
        self.camera.clamp_scroll();
        self.sync_live_bindings();
    }

    pub fn reset_arrangement_zoom(&mut self) {
        self.camera = ArrangementCamera::default();
        self.sync_live_bindings();
    }

    // ---- Track / Sketch Selection ----

    pub fn select_track(&mut self, track_idx: usize) {
        if track_idx < self.topology.tracks.len() && self.selected_track != track_idx {
            self.selected_track = track_idx;
            self.reseed_sketch_for_selection();
            self.sync_keyboard_to_playhead();
        }
    }

    pub fn reseed_sketch_for_selection(&mut self) {
        let tick = self.playhead_tick();
        let space = self.sketch.space;
        let grid = self.sketch.grid;
        let policy = self.sketch.boundary_policy;
        let (mut roll, sec_id) = build_sketch_for_track(&self.workspace, &self.topology, self.selected_track, tick, space);
        roll.grid = grid;
        roll.boundary_policy = policy;
        self.sketch = roll;
        self.sketch_section_id = sec_id;
    }

    pub fn reseed_sketch_for_section(&mut self, sec: &SectionSpine) {
        let space = self.sketch.space;
        let grid = self.sketch.grid;
        let policy = self.sketch.boundary_policy;
        let (mut roll, sec_id) = build_sketch_for_track(&self.workspace, &self.topology, self.selected_track, sec.span.start, space);
        roll.grid = grid;
        roll.boundary_policy = policy;
        self.sketch = roll;
        self.sketch_section_id = sec_id;
    }

    pub fn sync_keyboard_to_playhead(&mut self) {
        let part_id = self
            .topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.part_id.as_deref())
            .unwrap_or("lead");
        let tick = self.playhead_tick();
        self.keyboard.sync_from_spine(&self.topology.spine, part_id, tick);
        self.last_chord_sync = self.active_chord_label();
        self.last_section_sync = self
            .active_section()
            .map(|s| s.id.clone())
            .unwrap_or_default();
    }

    // ---- Live Mixer, Params & Staging ----

    pub fn push_live_mix(&self) {
        if let Some(eng) = &self.engine {
            let mix = compute_live_mix_overrides(&self.topology, &self.strips);
            eng.send(EngineCmd::SetAllMix(mix));
        }
    }

    pub fn toggle_mute(&mut self, strip_idx: usize) {
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.mute = !st.mute;
            let mute = st.mute;
            let id = st.id.clone();
            if !st.is_bus
                && let Some(tr) = self.topology.tracks.iter_mut().find(|t| t.track_id == id)
            {
                tr.mute = mute;
            }
            self.push_live_mix();
            self.last_status = format!("{id} {}", if mute { "muted" } else { "unmuted" });
        }
    }

    pub fn toggle_solo(&mut self, strip_idx: usize) {
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.solo = !st.solo;
            let solo = st.solo;
            let id = st.id.clone();
            if !st.is_bus
                && let Some(tr) = self.topology.tracks.iter_mut().find(|t| t.track_id == id)
            {
                tr.solo = solo;
            }
            self.push_live_mix();
            self.last_status = format!("{id} {}", if solo { "soloed" } else { "unsoloed" });
        }
    }

    pub fn set_strip_gain_db(&mut self, strip_idx: usize, gain_db: f32) {
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.gain_db = gain_db.clamp(-60.0, 6.0);
            self.push_live_mix();
        }
    }

    pub fn set_strip_pan(&mut self, strip_idx: usize, pan: f32) {
        if let Some(st) = self.strips.get_mut(strip_idx) {
            st.pan = pan.clamp(-1.0, 1.0);
            self.push_live_mix();
        }
    }

    /// Update a live `DeviceSpec.params` control and optionally coalesce/stage a `ParamOverrideOp`.
    pub fn set_strip_param_norm(
        &mut self,
        strip_idx: usize,
        param_slot: usize,
        norm: f32,
        stage_change: bool,
    ) {
        let Some(strip) = self.strips.get_mut(strip_idx) else {
            return;
        };
        let Some(p) = strip.params.get_mut(param_slot) else {
            return;
        };
        let clamped = norm.clamp(0.0, 1.0);
        let value = norm_to_param(clamped, p.scale);
        p.normalized = clamped;
        p.value = value;
        p.formatted = format_param_value(value, p.scale);

        let node_id = p.node_id;
        let node_path = p.node_path.clone();
        let param_idx = p.param_idx;
        let param_id = p.param_id.clone();
        let from_value = p.default_value;
        let formatted = p.formatted.clone();

        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SetDeviceParam {
                node_id,
                param: param_idx,
                value,
            });
        }

        if stage_change {
            self.stage_or_coalesce_param_override(
                node_path,
                param_idx,
                param_id,
                from_value,
                value,
                formatted,
            );
        }
    }

    /// Coalesce or create a staged `ParamOverrideOp` (`LensKind::Iso`) and persist to
    /// `.muzdesk/changes/<ulid>.toml` when a project directory is open.
    pub fn stage_or_coalesce_param_override(
        &mut self,
        node_path: String,
        param: ParamIdx,
        param_id: String,
        from_value: f32,
        to_value: f32,
        formatted_to: String,
    ) {
        let summary = format!("{node_path}.{param_id} -> {formatted_to}");
        let op = ParamOverrideOp {
            node_path: node_path.clone(),
            param,
            param_id: param_id.clone(),
            from_value,
            to_value,
        };

        // Coalesce existing in-memory card targeting the same (node_path, param_id)
        let existing_idx = self.changes.iter().position(|c| {
            c.record.mutations.len() == 1
                && matches!(
                    &c.record.mutations[0],
                    ChangeMutation::Param(p) if p.node_path == node_path && p.param_id == param_id
                )
        });

        let digest = self
            .project_root
            .as_deref()
            .and_then(|r| compute_mz_tree_digest(r).ok())
            .unwrap_or_else(|| "sha256:embedded".into());
        let ulid = generate_ulid();
        let record = ChangeRecord {
            ulid: ulid.clone(),
            base_revision: self.revision,
            base_tree_digest: digest,
            summary: summary.clone(),
            mutations: vec![ChangeMutation::Param(op)],
        };

        if let Some(root) = &self.project_root
            && let Ok(store) = CollaborationStore::open(root)
        {
            let _ = store.stage_change(&record);
        }

        let card = ChangeCard {
            lens_grade: LensKind::Iso,
            target_file: format!(".muzdesk/changes/{ulid}.toml"),
            needs_generalize: false,
            record,
        };

        if let Some(idx) = existing_idx {
            self.changes[idx] = card;
        } else {
            self.changes.push(card);
        }
        self.last_status = format!("Staged Iso override: {summary}");
    }

    /// Stage the active `SketchRoll` as a `ScoreOverrideOp` (`LensKind::Proj`) into `.muzdesk/changes/`.
    pub fn stage_sketch_override(&mut self) -> Result<String, String> {
        let digest = self
            .project_root
            .as_deref()
            .and_then(|r| compute_mz_tree_digest(r).ok())
            .unwrap_or_else(|| "sha256:embedded".into());
        let ulid = generate_ulid();
        let summary = format!(
            "{} / {} ({} notes)",
            self.sketch.occurrence.0.join("."),
            self.sketch.part_id,
            self.sketch.notes.len()
        );
        let record = self
            .sketch
            .to_change_record(&ulid, self.revision, digest, summary.clone())
            .map_err(|e| {
                self.last_status = format!("Cannot stage override: {e}");
                e.to_string()
            })?;

        if let Some(root) = &self.project_root
            && let Ok(store) = CollaborationStore::open(root)
            && let Err(e) = store.stage_change(&record)
        {
            self.last_status = format!("Stage failed: {e}");
            return Err(e.to_string());
        }

        self.changes.push(ChangeCard {
            lens_grade: LensKind::Proj,
            target_file: format!(".muzdesk/changes/{ulid}.toml"),
            needs_generalize: false,
            record,
        });
        self.last_status = format!("Staged Proj score override: {summary}");
        Ok(ulid)
    }

    /// Apply a staged change card cleanly via CAS (`CollaborationStore::apply_staged_change`)
    /// or in-memory workspace CST splice when running on an embedded piece.
    pub fn apply_change_card(&mut self, card_idx: usize) -> Result<u64, String> {
        let Some(card) = self.changes.get(card_idx).cloned() else {
            return Err("change card not found".into());
        };

        if let Some(root) = self.project_root.clone()
            && let Ok(store) = CollaborationStore::open(&root)
        {
            match store.apply_staged_change(&card.record.ulid, 1, None) {
                Ok(new_rev) => {
                    self.revision = new_rev;
                    self.changes.remove(card_idx);
                    let target = self
                        .compile_target_path
                        .clone()
                        .unwrap_or_else(|| root.clone());
                    if let Ok(ws) = muz_score::compile_target(&target) {
                        self.apply_workspace_hot(
                            ws,
                            false,
                            format!("Applied {} (CAS rev {new_rev})", card.record.summary),
                        );
                    } else {
                        self.last_status = format!("Applied {} (rev {new_rev})", card.record.summary);
                    }
                    return Ok(new_rev);
                }
                Err(e) => {
                    self.last_status = format!("Apply (CAS) failed: {e}");
                    return Err(e.to_string());
                }
            }
        }

        // In-memory embedded fallback: apply directly to workspace sources and recompile!
        let mut ws_clone = self.workspace.clone();
        match apply_change_to_workspace(&mut ws_clone, &card.record) {
            Ok(_) => {
                if let Some((path, src)) = ws_clone.sources.iter().next()
                    && let Ok(recompiled) =
                        muz_score::compile_source_str(&path.to_string_lossy(), src)
                {
                    self.revision += 1;
                    self.changes.remove(card_idx);
                    self.apply_workspace_hot(
                        recompiled,
                        false,
                        format!("Applied {} in-memory (rev {})", card.record.summary, self.revision),
                    );
                    Ok(self.revision)
                } else {
                    self.last_status = "Recompile after apply failed".into();
                    Err("recompile after apply failed".into())
                }
            }
            Err(e) => {
                self.last_status = format!("Apply failed: {e:?}");
                Err(format!("{e:?}"))
            }
        }
    }

    pub fn rebase_all_changes(&mut self) {
        let Some(root) = self.project_root.clone() else {
            self.last_status = "No workspace directory for rebase".into();
            return;
        };
        let Ok(store) = CollaborationStore::open(&root) else {
            self.last_status = "Failed to open .muzdesk store".into();
            return;
        };
        let Ok(digest) = compute_mz_tree_digest(&root) else {
            return;
        };
        match store.rebase_changes(&digest) {
            Ok((rebased, conflicts)) => {
                self.reload_collaboration_from_disk(&root);
                self.last_status = format!(
                    "Rebased {} change(s), {} conflict(s)",
                    rebased.len(),
                    conflicts.len()
                );
            }
            Err(e) => {
                self.last_status = format!("Rebase failed: {e}");
            }
        }
    }

    pub fn revert_change_card(&mut self, card_idx: usize) {
        if card_idx >= self.changes.len() {
            return;
        }
        let card = self.changes.remove(card_idx);
        for m in &card.record.mutations {
            if let ChangeMutation::Param(op) = m {
                for strip in &mut self.strips {
                    for p in &mut strip.params {
                        if p.node_path == op.node_path && p.param_id == op.param_id {
                            p.value = op.from_value;
                            p.normalized = param_to_norm(op.from_value, p.scale);
                            p.formatted = format_param_value(op.from_value, p.scale);
                            if let Some(eng) = &self.engine {
                                eng.send(EngineCmd::SetDeviceParam {
                                    node_id: p.node_id,
                                    param: p.param_idx,
                                    value: op.from_value,
                                });
                            }
                        }
                    }
                }
            }
        }
        self.last_status = format!("Reverted {}", card.record.summary);
    }

    // ---- Collaboration Notes & Request Answers ----

    pub fn save_note(&mut self) {
        let body = self.note_draft.text.trim().to_owned();
        if body.is_empty() {
            return;
        }
        let ulid = generate_ulid();
        let section = self.active_section().map(|s| s.id.clone());
        let part_id = self
            .topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.part_id.clone());
        let record = NoteRecord {
            ulid: ulid.clone(),
            base_revision: self.revision,
            section,
            span: Some(self.sketch.span),
            part_id,
            body,
            attached_changes: self.changes.iter().map(|c| c.record.ulid.clone()).collect(),
        };
        if let Some(root) = &self.project_root
            && let Ok(store) = CollaborationStore::open(root)
        {
            let _ = store.write_note(&record);
        }
        self.notes.insert(0, record);
        self.note_draft = TextEdit::new("");
        self.last_status = format!("Saved note {ulid}");
    }

    pub fn submit_request_answer(&mut self, req_idx: usize, candidate_id: &str) {
        let Some(req) = self.requests.get(req_idx).cloned() else {
            return;
        };
        let comment = {
            let trimmed = self.answer_comment.text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        let ulid = generate_ulid();
        let answer = AnswerRecord {
            ulid: ulid.clone(),
            request_ulid: req.ulid,
            chosen_candidate_id: Some(candidate_id.to_owned()),
            comment,
        };
        if let Some(root) = &self.project_root
            && let Ok(store) = CollaborationStore::open(root)
        {
            let _ = store.write_answer(&answer);
        }
        self.answers.push(answer);
        self.answer_comment = TextEdit::new("");
        self.last_status = format!("Answered request -> {candidate_id}");
    }

    // ---- A/B/X Live & File Bounce Comparison ----

    pub fn load_abx_for_request(&mut self, req_idx: usize) {
        let Some(req) = self.requests.get(req_idx).cloned() else {
            return;
        };
        let mut clips = Vec::new();
        let base_dir = self.project_root.clone().unwrap_or_else(|| PathBuf::from("."));
        for cand in &req.candidates {
            if let Some(rel) = &cand.audio_path {
                let p = base_dir.join(rel);
                if p.is_file()
                    && let Ok(clip) = BounceClip::load_file(&cand.label, &p)
                {
                    clips.push(clip);
                }
            }
        }
        if clips.len() >= 2 {
            self.install_abx_clips(clips, self.topology.spine.ticks_to_seconds(self.sketch.span.start).0);
        } else {
            self.prepare_live_vs_staged_abx();
        }
    }

    /// Render an in-process A/B pair comparing the current workspace against staged changes
    /// (or a subtle +2dB crunch variation when no changes are staged) on the active section.
    pub fn prepare_live_vs_staged_abx(&mut self) {
        let span = self.sketch.span;
        let Ok(clip_a) = render_workspace_span_clip("Live A", &self.workspace, span, DEFAULT_SAMPLE_RATE) else {
            return;
        };
        let mut ws_b = self.workspace.clone();
        for card in &self.changes {
            let _ = apply_change_to_workspace(&mut ws_b, &card.record);
        }
        let clip_b = if let Some((p, src)) = ws_b.sources.iter().next()
            && let Ok(recompiled) = muz_score::compile_source_str(&p.to_string_lossy(), src)
            && let Ok(cb) = render_workspace_span_clip("Staged B", &recompiled, span, DEFAULT_SAMPLE_RATE)
        {
            cb
        } else {
            clip_a.clone()
        };
        let offset = self.topology.spine.ticks_to_seconds(span.start).0;
        self.install_abx_clips(vec![clip_a, clip_b], offset);
    }

    pub fn install_abx_clips(&mut self, clips: Vec<BounceClip>, offset_secs: f64) {
        if let Some(a) = clips.first() {
            self.abx.label_a = a.label.clone();
            if let Some(lufs) = a.integrated_lufs {
                self.abx.lufs_a = lufs as f32;
            }
        }
        if let Some(b) = clips.get(1) {
            self.abx.label_b = b.label.clone();
            if let Some(lufs) = b.integrated_lufs {
                self.abx.lufs_b = lufs as f32;
            }
        }
        self.abx.clips_loaded = clips.len() >= 2;
        self.abx.compare_active = self.abx.clips_loaded;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::LoadAbxClips {
                clips,
                offset_secs,
                enabled: self.abx.compare_active,
            });
            eng.send(EngineCmd::SwitchAbx(self.abx.active));
        }
        self.last_status = format!(
            "A/B/X loaded ({:.1} / {:.1} LUFS)",
            self.abx.lufs_a, self.abx.lufs_b
        );
    }

    pub fn switch_abx(&mut self, side: AbxSide) {
        self.abx.active = side;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SwitchAbx(side));
        }
        self.last_status = format!("Auditioning {} ({:.1} LUFS)", side.label(), self.abx.active_lufs());
    }

    pub fn toggle_abx_compare(&mut self) {
        if !self.abx.clips_loaded {
            if !self.requests.is_empty() {
                self.load_abx_for_request(0);
            } else {
                self.prepare_live_vs_staged_abx();
            }
            return;
        }
        self.abx.compare_active = !self.abx.compare_active;
        if let Some(eng) = &self.engine {
            eng.send(EngineCmd::SetAbxCompareActive(self.abx.compare_active));
        }
        self.last_status = if self.abx.compare_active {
            "A/B/X bounce comparison ON".into()
        } else {
            "Live synth playback ON".into()
        };
    }

    pub fn toggle_abx_reveal(&mut self) {
        self.abx.revealed = !self.abx.revealed;
    }

    // ---- Live Keyboard & Sketch Audition ----

    pub fn selected_instrument_node(&self) -> Option<NodeId> {
        self.topology
            .tracks
            .get(self.selected_track)
            .and_then(|t| t.instrument_node)
            .or_else(|| {
                self.topology
                    .tracks
                    .first()
                    .and_then(|t| t.instrument_node)
            })
    }

    pub fn handle_kb_event(&mut self, ev: KeyboardEvent) {
        let tick = self.playhead_tick();
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle
                .handle_kb_event(self.engine.as_ref(), nid, ev, tick);
        }
        self.last_status = format!("KB -> {:?} (track {})", ev, self.selected_track_name());
    }

    pub fn audition_sketch_pitch(&mut self, midi: f64, velocity: f32) {
        let tick = self.playhead_tick();
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle
                .audition_preview(self.engine.as_ref(), nid, midi, velocity, tick);
        }
    }

    pub fn release_sketch_pitch(&mut self, midi: f64) {
        if let Some(nid) = self.selected_instrument_node() {
            self.noodle.release_preview(self.engine.as_ref(), nid, midi);
        }
    }

    pub fn capture_noodle_into_sketch(&mut self) {
        let added = self.noodle.capture_into_sketch(&mut self.sketch);
        if added > 0 {
            self.last_status = format!("Captured {added} noodled note(s) into sketch");
        } else {
            self.last_status = "No captured notes yet — play muz-kb first".into();
        }
    }

    pub fn panic_audition(&mut self) {
        let _ = self.keyboard.release_all();
        self.noodle.panic(self.engine.as_ref());
    }

    // ---- Sketch Controls ----

    pub fn switch_sketch_space(&mut self, space: SketchCoordinateSpace) {
        if self.sketch.switch_space(space).is_ok() {
            self.last_status = format!("Sketch coordinate space -> {space:?}");
        }
    }

    pub fn cycle_sketch_grid(&mut self) {
        let cur = GridDivision::ALL
            .iter()
            .position(|&g| g == self.sketch.grid)
            .unwrap_or(4);
        self.sketch.grid = GridDivision::ALL[(cur + 1) % GridDivision::ALL.len()];
        self.last_status = format!("Snap grid -> {}", self.sketch.grid.label());
    }

    pub fn toggle_boundary_policy(&mut self) {
        self.sketch.boundary_policy = match self.sketch.boundary_policy {
            BoundaryPolicy::ForbidCrossingSustains => BoundaryPolicy::ClipIncomingSustainsAtStart,
            BoundaryPolicy::ClipIncomingSustainsAtStart => BoundaryPolicy::ForbidCrossingSustains,
        };
        self.last_status = format!("Boundary policy -> {:?}", self.sketch.boundary_policy);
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

    pub fn playhead_seconds(&self) -> Seconds {
        self.topology.spine.ticks_to_seconds(self.playhead_tick())
    }

    pub fn playhead_bar_beat(&self) -> String {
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

    pub fn active_section(&self) -> Option<&SectionSpine> {
        let tick = self.playhead_tick();
        self.topology
            .spine
            .sections
            .iter()
            .find(|s| tick >= s.span.start && tick < s.span.end)
            .or_else(|| self.topology.spine.sections.first())
    }

    pub fn active_meter(&self) -> Meter {
        self.active_section()
            .map(|s| s.meter)
            .unwrap_or(Meter { beats: 4, unit: 4 })
    }

    pub fn active_tempo_label(&self) -> String {
        match self.active_section().map(|s| &s.tempo) {
            Some(TempoCurve::ConstantBpm(bpm)) => format!("{bpm:.1} BPM"),
            Some(TempoCurve::LinearRamp { start_bpm, end_bpm }) => {
                format!("{start_bpm:.0}->{end_bpm:.0} BPM")
            }
            Some(TempoCurve::PiecewisePoints(pts)) => {
                let first = pts.first().map(|p| p.1).unwrap_or(120.0);
                let last = pts.last().map(|p| p.1).unwrap_or(first);
                if (first - last).abs() < 0.05 {
                    format!("{first:.1} BPM")
                } else {
                    format!("{first:.0}~{last:.0} BPM")
                }
            }
            None => "120.0 BPM".into(),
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
            .unwrap_or_else(|| "-".into())
    }

    /// Return to pure Listen-first view (collapse all studio drawers and disarm QWERTY).
    pub fn enter_listen_mode(&mut self) {
        self.panels.close_all();
        self.selected_flow_node = None;
        if self.qwerty_armed {
            self.qwerty_armed = false;
            self.panic_audition();
        }
        self.last_status = "Listen mode".into();
        self.sync_live_bindings();
    }

    pub fn toggle_mix(&mut self) {
        self.panels.mix = !self.panels.mix;
        if !self.panels.mix {
            self.selected_flow_node = None;
        }
        self.last_status = if self.panels.mix {
            "Mix & Signal Flow opened".into()
        } else {
            "Mix closed".into()
        };
        self.sync_live_bindings();
    }

    pub fn toggle_sketch(&mut self) {
        self.panels.sketch = !self.panels.sketch;
        self.last_status = if self.panels.sketch {
            "Sketch Roll opened".into()
        } else {
            "Sketch Roll closed".into()
        };
        self.sync_live_bindings();
    }

    pub fn toggle_keys(&mut self) {
        self.panels.keys = !self.panels.keys;
        self.qwerty_armed = self.panels.keys;
        if !self.panels.keys {
            self.panic_audition();
        }
        self.last_status = if self.panels.keys {
            "Keys dock opened (QWERTY armed)".into()
        } else {
            "Keys dock closed".into()
        };
        self.sync_live_bindings();
    }

    pub fn toggle_source(&mut self) {
        if self.panels.source {
            self.panels.source = false;
            self.last_status = "Source viewer closed".into();
        } else {
            self.panels.source = true;
            self.panels.review = false;
            self.last_status = "Source & CST viewer opened".into();
        }
        self.sync_live_bindings();
    }

    pub fn toggle_review(&mut self) {
        if self.panels.review {
            self.panels.review = false;
            self.last_status = "Notes & Review closed".into();
        } else {
            self.panels.review = true;
            self.panels.source = false;
            if self.rail_tab == RailTab::Source {
                self.rail_tab = RailTab::Overview;
            }
            self.last_status = "Notes & Review opened".into();
        }
        self.sync_live_bindings();
    }

    pub fn toggle_library_drawer(&mut self) {
        self.library.drawer_open = !self.library.drawer_open;
        self.sync_live_bindings();
    }

    pub fn refresh_library(&mut self) {
        let was_open = self.library.drawer_open;
        self.library = LibraryState::scan_for_launch(
            self.primary_library_root.as_deref(),
            self.project_root.as_deref(),
        );
        self.library.drawer_open = was_open;
        self.last_status = format!("Library refreshed ({} pieces)", self.library.entries.len());
    }

    pub fn open_requests_count(&self) -> usize {
        self.requests
            .iter()
            .filter(|r| !self.answers.iter().any(|a| a.request_ulid == r.ulid))
            .count()
    }

    pub fn review_badge_count(&self) -> usize {
        self.open_requests_count() + self.changes.len() + self.notes.len()
    }

    pub fn has_pending_review_action(&self) -> bool {
        self.open_requests_count() > 0 || !self.changes.is_empty()
    }

    pub fn layout(&self) -> DeskLayout {
        DeskLayout::compute(self.viewport, self.library.drawer_open, self.panels)
    }

    /// Compute arrangement timeline & sketch grid widths matching `view.rs` layout math
    /// so `Live` playhead offsets stay pixel-accurate during 60fps updates.
    pub fn layout_metrics(&self) -> (f32, f32, f32, f32) {
        let l = self.layout();
        (l.timeline_w, l.sketch_grid_w, l.lane_meter_w, l.fader_h)
    }

    pub fn sync_live_bindings(&self) {
        let l = self.layout();
        let total = self.total_ticks().0.max(1) as f32;
        let arr_x = self
            .camera
            .tick_to_x(self.playhead_tick(), total, l.timeline_w)
            .clamp(-10.0, l.timeline_w + 10.0);
        let ph = self.playhead_tick().0;
        let sketch_x = if ph >= self.sketch.span.start.0 && ph <= self.sketch.span.end.0 {
            let span_t = (self.sketch.span.end.0 - self.sketch.span.start.0).max(1) as f32;
            Some(((ph - self.sketch.span.start.0) as f32 / span_t) * l.sketch_grid_w)
        } else {
            None
        };
        let bb = self.playhead_bar_beat();
        let secs = self.playhead_seconds().0;
        self.live.sync_from_telemetry(
            &self.telemetry,
            &bb,
            secs,
            arr_x,
            sketch_x,
            l.lane_meter_w,
            l.fader_h,
            l.top_master_w,
        );
    }
}

/// Rune `AppSpec::setup` hook: spawns the live audio engine and file watcher with `waker`.
pub fn setup(s: &mut DeskState, waker: Waker) {
    s.start_runtime(Some(waker), false);
}

/// Rune `AppSpec::poll` hook: runs at 60fps when active, pushing telemetry into `Live` bindings
/// without rebuilding the tree unless a structural change occurs.
pub fn poll(s: &mut DeskState, t_sec: f64, tx: &mut Tx) -> bool {
    let mut structural_change = false;

    // 1. Drain file watcher events
    let watch_events = s
        .watcher
        .as_ref()
        .map(WorkspaceWatcher::drain)
        .unwrap_or_default();
    for ev in watch_events {
        match ev {
            WatchEvent::Compiled(ws) => {
                if s.auto_follow {
                    s.revision = s.revision.saturating_add(1);
                    s.apply_workspace_hot(*ws, false, format!("Auto-followed rev {}", s.revision));
                } else {
                    s.pending_workspace = Some(*ws);
                    s.last_status = "New revision ready · click Switch".into();
                }
                structural_change = true;
            }
            WatchEvent::CompileError(err) => {
                s.last_status = format!("Watch compile error: {err}");
                structural_change = true;
            }
            WatchEvent::CollabChanged => {
                if let Some(root) = s.project_root.clone() {
                    s.reload_collaboration_from_disk(&root);
                    structural_change = true;
                }
            }
        }
    }

    // 2. Periodic 1s `.muzdesk/` rescan
    if s.collab_poll.due(t_sec)
        && let Some(root) = s.project_root.clone()
    {
        let prev_counts = (s.notes.len(), s.requests.len(), s.answers.len(), s.changes.len());
        s.reload_collaboration_from_disk(&root);
        let new_counts = (s.notes.len(), s.requests.len(), s.answers.len(), s.changes.len());
        if new_counts != prev_counts {
            structural_change = true;
        }
    }

    // 3. Poll live engine telemetry
    if let Some(eng) = s.engine.clone() {
        if let Some(err) = eng.take_error() {
            s.last_status = err;
            structural_change = true;
        }
        let seq = eng.telemetry_seq();
        if seq != s.last_telemetry_seq {
            s.last_telemetry_seq = seq;
            let snap = eng.telemetry();
            let was_playing = s.playing;
            s.telemetry = snap;
            s.playing = snap.playing != 0;
            if s.playing != was_playing {
                structural_change = true;
            }
            // Update 60fps Live playhead & meter bars without forcing tree rebuild
            s.sync_live_bindings();

            // Rebuild only when section or active chord changes (to sync muz-kb & section badge)
            let cur_chord = s.active_chord_label();
            let cur_sec = s
                .active_section()
                .map(|sec| sec.id.clone())
                .unwrap_or_default();
            if cur_chord != s.last_chord_sync || cur_sec != s.last_section_sync {
                s.sync_keyboard_to_playhead();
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
// Helpers: Dynamic Strip, Clip, and Sketch Hydration from CompiledWorkspace
// ============================================================================

fn build_strips_from_topology(topo: &SessionTopology) -> Vec<StripInfo> {
    let mut strips = Vec::new();

    for (ti, tr) in topo.tracks.iter().enumerate() {
        let mut params = Vec::new();
        let mut device_label = String::new();
        let mut horizon = RenderHorizon::ExactCheckpoint {
            prefix_digest: 0,
            max_interval_frames: 48_000,
        };

        // Collect instrument + insert device params
        let mut node_ids = Vec::new();
        if let Some(inst) = tr.instrument_node {
            node_ids.push(inst);
        }
        node_ids.extend(tr.insert_nodes.iter().copied());

        for nid in &node_ids {
            if let Some(dev) = topo.devices.iter().find(|d| d.node_id == *nid) {
                if device_label.is_empty() {
                    device_label = dev.spec.type_id.clone();
                }
                if !dev.spec.supports_exact_checkpoint {
                    horizon = RenderHorizon::OpaqueCachedStem { input_digest: nid.0 as u64 };
                } else if dev.spec.type_id == "fx.gain" {
                    horizon = RenderHorizon::ExactFiniteHistory { frames: 0 };
                }
                for pspec in &dev.spec.params {
                    // Prioritize explicitly set params or useful sonic controls (skip internal waveform/mode when crowded)
                    let val = dev
                        .param_values
                        .iter()
                        .find(|(idx, _)| *idx == pspec.index)
                        .map(|(_, v)| *v)
                        .unwrap_or(pspec.default_value);
                    params.push(StripParamReadout {
                        node_id: dev.node_id,
                        node_path: dev.path.clone(),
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

        // Prefer explicitly configured params first, then useful audible params (cutoff, drive, gain, thresh)
        params.sort_by_key(|p| {
            let priority = match p.param_id.as_str() {
                "gain" | "drive" | "cutoff" | "cutoff_hz" | "threshold_db" | "thresh" | "tone_hz" | "room" => 0,
                "gain_db" | "ratio" | "mix" | "resonance" => 1,
                _ => 2,
            };
            (priority, p.param_idx.0)
        });

        let out_node = tr.insert_nodes.last().copied().or(tr.instrument_node).unwrap_or(NodeId(0));
        strips.push(StripInfo {
            id: tr.track_id.clone(),
            node_id: out_node,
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
            mute: tr.mute,
            solo: tr.solo,
            telemetry_index: Some(ti),
            params,
        });
    }

    let mut bus_tel_idx = topo.tracks.len();
    for bus in &topo.buses {
        let is_master = bus.bus_id == "master";
        let out_node = bus.insert_nodes.last().copied().unwrap_or(bus.node_id);
        let mut params = Vec::new();
        let mut dev_label = String::new();
        for &nid in bus.insert_nodes.iter().chain(std::iter::once(&bus.node_id)) {
            if let Some(dev) = topo.devices.iter().find(|d| d.node_id == nid) {
                if dev_label.is_empty() {
                    dev_label = dev.spec.type_id.clone();
                }
                for pspec in &dev.spec.params {
                    let val = dev
                        .param_values
                        .iter()
                        .find(|(idx, _)| *idx == pspec.index)
                        .map(|(_, v)| *v)
                        .unwrap_or(pspec.default_value);
                    params.push(StripParamReadout {
                        node_id: dev.node_id,
                        node_path: dev.path.clone(),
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
            pan: 0.0,
            mute: false,
            solo: false,
            telemetry_index: tel_idx,
            params,
        });
    }

    strips
}

fn build_timeline_clips(ws: &CompiledWorkspace, topo: &SessionTopology) -> Vec<TimelineClip> {
    let mut clips = Vec::new();
    for (ti, tr) in topo.tracks.iter().enumerate() {
        let Some(part_id) = tr.part_id.as_deref() else {
            continue;
        };
        let Some(part) = ws.parts.get(part_id) else {
            continue;
        };
        for ev in &part.events {
            let ScoreEvent::Voicing {
                at, dur, tones, ..
            } = ev;
            if tones.is_empty() {
                continue;
            }
            let mut sum_midi = 0.0_f64;
            let mut max_vel = 0.0_f32;
            let mut count = 0usize;
            for tone in tones {
                if let Ok(midi) = resolve_pitch(&tone.pitch, part_id, *at, &topo.spine) {
                    sum_midi += midi;
                    count += 1;
                }
                max_vel = max_vel.max(tone.velocity);
            }
            let avg_midi = if count > 0 {
                sum_midi / count as f64
            } else {
                60.0
            };
            let pitch_norm = ((avg_midi - 36.0) / 48.0).clamp(0.05, 0.95) as f32;
            clips.push(TimelineClip {
                track_index: ti,
                start: *at,
                dur: *dur,
                pitch_norm,
                velocity: max_vel.clamp(0.2, 1.0),
            });
        }
    }
    clips
}

fn build_sketch_for_track(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    track_idx: usize,
    focus_tick: ScoreTick,
    space: SketchCoordinateSpace,
) -> (SketchRoll, String) {
    let part_id = topo
        .tracks
        .get(track_idx)
        .and_then(|t| t.part_id.clone())
        .or_else(|| ws.parts.keys().next().cloned())
        .unwrap_or_else(|| "part".into());

    // Find section containing focus_tick, or if the selected part has no events there,
    // find the first section where this part actually plays!
    let mut sec = topo
        .spine
        .sections
        .iter()
        .find(|s| focus_tick >= s.span.start && focus_tick < s.span.end)
        .or_else(|| topo.spine.sections.first())
        .cloned();

    if let Some(part) = ws.parts.get(&part_id)
        && let Some(cur_sec) = &sec
    {
        let has_in_cur = part.events.iter().any(|ev| {
            let ScoreEvent::Voicing { at, .. } = ev;
            *at >= cur_sec.span.start && *at < cur_sec.span.end
        });
        if !has_in_cur {
            if let Some(first_ev) = part.events.first() {
                let ScoreEvent::Voicing { at, .. } = first_ev;
                if let Some(matching) = topo
                    .spine
                    .sections
                    .iter()
                    .find(|s| *at >= s.span.start && *at < s.span.end)
                {
                    sec = Some(matching.clone());
                }
            }
        }
    }

    let (sec_id, span) = if let Some(s) = sec {
        // Show up to 2 bars (or full section if <= 2 bars) for crisp sketch roll editing
        let two_bars = s.meter.bar_ticks().0 * 2;
        let window_end = ScoreTick((s.span.start.0 + two_bars).min(s.span.end.0));
        (
            s.id,
            TickSpan {
                start: s.span.start,
                end: window_end.max(ScoreTick(s.span.start.0 + CANONICAL_PPQ * 4)),
            },
        )
    } else {
        (
            "section#1".into(),
            TickSpan {
                start: ScoreTick::ZERO,
                end: ScoreTick(CANONICAL_PPQ * 8),
            },
        )
    };

    let mut roll = if let Some(part) = ws.parts.get(&part_id) {
        SketchRoll::from_part_score(
            part,
            OccurrencePath(vec![sec_id.clone()]),
            span,
            topo.spine.clone(),
            space,
        )
    } else {
        SketchRoll::new(
            part_id,
            OccurrencePath(vec![sec_id.clone()]),
            span,
            topo.spine.clone(),
            space,
        )
    };
    roll.grid = GridDivision::Sixteenth;
    roll.boundary_policy = BoundaryPolicy::ClipIncomingSustainsAtStart;
    if let Some(first) = roll.notes.first_mut() {
        first.selected = true;
    }
    (roll, sec_id)
}

fn load_toml_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> anyhow::Result<Vec<T>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries {
        let raw = std::fs::read_to_string(&path)?;
        if let Ok(rec) = toml::from_str::<T>(&raw) {
            out.push(rec);
        }
    }
    Ok(out)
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
