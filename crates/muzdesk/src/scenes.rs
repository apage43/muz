//! Deterministic named scenes for `AppSpec::scenes` and `mz desk --check-render --scene <name>`.

use crate::state::{
    AbxSide, DeskState, Dock, FlowDrill, FlowMode, FreezeStatus, Rail, ReviewTab, SketchHighlight,
    SourceTab, Stage,
};
use muz_proto::{NoteRecord, RequestCandidate, RequestRecord};
use muz_types::{CANONICAL_PPQ, ScoreTick};

/// Sets up one scene.
pub type Scene = fn(&mut DeskState);

pub const SCENES: &[(&str, Scene)] = &[
    ("default", scene_default),
    ("auto-lanes", scene_auto_lanes),
    ("playing-meters", scene_playing_meters),
    ("mix-view", scene_mix_view),
    ("signal-flow", scene_signal_flow_list),
    ("flow-devices", |s| {
        scene_signal_flow_list(s);
        s.shell.flow_mode = FlowMode::Devices;
    }),
    ("signal-flow-graph", scene_signal_flow_graph),
    ("sketch-keys", scene_sketch_keys),
    ("review-abx", scene_review_abx),
    ("source-view", scene_source_view),
    ("switcher", scene_switcher),
];

pub fn apply_scene(state: &mut DeskState, name: &str) -> bool {
    if let Some((_, f)) = SCENES.iter().find(|(n, _)| *n == name) {
        state.document.project_root = None;
        // The scene's worker runs inline without a project, so nothing reaches the store.
        state.rebuild_desk_worker(false);
        f(state);
        state.sync_live_bindings();
        true
    } else {
        false
    }
}

/// Calm Listen-first landing view: ALL studio docks & rails closed, grouped lanes.
pub fn scene_default(s: &mut DeskState) {
    s.shell.stage = Stage::Timeline;
    s.shell.dock = None;
    s.shell.rail = None;
    s.shell.dock_maximized = false;
    s.shell.keys_open = false;
    s.qwerty_armed = false;
    s.shell.flow_mode = FlowMode::List;
    s.shell.flow_drill = FlowDrill::Piece;
    s.shell.review_tab = ReviewTab::ToAnswer;
    s.shell.source_tab = SourceTab::Source;
    s.selection.device = None;
    s.library.close_picker();
    s.library.drawer_open = false;
    s.shell.show_shortcuts_popup = false;
    s.shell.show_engine_popover = false;
    s.shell.show_diagnostics_popover = false;
    s.shell.diagnostics_tab = crate::state::DiagnosticsTab::Diagnostics;
    s.shell.library_tab = crate::state::LibraryTab::Pieces;
    s.sketch_view.track_picker_open = false;
    if let Some(sec) = s
        .document
        .topology
        .spine
        .sections
        .iter()
        .find(|sec| sec.id.starts_with("chorus") || sec.id.starts_with("drop"))
        .or_else(|| s.document.topology.spine.sections.first())
        .cloned()
    {
        s.seek_to_tick(ScoreTick(sec.span.start.0 + CANONICAL_PPQ * 2));
        s.reload_sketch_for_target(false);
    }
    seed_demo_collab_if_empty(s);
}

/// Arrangement timeline with all automation, CC, pitch-bend, and expression curves expanded.
pub fn scene_auto_lanes(s: &mut DeskState) {
    scene_default(s);
    s.show_all_automation = true;
}

/// Listen-first view during active playback with live master & track stereo meters.
pub fn scene_playing_meters(s: &mut DeskState) {
    scene_default(s);
    apply_active_meters(s);
    s.set_status(format!(
        "Playing {} at {}",
        s.document.topology.piece_name,
        s.playhead_bar_beat()
    ));
}

/// Mix dock open with horizontal scrollable bus-grouped strips, pinned Master, and Inspector rail.
pub fn scene_mix_view(s: &mut DeskState) {
    scene_playing_meters(s);
    s.shell.dock = Some(Dock::Mix);
    s.shell.dock_maximized = false;
    if let Some(st) = s.strips.get(1) {
        s.open_inspector_for_node(st.node_id);
    }
}

/// Signal Flow dock open in default `List` mode with realistic per-node CPU bars & Freeze state.
pub fn scene_signal_flow_list(s: &mut DeskState) {
    scene_playing_meters(s);
    s.shell.dock = Some(Dock::Flow);
    s.shell.dock_maximized = true;
    s.shell.flow_mode = FlowMode::List;
    seed_demo_cpu_and_freeze(s);
    if let Some(st) = s.strips.get(1) {
        s.open_inspector_for_node(st.node_id);
    }
}

/// Signal Flow dock open in hierarchical `Graph` mode (bus-grouped overview, clipped `.scroll_xy()`).
pub fn scene_signal_flow_graph(s: &mut DeskState) {
    scene_signal_flow_list(s);
    s.shell.flow_mode = FlowMode::Graph;
    s.shell.flow_drill = FlowDrill::Piece;
}

