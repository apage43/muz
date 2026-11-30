//! Studio session state for `mz desk`: `SessionTopology`, `FormSpine`,
//! `ShmTelemetrySnapshot`, `SketchRoll`, `KeyboardState`, A/B/X blind listening,
//! `.muzdesk/{notes,requests,answers,changes}` records, and `DeviceSpec` mixer strips.

use muz_kb::KeyboardState;
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp, RequestCandidate,
    RequestRecord, ScoreOverrideMode, ScoreOverrideOp, ShmTelemetrySnapshot, SketchCoordinateSpace,
    SketchNoteAtom,
};
use muz_sketch::{GridDivision, IncomingSustain, SketchRoll};
use muz_types::{
    AudioEdge, BoundaryPolicy, BusBinding, CANONICAL_PPQ, ChordSpec, DefId, DeviceCategory,
    DeviceInstanceSpec, DeviceSpec, FormSpine, KeyMode, KeySignature, LensKind, Meter, NodeId,
    OccurrencePath, ParamIdx, ParamScale, ParamSpec, PitchClass, RenderHorizon, ScoreTick, Seconds,
    SectionSpine, SessionTopology, TempoCurve, TickSpan, TrackBinding, VocalMode, VoiceMode,
};
use std::collections::BTreeMap;
use std::path::Path;

/// Launch configuration for `mz desk` (interactive or headless `--check-render`).
#[derive(Clone, Debug)]
pub struct DeskLaunchOptions {
    pub project_path: Option<String>,
    pub check_render_out: Option<String>,
    pub silent: bool,
    pub viewport: (u32, u32),
    pub scale: f32,
}

impl Default for DeskLaunchOptions {
    fn default() -> Self {
        Self {
            project_path: None,
            check_render_out: None,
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
            silent: true,
            viewport: (width, height),
            scale: 1.0,
        }
    }

