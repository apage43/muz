//! Deterministic named scenes for `AppSpec::scenes` and `mz desk --check-render --scene <name>`.

use crate::state::{AbxSide, DeskPanels, DeskState, DockMode, RailTab, SourceTab};
use muz_proto::{NoteRecord, RequestCandidate, RequestRecord, SketchCoordinateSpace};
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};

pub const SCENES: &[(&str, fn(&mut DeskState))] = &[
    ("default", scene_default),
    ("playing-meters", scene_playing_meters),
    ("mix-view", scene_mix_view),
    ("signal-flow", scene_signal_flow),
    ("sketch-keys", scene_sketch_keys),
    ("review-abx", scene_review_abx),
    ("source-view", scene_source_view),
    ("switcher", scene_switcher),
    // Backwards-compatible aliases
    ("sketch-chord", scene_sketch_keys),
    ("collab-abx", scene_review_abx),
];

pub fn apply_scene(state: &mut DeskState, name: &str) -> bool {
    if let Some((_, f)) = SCENES.iter().find(|(n, _)| *n == name) {
        // Synthetic scenes must never mutate `.muzdesk/` on disk.
        state.project_root = None;
        f(state);
        state.sync_live_bindings();
        true
    } else {
        false
    }
}

/// Calm Listen-first landing view: ALL studio drawers collapsed, spacious arrangement canvas.
pub fn scene_default(s: &mut DeskState) {
    s.panels = DeskPanels::default();
    s.qwerty_armed = false;
    s.dock_mode = DockMode::ChannelStrips;
    s.rail_tab = RailTab::Overview;
    s.source_tab = SourceTab::Source;
    s.selected_flow_node = None;
    s.library.close_picker();
    s.library.drawer_open = false;
    if let Some(sec) = s
        .topology
        .spine
        .sections
        .iter()
        .find(|sec| sec.id.starts_with("chorus"))
        .cloned()
    {
        s.seek_to_tick(ScoreTick(sec.span.start.0 + CANONICAL_PPQ * 2));
        s.reseed_sketch_for_section(&sec);
    }
    seed_demo_collab_if_empty(s);
}

/// Listen-first view during active playback with live master & track stereo meters.
pub fn scene_playing_meters(s: &mut DeskState) {
    scene_default(s);
    apply_active_meters(s);
    s.last_status = format!("Playing {} @ {}", s.topology.piece_name, s.playhead_bar_beat());
}

/// Explicit Mix drawer open (Channel Strips + live vertical meters + faders).
pub fn scene_mix_view(s: &mut DeskState) {
    scene_playing_meters(s);
    s.panels.mix = true;
    s.dock_mode = DockMode::ChannelStrips;
}

/// Explicit Signal Flow DAG open inside Mix drawer with Device Parameter Inspector focused.
pub fn scene_signal_flow(s: &mut DeskState) {
    scene_playing_meters(s);
    s.panels.mix = true;
    s.dock_mode = DockMode::SignalFlow;
    if let Some(st) = s.strips.get(1) {
        s.selected_flow_node = Some(st.node_id);
    }
}

/// Explicit FormSpine Sketch Roll + `muz-kb` QWERTY Keys dock open together.
pub fn scene_sketch_keys(s: &mut DeskState) {
    scene_default(s);
    s.panels.sketch = true;
    s.panels.keys = true;
    s.qwerty_armed = true;
    s.switch_sketch_space(SketchCoordinateSpace::ChordDegree);
    if let Some(sec) = s
        .topology
        .spine
        .sections
        .iter()
        .find(|sec| sec.id.starts_with("chorus"))
        .cloned()
    {
        s.set_loop_span(Some(TickSpan {
            start: sec.span.start,
            end: ScoreTick(sec.span.start.0 + sec.meter.bar_ticks().0 * 2),
        }));
    }
    s.keyboard.set_external_note(64, true);
    s.keyboard.set_external_note(67, true);
    s.keyboard.set_external_note(71, true);
}

/// Explicit Notes & Review drawer open with active A/B/X comparison and staged change card.
pub fn scene_review_abx(s: &mut DeskState) {
    scene_default(s);
    s.panels.review = true;
    s.rail_tab = RailTab::Overview;
    s.abx.compare_active = true;
    s.abx.clips_loaded = true;
    s.switch_abx(AbxSide::X);
    s.toggle_abx_reveal();
    if !s.strips.is_empty() && !s.strips[0].params.is_empty() {
        s.set_strip_param_norm(0, 0, 0.72, true);
    }
}

/// Explicit `.mz` Source & CST viewer drawer open.
pub fn scene_source_view(s: &mut DeskState) {
    scene_default(s);
    s.panels.source = true;
    s.source_tab = SourceTab::Source;
}

/// `Ctrl+K` Piece Switcher modal + grouped Library sidebar drawer open.
pub fn scene_switcher(s: &mut DeskState) {
    scene_default(s);
    s.library.drawer_open = true;
    s.library.open_picker();
}

fn apply_active_meters(s: &mut DeskState) {
    s.playing = true;
    s.telemetry.playing = 1;
    s.telemetry.cpu_load_permille = 142;
    s.telemetry.master_peak_l = 0.86;
    s.telemetry.master_peak_r = 0.83;
    let peaks_l = [0.82, 0.74, 0.68, 0.79, 0.84, 0.62];
    let peaks_r = [0.78, 0.71, 0.72, 0.76, 0.81, 0.59];
    for i in 0..peaks_l.len().min(s.telemetry.strip_peak_l.len()) {
        s.telemetry.strip_peak_l[i] = peaks_l[i];
        s.telemetry.strip_peak_r[i] = peaks_r[i];
    }
}

fn seed_demo_collab_if_empty(s: &mut DeskState) {
    if s.notes.is_empty() {
        s.notes.push(NoteRecord {
            ulid: "01JDESKSCENE00000000000001".into(),
            base_revision: s.revision,
            section: s.active_section().map(|sec| sec.id.clone()),
            span: Some(s.sketch.span),
            part_id: Some(s.sketch.part_id.clone()),
            body: "Open the upper chord voicing on beat 2 so the vocal lift breathes cleanly."
                .into(),
            attached_changes: Vec::new(),
        });
    }
    if s.requests.is_empty() {
        s.requests.push(RequestRecord {
            ulid: "01JDESKSCENE00000000000002".into(),
            base_revision: s.revision,
            prompt: "Chorus guitar crunch vs clean headroom?".into(),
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