/// Truthful Sketch workbench (fitted chromatic piano roll) + playable Keys strip.
pub fn scene_sketch_keys(s: &mut DeskState) {
    scene_default(s);
    s.shell.dock = Some(Dock::Sketch);
    s.shell.dock_maximized = false;
    s.shell.keys_open = true;
    s.qwerty_armed = true;
    s.sketch_view.highlight = SketchHighlight::Chord;
    s.reload_sketch_for_target(false);
    s.keyboard.set_external_note(64, true);
    s.keyboard.set_external_note(67, true);
    s.keyboard.set_external_note(71, true);
}

/// Fixed trial seed so the revealed A/B/X scene renders the same picture every run.
const SCENE_ABX_TRIAL_SEED: u64 = 0x5CE7_E0AB;

/// Truthful Review rail open with active level-matched A/B/X comparison and requests.
pub fn scene_review_abx(s: &mut DeskState) {
    scene_default(s);
    s.shell.rail = Some(Rail::Review);
    s.shell.review_tab = ReviewTab::ToAnswer;
    if !s.strips.is_empty() && !s.strips[0].params.is_empty() {
        // A scene is a picture: its demo edit stays in memory and is never staged into
        // the project's collaboration store.
        let project_root = s.document.project_root.take();
        s.set_strip_param_norm(0, 0, 0.72, true);
        s.document.project_root = project_root;
    }
    s.abx.compare_active = true;
    s.abx.scene_pair();
    s.abx.lufs_a = Some(-11.4);
    s.abx.lufs_b = Some(-11.2);
    s.abx.reseed_trials(SCENE_ABX_TRIAL_SEED);
    s.switch_abx(AbxSide::X);
    s.toggle_abx_reveal();
}

/// Piece-first full-stage vertical Source viewer (entry file selected, std/packs collapsed).
pub fn scene_source_view(s: &mut DeskState) {
    scene_default(s);
    s.shell.stage = Stage::Source;
    s.shell.source_tab = SourceTab::Source;
}

/// `Ctrl+K` Piece Switcher modal + grouped Library sidebar drawer open.
pub fn scene_switcher(s: &mut DeskState) {
    scene_default(s);
    s.library.drawer_open = true;
    s.library.open_picker();
}

fn apply_active_meters(s: &mut DeskState) {
    s.transport.playing = true;
    s.telemetry.playing = 1;
    s.telemetry.cpu_load_permille = 248;
    s.telemetry.peak_load_permille = 312;
    s.telemetry.master_peak_l = 0.86;
    s.telemetry.master_peak_r = 0.83;
    let peaks_l = [0.82, 0.74, 0.68, 0.79, 0.84, 0.62, 0.71, 0.66];
    let peaks_r = [0.78, 0.71, 0.72, 0.76, 0.81, 0.59, 0.69, 0.64];
    for i in 0..s.telemetry.strip_peak_l.len() {
        s.telemetry.strip_peak_l[i] = peaks_l[i % peaks_l.len()];
        s.telemetry.strip_peak_r[i] = peaks_r[i % peaks_r.len()];
    }
}

fn seed_demo_cpu_and_freeze(s: &mut DeskState) {
    for (i, st) in s.strips.iter().enumerate() {
        let base_cpu = if st.is_bus {
            1.4 + (i % 4) as f32 * 0.6
        } else {
            2.2 + ((i * 7) % 14) as f32 * 0.9
        };
        if let Some(&first_nid) = st.chain_nodes.first() {
            s.node_cpu_pct.insert(first_nid, base_cpu);
        }
    }
    if let Some(tr) = s.document.topology.tracks.get(2) {
        s.freeze_states
            .insert(tr.track_id.clone(), FreezeStatus::Frozen);
    }
}

fn seed_demo_collab_if_empty(s: &mut DeskState) {
    if s.notes.is_empty() {
        s.notes.push(NoteRecord {
            ulid: "01JDESKSCENE00000000000001".into(),
            base_revision: s.document.revision,
            section: s.active_section().map(|sec| sec.id.clone()),
            span: s.active_section().map(|sec| sec.span),
            part_id: Some(s.selected_track_name().to_owned()),
            body: "Open the upper chord voicing on beat 2 so the lead lift breathes cleanly."
                .into(),
            attached_changes: Vec::new(),
        });
    }
    if s.requests.is_empty() {
        s.requests.push(RequestRecord {
            blind: false,
            ulid: "01JDESKSCENE00000000000002".into(),
            base_revision: s.document.revision,
            prompt: "Chorus rhythm crunch vs clean headroom?".into(),
            candidates: vec![
                RequestCandidate {
                    id: "A".into(),
                    label: "A: Clean (-9.6 LUFS)".into(),
                    audio_path: None,
                    recommended: false,
                },
                RequestCandidate {
                    id: "B".into(),
                    label: "B: Crunch 54% (-9.4 LUFS)".into(),
                    audio_path: None,
                    recommended: true,
                },
            ],
        });
    }
}