    pub fn with_project(mut self, path: impl Into<String>) -> Self {
        self.project_path = Some(path.into());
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
}

/// A staged `.muzdesk/changes/<ulid>.toml` record annotated with its static lens grade.
#[derive(Clone, Debug)]
pub struct ChangeCard {
    pub record: ChangeRecord,
    pub lens_grade: LensKind,
    pub target_file: String,
    pub needs_generalize: bool,
}

/// Compact parameter readout for a channel strip knob/control driven by `DeviceSpec`.
#[derive(Clone, Debug)]
pub struct StripParamReadout {
    pub label: String,
    pub formatted: String,
    pub normalized: f32,
}

/// Render horizon & device control summary for a mixer strip or signal-flow node.
#[derive(Clone, Debug)]
pub struct StripInfo {
    pub id: String,
    pub device_label: String,
    pub is_bus: bool,
    pub output_target: String,
    pub horizon: RenderHorizon,
    pub gain_db: f32,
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

/// Complete live state backing `mz desk`.
#[derive(Clone, Debug)]
pub struct DeskState {
    pub topology: SessionTopology,
    pub telemetry: ShmTelemetrySnapshot,
    pub viewport: (f32, f32),
    pub silent: bool,
    pub revision: u64,
    pub lease_epoch: u64,
    pub lease_status: String,
    pub playing: bool,
    pub looping: bool,
    pub abx: AbxState,
    pub dock_mode: DockMode,
    pub rail_tab: RailTab,
    pub selected_track: usize,
    pub sketch: SketchRoll,
    pub keyboard: KeyboardState,
    pub notes: Vec<NoteRecord>,
    pub requests: Vec<RequestRecord>,
    pub answers: Vec<AnswerRecord>,
    pub changes: Vec<ChangeCard>,
    pub strips: Vec<StripInfo>,
    pub timeline_clips: Vec<TimelineClip>,
    pub last_status: String,
}

impl DeskState {
    /// Construct the canonical `centrifuge` studio companion session matching
    /// `docs/architecture.md` with realistic telemetry, sketch roll, keyboard guide,
    /// device specs, render horizons, and `.muzdesk` collaboration cards.
    pub fn demo_session(silent: bool) -> Self {
        let bar44 = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        let bar78 = Meter { beats: 7, unit: 8 }.bar_ticks().0;

        let em7 = chord("Em7", PitchClass::E, &[0, 3, 7, 10], PitchClass::E);
        let cmaj7 = chord("Cmaj7", PitchClass::C, &[0, 4, 7, 11], PitchClass::C);
        let g_maj = chord("G", PitchClass::G, &[0, 4, 7], PitchClass::G);
        let d_fsharp = chord("D/F#", PitchClass::D, &[0, 4, 7], PitchClass::Fs);
        let d6 = chord("D6", PitchClass::D, &[0, 4, 7, 9], PitchClass::D);
        let em9 = chord("Em9", PitchClass::E, &[0, 3, 7, 10, 14], PitchClass::E);
        let bm7 = chord("Bm7", PitchClass::B, &[0, 3, 7, 10], PitchClass::B);

        // Sections: intro(4) verse#1(4) chorus#1(4) verse#2(4) bridge#1(4 in 7/8) outro#1(4 ramp)
        let s0 = 0;
        let s1 = s0 + bar44 * 4;
        let s2 = s1 + bar44 * 4;
        let s3 = s2 + bar44 * 4;
        let s4 = s3 + bar44 * 4;
        let s5 = s4 + bar78 * 4;
        let s6 = s5 + bar44 * 4;

        let sections = vec![
            SectionSpine {
                id: "intro".into(),
                span: TickSpan {
                    start: ScoreTick(s0),
                    end: ScoreTick(s1),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![
                    (ScoreTick(s0), em7.clone()),
                    (ScoreTick(s0 + bar44 * 2), cmaj7.clone()),
                ],
                meter_changes: Vec::new(),
            },
            SectionSpine {
                id: "verse#1".into(),
                span: TickSpan {
                    start: ScoreTick(s1),
                    end: ScoreTick(s2),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![
                    (ScoreTick(s1), em7.clone()),
                    (ScoreTick(s1 + bar44), cmaj7.clone()),
                    (ScoreTick(s1 + bar44 * 2), g_maj.clone()),
                    (ScoreTick(s1 + bar44 * 3), d_fsharp.clone()),
                ],
                meter_changes: Vec::new(),
            },
            SectionSpine {
                id: "chorus#1".into(),
                span: TickSpan {
                    start: ScoreTick(s2),
                    end: ScoreTick(s3),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![
                    (ScoreTick(s2), cmaj7.clone()),
                    (ScoreTick(s2 + bar44), d6.clone()),
                    (ScoreTick(s2 + bar44 * 2), em9.clone()),
                    (ScoreTick(s2 + bar44 * 3), bm7.clone()),
                ],
                meter_changes: Vec::new(),
            },
            SectionSpine {
                id: "verse#2".into(),
                span: TickSpan {
                    start: ScoreTick(s3),
                    end: ScoreTick(s4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![
                    (ScoreTick(s3), em7.clone()),
                    (ScoreTick(s3 + bar44), cmaj7.clone()),
                    (ScoreTick(s3 + bar44 * 2), g_maj.clone()),
                    (ScoreTick(s3 + bar44 * 3), d_fsharp.clone()),
                ],
                meter_changes: Vec::new(),
            },
            SectionSpine {
                id: "bridge#1".into(),
                span: TickSpan {
                    start: ScoreTick(s4),
                    end: ScoreTick(s5),
                },
                meter: Meter { beats: 7, unit: 8 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![
                    (ScoreTick(s4), bm7.clone()),
                    (ScoreTick(s4 + bar78 * 2), cmaj7.clone()),
                ],
                meter_changes: Vec::new(),
            },
            SectionSpine {
                id: "outro#1".into(),
                span: TickSpan {
                    start: ScoreTick(s5),
                    end: ScoreTick(s6),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::LinearRamp {
                    start_bpm: 124.0,
                    end_bpm: 98.0,
                },
                harmony: vec![
                    (ScoreTick(s5), em9.clone()),
                    (ScoreTick(s5 + bar44 * 2), em7.clone()),
                ],
                meter_changes: Vec::new(),
            },
        ];

        let spine = FormSpine {
            key: Some(KeySignature {
                root: PitchClass::E,
                mode: KeyMode::Minor,
            }),
            sections,
            part_overrides: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
        };

        let devices = vec![
            DeviceInstanceSpec {
                node_id: NodeId(1),
                path: "drums.kit".into(),
                spec: DeviceSpec {
                    type_id: "sampler.sfz_kit".into(),
                    category: DeviceCategory::Instrument,
                    audio_in_channels: 0,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![
                        param(0, "room", "Room", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.32),
                        param(1, "punch", "Punch", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.64),
                    ],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![(ParamIdx(0), 0.32), (ParamIdx(1), 0.64)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: Some("packs/studio_drums/kit.sfz".into()),
                plugin_bundle_id: None,
                extra: None,
            },
            DeviceInstanceSpec {
                node_id: NodeId(2),
                path: "bass.synth".into(),
                spec: DeviceSpec {
                    type_id: "patch.sub_finger".into(),
                    category: DeviceCategory::Instrument,
                    audio_in_channels: 0,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![
                        param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 60.0, max_hz: 4000.0 }, 620.0),
                        param(1, "drive", "Drive", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.28),
                    ],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![(ParamIdx(0), 620.0), (ParamIdx(1), 0.28)],
                voice_mode: VoiceMode::MonoLegato,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            },
            DeviceInstanceSpec {
                node_id: NodeId(3),
                path: "gtr.amp".into(),
                spec: DeviceSpec {
                    type_id: "sampler.clean_strat".into(),
                    category: DeviceCategory::Instrument,
                    audio_in_channels: 0,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![
                        param(0, "gain", "Gain", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.42),
                        param(1, "tone", "Tone", ParamScale::LogHz { min_hz: 400.0, max_hz: 6000.0 }, 2200.0),
                    ],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![(ParamIdx(0), 0.42), (ParamIdx(1), 2200.0)],
                voice_mode: VoiceMode::PolyLegato,
                patch: None,
                asset_path: Some("packs/clean_guitar/strat.sfz".into()),
                plugin_bundle_id: None,
                extra: None,
            },
            DeviceInstanceSpec {
                node_id: NodeId(4),
                path: "keys.glass_lead".into(),
                spec: DeviceSpec {
                    type_id: "patch.glass_lead".into(),
                    category: DeviceCategory::Instrument,
                    audio_in_channels: 0,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![
                        param(0, "cutoff", "Cutoff", ParamScale::LogHz { min_hz: 200.0, max_hz: 9000.0 }, 1800.0),
                        param(1, "drive", "Drive", ParamScale::Linear { min: 0.0, max: 1.0 }, 0.25),
                    ],
                    supports_exact_checkpoint: true,
                },
                param_values: vec![(ParamIdx(0), 1800.0), (ParamIdx(1), 0.25)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            },
            DeviceInstanceSpec {
                node_id: NodeId(5),
                path: "vocal.synth".into(),
                spec: DeviceSpec {
                    type_id: "clap.plate_vox".into(),
                    category: DeviceCategory::ExternalPlugin,
                    audio_in_channels: 2,
                    audio_out_channels: 2,
                    sidechain_in_channels: 0,
                    params: vec![
                        param(0, "thresh", "Comp", ParamScale::Decibel { min_db: -36.0, max_db: 0.0 }, -18.0),
                        param(1, "air", "Air", ParamScale::Decibel { min_db: -6.0, max_db: 6.0 }, 2.2),
                    ],
                    supports_exact_checkpoint: false,
                },
                param_values: vec![(ParamIdx(0), -18.0), (ParamIdx(1), 2.2)],
                voice_mode: VoiceMode::Vocal {
                    voice: "alto_warm".into(),
                    mode: VocalMode::Melody,
                },
                patch: None,
                asset_path: None,
                plugin_bundle_id: Some("org.studio.plate_vox.clap".into()),
                extra: None,
            },
        ];

        let tracks = vec![
            TrackBinding {
                track_id: "drums".into(),
                part_id: Some("drums".into()),
                instrument_node: Some(NodeId(1)),
                insert_nodes: vec![],
                output_bus: "band_bus".into(),
                send_gain_db: -2.0,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            },
            TrackBinding {
                track_id: "bass".into(),
                part_id: Some("bass".into()),
                instrument_node: Some(NodeId(2)),
                insert_nodes: vec![],
                output_bus: "band_bus".into(),
                send_gain_db: -3.5,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            },
            TrackBinding {
                track_id: "gtr_rhythm".into(),
                part_id: Some("gtr_rhythm".into()),
                instrument_node: Some(NodeId(3)),
                insert_nodes: vec![],
                output_bus: "band_bus".into(),
                send_gain_db: -4.5,
                pan: -0.22,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            },
            TrackBinding {
                track_id: "keys_pad".into(),
                part_id: Some("keys_pad".into()),
                instrument_node: Some(NodeId(4)),
                insert_nodes: vec![],
                output_bus: "band_bus".into(),
                send_gain_db: -6.2,
                pan: 0.28,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            },
            TrackBinding {
                track_id: "lead_vox".into(),
                part_id: Some("lead_vox".into()),
                instrument_node: Some(NodeId(5)),
                insert_nodes: vec![],
                output_bus: "master".into(),
                send_gain_db: -2.0,
                pan: 0.0,
                mute: false,
                solo: false,
                extra_sends: Vec::new(),
            },
        ];

        let buses = vec![
            BusBinding {
                bus_id: "band_bus".into(),
                node_id: NodeId(10),
                insert_nodes: vec![],
                output_bus: Some("master".into()),
                gain_db: -1.0,
                pan: 0.0,
            },
            BusBinding {
                bus_id: "master".into(),
                node_id: NodeId(11),
                insert_nodes: vec![],
                output_bus: None,
                gain_db: 0.0,
                pan: 0.0,
            },
        ];

        let edges = vec![
            AudioEdge { from: NodeId(1), to: NodeId(10), gain_db: -2.0, is_sidechain: false },
            AudioEdge { from: NodeId(2), to: NodeId(10), gain_db: -3.5, is_sidechain: false },
            AudioEdge { from: NodeId(3), to: NodeId(10), gain_db: -4.5, is_sidechain: false },
            AudioEdge { from: NodeId(4), to: NodeId(10), gain_db: -6.2, is_sidechain: false },
            AudioEdge { from: NodeId(5), to: NodeId(10), gain_db: -6.0, is_sidechain: true },
            AudioEdge { from: NodeId(5), to: NodeId(11), gain_db: -2.0, is_sidechain: false },
            AudioEdge { from: NodeId(10), to: NodeId(11), gain_db: -1.0, is_sidechain: false },
        ];

        let topology = SessionTopology {
            piece_name: "centrifuge".into(),
            spine: spine.clone(),
            devices,
            edges,
            tracks,
            buses,
            automations: Vec::new(),
            gates: Vec::new(),
        };

        // Playhead inside chorus#1 bar 9, beat 3
        let playhead_tick = ScoreTick(s2 + CANONICAL_PPQ * 2);
        let mut telemetry = ShmTelemetrySnapshot {
            sequence: 418,
            playing: 0,
            sample_rate: 48_000,
            current_frame: (spine.ticks_to_seconds(playhead_tick).0 * 48_000.0) as u64,
            current_tick: playhead_tick.0,
            underrun_count: 0,
            cpu_load_permille: 148,
            active_strips: 6,
            master_peak_l: 0.84,
            master_peak_r: 0.81,
            ..ShmTelemetrySnapshot::default()
        };
        let peaks_l = [0.78, 0.72, 0.65, 0.51, 0.76, 0.80];
        let peaks_r = [0.75, 0.70, 0.58, 0.57, 0.74, 0.78];
        for i in 0..peaks_l.len() {
            telemetry.strip_peak_l[i] = peaks_l[i];
            telemetry.strip_peak_r[i] = peaks_r[i];
        }

        // Build `muz-sketch` roll for chorus#1 (2-bar window: Cmaj7 -> D6)
        let sketch_span = TickSpan {
            start: ScoreTick(s2),
            end: ScoreTick(s2 + bar44 * 2),
        };
        let mut sketch = SketchRoll::new(
            "gtr_rhythm",
            OccurrencePath(vec!["chorus#1".into()]),
            sketch_span,
            spine.clone(),
            SketchCoordinateSpace::ChordDegree,
        );
        sketch.grid = GridDivision::Sixteenth;
        sketch.boundary_policy = BoundaryPolicy::ClipIncomingSustainsAtStart;
        sketch.incoming_sustains.push(IncomingSustain {
            tone_id: DefId(401),
            pitch_midi: 59.0,
            started_at: ScoreTick(s2 - CANONICAL_PPQ),
            ends_at: ScoreTick(s2 + CANONICAL_PPQ),
            label: "B3 sustain".into(),
        });

        // Voiced rhythmic pattern over Cmaj7 (bar 1) and D6 (bar 2)
        let q = CANONICAL_PPQ;
        let e = q / 2;
        let notes_seed: &[(i64, i64, f64, f32)] = &[
            (0, e * 3 / 2, 60.0, 0.86),       // C4 (^1)
            (0, e * 3 / 2, 64.0, 0.82),       // E4 (^3)
            (0, e * 3 / 2, 67.0, 0.78),       // G4 (^5)
            (0, e * 3 / 2, 71.0, 0.84),       // B4 (^7)
            (q + e, q, 64.0, 0.74),           // E4
            (q + e, q, 71.0, 0.88),           // B4
            (q * 3, q, 67.0, 0.80),           // G4
            (bar44, q, 62.0, 0.90),           // D4 (^1 of D6)
            (bar44, q, 66.0, 0.85),           // F#4 (^3)
            (bar44, q, 69.0, 0.82),           // A4 (^5)
            (bar44 + q + e, q, 71.0, 0.88),   // B4 (^6)
            (bar44 + q * 3, q, 69.0, 0.76),   // A4
        ];
        for &(off, dur, midi, vel) in notes_seed {
            let _ = sketch.add_note_midi(midi, ScoreTick(s2 + off), ScoreTick(dur), vel, false);
        }
        if let Some(first) = sketch.notes.get_mut(3) {
            first.selected = true;
        }

        // Virtual keyboard synced to FormSpine at playhead (E minor, Cmaj7)
        let mut keyboard = KeyboardState::new();
        keyboard.sync_from_spine(&spine, "gtr_rhythm", playhead_tick);
        keyboard.set_external_note(64, true);
        keyboard.set_external_note(71, true);

        let strips = vec![
            StripInfo {
                id: "drums".into(),
                device_label: "sfz_kit (12k)".into(),
                is_bus: false,
                output_target: "band_bus".into(),
                horizon: RenderHorizon::ExactCheckpoint {
                    prefix_digest: 0xA104_55E1,
                    max_interval_frames: 48_000,
                },
                gain_db: -2.0,
                pan: 0.0,
                mute: false,
                solo: false,
                telemetry_index: Some(0),
                params: vec![
                    StripParamReadout { label: "Room".into(), formatted: "32%".into(), normalized: 0.32 },
                    StripParamReadout { label: "Punch".into(), formatted: "64%".into(), normalized: 0.64 },
                ],
            },
            StripInfo {
                id: "bass".into(),
                device_label: "patch.sub".into(),
                is_bus: false,
                output_target: "band_bus".into(),
                horizon: RenderHorizon::ExactCheckpoint {
                    prefix_digest: 0xB208_719A,
                    max_interval_frames: 48_000,
                },
                gain_db: -3.5,
                pan: 0.0,
                mute: false,
                solo: false,
                telemetry_index: Some(1),
                params: vec![
                    StripParamReadout { label: "Cutoff".into(), formatted: "620Hz".into(), normalized: 0.44 },
                    StripParamReadout { label: "Drive".into(), formatted: "28%".into(), normalized: 0.28 },
                ],
            },
            StripInfo {
                id: "gtr_rhythm".into(),
                device_label: "clean_strat".into(),
                is_bus: false,
                output_target: "band_bus".into(),
                horizon: RenderHorizon::ExactFiniteHistory { frames: 24_000 },
                gain_db: -4.5,
                pan: -0.22,
                mute: false,
                solo: false,
                telemetry_index: Some(2),
                params: vec![
                    StripParamReadout { label: "Gain".into(), formatted: "42%".into(), normalized: 0.42 },
                    StripParamReadout { label: "Tone".into(), formatted: "2.2k".into(), normalized: 0.68 },
                ],
            },
            StripInfo {
                id: "keys_pad".into(),
                device_label: "glass_lead".into(),
                is_bus: false,
                output_target: "band_bus".into(),
                horizon: RenderHorizon::ExactCheckpoint {
                    prefix_digest: 0xC440_12EF,
                    max_interval_frames: 48_000,
                },
                gain_db: -6.2,
                pan: 0.28,
                mute: false,
                solo: false,
                telemetry_index: Some(3),
                params: vec![
                    StripParamReadout { label: "Cutoff".into(), formatted: "1.8k".into(), normalized: 0.56 },
                    StripParamReadout { label: "Drive".into(), formatted: "25%".into(), normalized: 0.25 },
                ],
            },
            StripInfo {
                id: "lead_vox".into(),
                device_label: "plate_vox.clap".into(),
                is_bus: false,
                output_target: "master".into(),
                horizon: RenderHorizon::OpaqueCachedStem {
                    input_digest: 0xD901_33C0,
                },
                gain_db: -2.0,
                pan: 0.0,
                mute: false,
                solo: false,
                telemetry_index: Some(4),
                params: vec![
                    StripParamReadout { label: "Comp".into(), formatted: "-18dB".into(), normalized: 0.50 },
                    StripParamReadout { label: "Air".into(), formatted: "+2.2dB".into(), normalized: 0.68 },
                ],
            },
            StripInfo {
                id: "band_bus".into(),
                device_label: "sc_comp".into(),
                is_bus: true,
                output_target: "master".into(),
                horizon: RenderHorizon::ExactCheckpoint {
                    prefix_digest: 0xE112_88A4,
                    max_interval_frames: 48_000,
                },
                gain_db: -1.0,
                pan: 0.0,
                mute: false,
                solo: false,
                telemetry_index: Some(5),
                params: vec![
                    StripParamReadout { label: "Thresh".into(), formatted: "-14dB".into(), normalized: 0.61 },
                    StripParamReadout { label: "SC Duck".into(), formatted: "-6dB".into(), normalized: 0.35 },
                ],
            },
            StripInfo {
                id: "master".into(),
                device_label: "bs1770_lim".into(),
                is_bus: true,
                output_target: "out".into(),
                horizon: RenderHorizon::ExactFiniteHistory { frames: 2048 },
                gain_db: 0.0,
                pan: 0.0,
                mute: false,
                solo: false,
                telemetry_index: None,
                params: vec![
                    StripParamReadout { label: "LUFS".into(), formatted: "-9.4".into(), normalized: 0.78 },
                    StripParamReadout { label: "Peak".into(), formatted: "-1.3".into(), normalized: 0.84 },
                ],
            },
        ];

        let notes = vec![NoteRecord {
            ulid: "01JDF8R4N2A0K9X3".into(),
            base_revision: 14,
            section: Some("chorus#1".into()),
            span: Some(sketch_span),
            part_id: Some("gtr_rhythm".into()),
            body: "Open the top ^7 voicing on beat 2 so the vocal lift breathes cleanly over Cmaj7."
                .into(),
            attached_changes: vec!["01JDF8S9M0P4W1".into()],
        }];

        let requests = vec![RequestRecord {
            ulid: "01JDF8T2Q7Z5H8M1".into(),
            base_revision: 14,
            prompt: "Chorus guitar crunch vs clean headroom?".into(),
            candidates: vec![
                RequestCandidate {
                    id: "A".into(),
                    label: "A: Clean Strat (-9.6 LUFS)".into(),
                    audio_path: Some("bounces/chorus_a.wv".into()),
                    recommended: false,
                },
                RequestCandidate {
                    id: "B".into(),
                    label: "B: Crunch 54% (-9.4 LUFS)".into(),
                    audio_path: Some("bounces/chorus_b.wv".into()),
                    recommended: true,
                },
            ],
        }];

        let changes = vec![
            ChangeCard {
                record: ChangeRecord {
                    ulid: "01JDF8S1K8R2B0".into(),
                    base_revision: 14,
                    base_tree_digest: "sha256:94e1c8b0".into(),
                    summary: "gtr.amp.gain 42% -> 54%".into(),
                    mutations: vec![ChangeMutation::Param(ParamOverrideOp {
                        node_path: "gtr.amp".into(),
                        param: ParamIdx(0),
                        param_id: "gain".into(),
                        from_value: 0.42,
                        to_value: 0.54,
                    })],
                },
                lens_grade: LensKind::Iso,
                target_file: "guitars.mz:56".into(),
                needs_generalize: false,
            },
            ChangeCard {
                record: ChangeRecord {
                    ulid: "01JDF8S9M0P4W1".into(),
                    base_revision: 14,
                    base_tree_digest: "sha256:94e1c8b0".into(),
                    summary: "chorus#1 / gtr_rhythm [bars 9..11]".into(),
                    mutations: vec![ChangeMutation::Score(ScoreOverrideOp {
                        part_id: "gtr_rhythm".into(),
                        occurrence: OccurrencePath(vec!["chorus#1".into()]),
                        span: sketch_span,
                        space: SketchCoordinateSpace::ChordDegree,
                        mode: ScoreOverrideMode::QuantizedScore,
                        boundary_policy: BoundaryPolicy::ClipIncomingSustainsAtStart,
                        notes: vec![SketchNoteAtom {
                            at: ScoreTick(s2),
                            dur: ScoreTick(CANONICAL_PPQ),
                            coordinate: 3,
                            accidental_semitones: 0,
                            octave: 4,
                            velocity: 0.84,
                            origin_hash: None,
                        }],
                        asset_rel_path: None,
                    })],
                },
                lens_grade: LensKind::Proj,
                target_file: "guitars.mz:override".into(),
                needs_generalize: false,
            },
            ChangeCard {
                record: ChangeRecord {
                    ulid: "01JDF8T9V3C8D4".into(),
                    base_revision: 14,
                    base_tree_digest: "sha256:94e1c8b0".into(),
                    summary: "lead_vox chorus phrase lift".into(),
                    mutations: Vec::new(),
                },
                lens_grade: LensKind::Opaque,
                target_file: "vocals.mz:41".into(),
                needs_generalize: true,
            },
        ];

        // Generate synthetic arrangement lane clips across all 24 bars for crisp visual context
        let mut timeline_clips = Vec::new();
        for sec in &spine.sections {
            let b_ticks = sec.meter.bar_ticks().0;
            let mut cursor = sec.span.start.0;
            let mut bar_idx = 0usize;
            while cursor < sec.span.end.0 {
                // Drums: pulse hits every half-bar
                timeline_clips.push(TimelineClip {
                    track_index: 0,
                    start: ScoreTick(cursor),
                    dur: ScoreTick(CANONICAL_PPQ / 2),
                    pitch_norm: 0.25,
                    velocity: 0.90,
                });
                timeline_clips.push(TimelineClip {
                    track_index: 0,
                    start: ScoreTick(cursor + b_ticks / 2),
                    dur: ScoreTick(CANONICAL_PPQ / 2),
                    pitch_norm: 0.65,
                    velocity: 0.82,
                });
                // Bass: steady root anchor
                timeline_clips.push(TimelineClip {
                    track_index: 1,
                    start: ScoreTick(cursor),
                    dur: ScoreTick(b_ticks * 3 / 4),
                    pitch_norm: [0.30, 0.55, 0.42, 0.68][bar_idx % 4],
                    velocity: 0.85,
                });
                // Guitar rhythm: enters after intro bar 2
                if sec.id != "intro" || bar_idx >= 2 {
                    timeline_clips.push(TimelineClip {
                        track_index: 2,
                        start: ScoreTick(cursor),
                        dur: ScoreTick(b_ticks / 2),
                        pitch_norm: [0.45, 0.60, 0.50, 0.72][bar_idx % 4],
                        velocity: 0.80,
                    });
                    timeline_clips.push(TimelineClip {
                        track_index: 2,
                        start: ScoreTick(cursor + b_ticks / 2),
                        dur: ScoreTick(b_ticks * 3 / 8),
                        pitch_norm: [0.65, 0.75, 0.62, 0.80][bar_idx % 4],
                        velocity: 0.74,
                    });
                }
                // Keys pad: sustained chords
                timeline_clips.push(TimelineClip {
                    track_index: 3,
                    start: ScoreTick(cursor),
                    dur: ScoreTick(b_ticks - CANONICAL_PPQ / 4),
                    pitch_norm: [0.55, 0.68, 0.60, 0.50][bar_idx % 4],
                    velocity: 0.65,
                });
                // Vocals: verses, choruses, bridge
                if sec.id != "intro" && sec.id != "outro#1" {
                    timeline_clips.push(TimelineClip {
                        track_index: 4,
                        start: ScoreTick(cursor + CANONICAL_PPQ / 2),
                        dur: ScoreTick(b_ticks / 2),
                        pitch_norm: [0.62, 0.78, 0.70, 0.58][bar_idx % 4],
                        velocity: 0.88,
                    });
                }
                cursor += b_ticks;
                bar_idx += 1;
            }
        }

        Self {
            topology,
            telemetry,
            viewport: (1680.0, 980.0),
            silent,
            revision: 14,
            lease_epoch: 3,
            lease_status: "lease #3".into(),
            playing: false,
            looping: true,
            abx: AbxState {
                active: AbxSide::B,
                hidden_x_is_b: true,
                revealed: false,
                label_a: "Clean Strat".into(),
                label_b: "Crunch 54%".into(),
                lufs_a: -9.6,
                lufs_b: -9.4,
            },
            dock_mode: DockMode::ChannelStrips,
            rail_tab: RailTab::Overview,
            selected_track: 2,
            sketch,
            keyboard,
            notes,
            requests,
            answers: Vec::new(),
            changes,
            strips,
            timeline_clips,
            last_status: "Connected to FormSpine (rev 14)".into(),
        }
    }

    /// Load `.muzdesk/{notes,requests,answers,changes}/*.toml` from a project directory
    /// if present, falling back cleanly to the baseline session topology.
    pub fn load_project_dir(path: &Path, silent: bool) -> Self {
        let mut state = Self::demo_session(silent);
        if let Some(name) = path.file_name().and_then(|s| s.to_str())
            && !name.is_empty()
        {
            state.topology.piece_name = name.to_owned();
        }
        if let Ok(ws) = muz_score::compile_target(path)
            && !ws.topology.spine.sections.is_empty()
        {
            state.topology = ws.topology;
            state.selected_track = 0;
        }
        let rt_dir = muz_workspace::xdg_runtime_dir();
        let shm_path = rt_dir.join("telemetry.shm");
        if let Ok(reader) = muz_workspace::TelemetryShmReader::open(&shm_path)
            && let Some(snap) = reader.try_read()
        {
            state.telemetry = snap;
        }
        let repo_root = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let desk_dir = repo_root.join(".muzdesk");
        if !desk_dir.is_dir() {
            return state;
        }
        if let Ok(store) = muz_workspace::CollaborationStore::open(repo_root)
            && let Ok(rev) = store.revision()
        {
            state.revision = rev;
            state.last_status = format!("Connected to FormSpine (rev {rev})");
        }

        if let Ok(loaded_notes) = load_toml_dir::<NoteRecord>(&desk_dir.join("notes"))
            && !loaded_notes.is_empty()
        {
            state.notes = loaded_notes;
        }
        if let Ok(loaded_reqs) = load_toml_dir::<RequestRecord>(&desk_dir.join("requests"))
            && !loaded_reqs.is_empty()
        {
            state.requests = loaded_reqs;
        }
        if let Ok(loaded_ans) = load_toml_dir::<AnswerRecord>(&desk_dir.join("answers")) {
            state.answers = loaded_ans;
        }
        if let Ok(loaded_changes) = load_toml_dir::<ChangeRecord>(&desk_dir.join("changes"))
            && !loaded_changes.is_empty()
        {
            state.changes = loaded_changes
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
        state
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
            Some(TempoCurve::PiecewisePoints(pts)) => match (pts.first(), pts.last()) {
                (Some(first), Some(last)) if (first.1 - last.1).abs() > 0.05 => {
                    format!("{:.0}->{:.0} BPM", first.1, last.1)
                }
                (Some(first), _) => format!("{:.1} BPM", first.1),
                _ => "120.0 BPM".into(),
            },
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

    pub fn switch_abx(&mut self, side: AbxSide) {
        self.abx.active = side;
        self.last_status = format!("Auditioning {} ({:.1} LUFS)", side.label(), self.abx.active_lufs());
    }

    pub fn toggle_abx_reveal(&mut self) {
        self.abx.revealed = !self.abx.revealed;
    }

    pub fn switch_sketch_space(&mut self, space: SketchCoordinateSpace) {
        if self.sketch.switch_space(space).is_ok() {
            self.last_status = format!("Sketch coordinate space -> {space:?}");
        }
    }

    pub fn toggle_mute(&mut self, idx: usize) {
        if let Some(strip) = self.strips.get_mut(idx) {
            strip.mute = !strip.mute;
        }
        if let Some(tr) = self.topology.tracks.get_mut(idx) {
            tr.mute = !tr.mute;
        }
    }

    pub fn toggle_solo(&mut self, idx: usize) {
        if let Some(strip) = self.strips.get_mut(idx) {
            strip.solo = !strip.solo;
        }
        if let Some(tr) = self.topology.tracks.get_mut(idx) {
            tr.solo = !tr.solo;
        }
    }
}

fn chord(symbol: &str, root: PitchClass, intervals: &[u8], bass: PitchClass) -> ChordSpec {
    ChordSpec {
        symbol: symbol.into(),
        root,
        intervals_semitones: intervals.to_vec(),
        bass,
    }
}

fn param(index: u16, id: &str, label: &str, scale: ParamScale, default_value: f32) -> ParamSpec {
    ParamSpec {
        index: ParamIdx(index),
        id: id.into(),
        label: label.into(),
        scale,
        default_value,
        automatable: true,
        per_voice: false,
    }
}

fn classify_change_lens(record: &ChangeRecord) -> LensKind {
    if record.mutations.is_empty() {
        return LensKind::Opaque;
    }
    if record
        .mutations
        .iter()
        .all(|m| matches!(m, ChangeMutation::Param(_)))
    {
        LensKind::Iso
    } else {
        LensKind::Proj
    }
}

fn load_toml_dir<T: serde::de::DeserializeOwned>(dir: &Path) -> std::io::Result<Vec<T>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "toml"))
        .collect();
    entries.sort();
    let mut out = Vec::new();
    for path in entries {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = toml::from_str::<T>(&raw)
        {
            out.push(parsed);
        }
    }
    Ok(out)
}
