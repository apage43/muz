//! Calm, progressive-disclosure shell for `mz desk`.
//!
//! Layout grammar:
//! - Top bar (`48–54px`): Library & Piece · Tactile Transport + big clock + live status ·
//!   Explicit workspace tabs (`Mix`, `Flow`, `Sketch`, `Keys`, `Source`, `Review`).
//! - Center stage: Arrangement (`Timeline`) OR full-stage `Source` with compact Song Map.
//! - Bottom dock: AT MOST ONE of `Mix | Flow | Sketch`, separated by a draggable splitter.
//! - Right rail: AT MOST ONE of `Review | Inspector`.
//! - Optional `Keys` strip (`104–116px`) at bottom of center column.
//! - Persistent `28px` status bar ALWAYS visible at the bottom of the window.
//! - Every panel strictly clipped to its own rect so zero overflow is possible.

pub(crate) mod recovery;

use crate::collab_view::collab_rail;
use crate::keys;
use crate::lanes_view::arrangement_panel;
use crate::mixer_view::{device_inspector_rail, flow_dock_panel, mixer_dock_panel};
use crate::sketch_view::{sketch_panel, sketch_track_picker_overlay};
use crate::source_view::source_stage_view;
use crate::state::{
    AbxSide, BgJobKind, DeskLayout, DeskState, DiagnosticsTab, Dock, PlaybackSourceMode, Rail,
    Stage,
};
use crate::switcher_view::{library_drawer, switcher_overlay};
use crate::theme;
use crate::widgets::{
    self, body_bold, body_text, button, button_cta, button_disabled, close_button, compact_button,
    compact_toggle, control_mono, dot, heading_text, link, meta_bold, meta_mono, meta_text,
    readout_well, status_label, styled_text, tab, tag, toggle,
};
use muz_kb::ui::{StripBindings, StripOptions, view_strip};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use rune::{
    Cursor, Cx, Drag, El, LineCap, Phase, PointerEvent, ScrollSpec, Shape, Tx, canvas, col, el,
    row, text,
};
use std::sync::atomic::Ordering;

/// Top-level `rune` view for `mz desk`.
pub fn desk_view(s: &DeskState, cx: &mut Cx<DeskState>) -> El {
    cx.help_look(theme::help_look());
    let l = s.layout();

    let mut center_col = col()
        .key("center-col")
        .size(l.center_w, l.body_h)
        .clip_rounded(0.0);

    match s.shell.stage {
        Stage::Timeline => {
            let mut arr_box = el()
                .key("arr-stage-wrap")
                .size(l.center_w, l.stage_h)
                .clip_rounded(0.0)
                .child(arrangement_panel(s, &l));

            if let Some(loading_el) = piece_loading_chrome(s, l.center_w) {
                arr_box = arr_box.child(loading_el);
            } else if let Some(notice_el) = playback_notice_chrome(s, l.center_w) {
                arr_box = arr_box.child(notice_el);
            }

            center_col = center_col.child(arr_box);

            if let Some(dock) = s.shell.dock
                && l.dock_h > 0.0
            {
                if l.splitter_h > 0.0 {
                    // Draggable horizontal splitter between Arrangement and bottom dock
                    let avail_h = (l.stage_h + l.dock_h).max(200.0);
                    let init_ratio = s.shell.dock_ratio;
                    center_col = center_col.child(
                        el().key("dock-splitter")
                            .size(l.center_w, l.splitter_h)
                            .center()
                            .cursor(Cursor::ResizeRow)
                            .hover(theme::wash(0.10))
                            .help("Drag to resize panel")
                            .on_drag(
                                move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase
                                {
                                    Phase::Down => d.data = init_ratio,
                                    Phase::Move => {
                                        st.shell.dock_maximized = false;
                                        let next = (d.data - d.dy / avail_h).clamp(0.30, 0.72);
                                        st.shell.dock_ratio = next;
                                        st.sync_live_bindings();
                                    }
                                    Phase::Up if d.cancelled() => {
                                        st.shell.dock_ratio = d.data;
                                        st.sync_live_bindings();
                                    }
                                    Phase::Up => {}
                                },
                            )
                            .child(el().size(42.0, 2.0).radius(1.0).fill(theme::line_strong())),
                    );
                }

                let dock_el = match dock {
                    Dock::Mix => mixer_dock_panel(s, l.center_w, l.dock_h, l.mixer, l.compact),
                    Dock::Flow => flow_dock_panel(s, l.center_w, l.dock_h, l.compact),
                    Dock::Sketch => sketch_panel(s, l.center_w, l.dock_h, l.compact),
                };
                center_col = center_col.child(dock_el);
            }
        }
        Stage::Source => {
            let mut src_box = el()
                .key("source-stage-wrap")
                .size(l.center_w, l.stage_h)
                .clip_rounded(0.0)
                .child(source_stage_view(s, l.center_w, l.stage_h, l.compact));

            if let Some(loading_el) = piece_loading_chrome(s, l.center_w) {
                src_box = src_box.child(loading_el);
            } else if let Some(notice_el) = playback_notice_chrome(s, l.center_w) {
                src_box = src_box.child(notice_el);
            }

            center_col = center_col.child(src_box);
        }
    }

    if s.shell.keys_open && l.keys_h > 0.0 {
        center_col = center_col
            .child(el().h(l.gap))
            .child(keyboard_panel(s, l.center_w, l.keys_h, l.compact));
    }

    let mut body_row = row()
        .key("desk-body")
        .size(l.vw, l.vh - l.bar_h - l.status_h)
        .padding(l.pad)
        .gap(l.gap)
        .clip_rounded(0.0);

    if s.library.drawer_open && l.drawer_w > 0.0 {
        body_row = body_row.child(library_drawer(s, l.drawer_w, l.body_h, l.compact));
    }
    body_row = body_row.child(center_col);

    if let Some(rail) = s.shell.rail
        && l.right_w > 0.0
    {
        match rail {
            Rail::Review => {
                body_row = body_row.child(collab_rail(s, l.right_w, l.body_h, l.compact));
            }
            Rail::Inspector => {
                body_row = body_row.child(device_inspector_rail(s, l.right_w, l.body_h, l.compact));
            }
        }
    }

    let mut root = col()
        .key("desk-root")
        .w_full()
        .h_full()
        .fill(theme::bg())
        .cursor(Cursor::Default)
        .clip_rounded(0.0)
        .on_layout_tx(|st: &mut DeskState, r: [f32; 4], tx: &mut Tx| {
            let mut changed = false;
            let tree_focused = tx.focused() == Some(crate::library_tree::LIBRARY_TREE_KEY);
            if st.library.tree_focused != tree_focused {
                st.library.tree_focused = tree_focused;
                changed = true;
            }
            if let Some(row_key) = st.library.pending_scroll_row_key.take() {
                tx.scroll_into_view_in(crate::library_tree::LIBRARY_TREE_KEY, row_key);
            }
            if std::mem::take(&mut st.library.pending_blur_after_open)
                && tx.focused() == Some(crate::library_tree::LIBRARY_TREE_KEY)
            {
                tx.blur();
                st.library.tree_focused = false;
                changed = true;
            }
            if r[2] > 100.0
                && r[3] > 100.0
                && ((st.viewport.0 - r[2]).abs() > 0.5 || (st.viewport.1 - r[3]).abs() > 0.5)
            {
                st.viewport = (r[2], r[3]);
                st.sync_live_bindings();
                changed = true;
            }
            if !changed {
                tx.live_only();
            }
        })
        .on_key_up(keys::on_key_up)
        .child(top_transport_bar(s, &l))
        .child(body_row)
        .child(persistent_status_bar(s, &l));

    if let Some(modal) = switcher_overlay(s) {
        root = root.child(modal);
    }
    if let Some(track_picker) = sketch_track_picker_overlay(s) {
        root = root.child(track_picker);
    }
    if s.shell.show_engine_popover {
        root = root.child(engine_popover(s, &l));
    }
    if s.shell.show_diagnostics_popover {
        root = root.child(diagnostics_popover(s, &l));
    }
    if s.shell.show_shortcuts_popup {
        root = root.child(shortcuts_overlay());
    }
    if let Some(review) = s.edits.scope_reviews.front() {
        root = root.child(scope_overlay(review));
    }
    root
}

/// Shared `Auto | Live | Bounce` segmented control used in the `Mix` dock header
/// and the status-bar `Engine ▾` popover.
pub fn playback_source_selector(s: &DeskState, key_prefix: &str, tight: bool) -> El {
    let seg = |mode: PlaybackSourceMode, id_suffix: &str, lbl: &str, tip: &str| {
        let active = s.transport.playback_source_mode == mode;
        let active_fill = if mode == PlaybackSourceMode::Bounce {
            theme::frozen()
        } else {
            theme::accent()
        };
        row()
            .key(format!("{key_prefix}-{id_suffix}"))
            .h(24.0)
            .px(if tight { 5.0 } else { 8.0 })
            .items_center()
            .justify_center()
            .radius(4.0)
            .fill(if active { active_fill } else { theme::raised() })
            .border(
                1.0,
                if active {
                    active_fill
                } else {
                    theme::line_strong()
                },
            )
            .hover(theme::hover())
            .press(theme::press())
            .cursor(Cursor::Default)
            .help(tip)
            .on_press(move |st: &mut DeskState| st.set_playback_source_mode(mode))
            .child(widgets::control_text(
                lbl,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    row()
        .key(format!("{key_prefix}-group"))
        .items_center()
        .gap(2.0)
        .child(seg(
            PlaybackSourceMode::Auto,
            "auto",
            "Auto",
            "Auto: play live synthesis and switch to cached bounces when requested",
        ))
        .child(seg(
            PlaybackSourceMode::Live,
            "live",
            "Live",
            "Live: always play real-time synthesis directly",
        ))
        .child(seg(
            PlaybackSourceMode::Bounce,
            "bounce",
            "Bounce",
            "Bounce: play an offline cached audio bounce for glitch-free listening",
        ))
}

/// Non-blocking playback prompts for audio underruns and stale bounces.
fn playback_notice_chrome(s: &DeskState, stage_w: f32) -> Option<El> {
    let pill_max_w = (stage_w - 24.0).clamp(220.0, 480.0);
    let compact = pill_max_w < 340.0;

    if s.bounce_mix_stale {
        return Some(
            row()
                .key("bounce-stale-wrap")
                .pin(Some(0.0), Some(0.0), None, Some(8.0))
                .justify_center()
                .child(
                    row()
                        .key("bounce-stale-prompt")
                        .max_w(pill_max_w)
                        .px(if compact { 8.0 } else { 12.0 })
                        .py(5.0)
                        .gap(if compact { 6.0 } else { 8.0 })
                        .items_center()
                        .radius(999.0)
                        .fill(theme::panel())
                        .border(1.5, theme::frozen())
                        .child(dot(6.0, theme::frozen()))
                        .child(meta_bold("Mix edited", theme::text()).min_w(0.0).truncate())
                        .child(
                            compact_button(
                                "bounce-refresh-btn",
                                if compact { "Update" } else { "Update bounce" },
                                "Re-render the cached bounce to include your latest mix edits",
                            )
                            .h(22.0)
                            .px(7.0)
                            .fill(theme::frozen_fill())
                            .border(1.0, theme::frozen())
                            .on_press(|st: &mut DeskState| st.refresh_bounce_for_mix()),
                        )
                        .child(
                            link(
                                "bounce-back-live",
                                if compact { "Live" } else { "Back to live" },
                                "Switch back to real-time live playback",
                            )
                            .on_press(|st: &mut DeskState| st.return_to_live_playback()),
                        ),
                ),
        );
    }

    if s.suggest_bounce_prompt {
        return Some(
            row()
                .key("underrun-bounce-prompt")
                .pin(None, None, Some(10.0), Some(10.0))
                .max_w(pill_max_w)
                .h(32.0)
                .px(if compact { 8.0 } else { 12.0 })
                .gap(if compact { 6.0 } else { 8.0 })
                .items_center()
                .radius(999.0)
                .fill(theme::panel())
                .border(1.5, theme::warn())
                .child(dot(6.0, theme::warn()))
                .child(
                    meta_bold("Audio dropouts", theme::text())
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    compact_button(
                        "underrun-use-bounce",
                        "Use Bounce",
                        "Render and play a cached offline bounce for dropout-free listening",
                    )
                    .h(22.0)
                    .px(7.0)
                    .fill(theme::frozen_fill())
                    .border(1.0, theme::frozen())
                    .on_press(|st: &mut DeskState| {
                        st.set_playback_source_mode(PlaybackSourceMode::Bounce);
                    }),
                )
                .child(
                    link(
                        "underrun-dismiss",
                        "Dismiss",
                        "Keep live playback and dismiss this notice",
                    )
                    .on_press(|st: &mut DeskState| st.dismiss_bounce_prompt()),
                ),
        );
    }

    None
}

/// Unified loading chrome shared across `Stage::Timeline` and `Stage::Source`.
///
/// - For compatible gapless A/B switches (`is_compatible_switch`), renders a non-blocking
///   top-of-stage pill WITHOUT dimming the stage so audio and arrangement stay unobstructed.
/// - For incompatible or initial piece loads, renders a width-capped loading card (`<= 480px`)
///   with a working `Cancel` button.
fn piece_loading_chrome(s: &DeskState, stage_w: f32) -> Option<El> {
    let (target_name, phase_msg) = s.piece_loading_summary()?;
    let compiling_new = s.loading_piece_label.is_some();
    let (prev_label, _) = s.library.target_display(
        s.document.compile_target_path.as_deref(),
        &s.document.topology.piece_name,
    );

    // Compatible gapless A/B switch: crisp non-blocking top pill, NO dimming scrim!
    if s.is_compatible_switch && s.pending_switch_target.is_some() {
        let msg = if !prev_label.is_empty() && prev_label != target_name {
            format!("Hearing {prev_label} · loading {target_name}…")
        } else {
            format!("Loading {target_name}…")
        };
        let pill_max_w = (stage_w - 24.0).clamp(220.0, 480.0);
        return Some(
            row()
                .key("piece-gapless-wrap")
                .pin(Some(0.0), Some(0.0), None, Some(8.0))
                .justify_center()
                .child(
                    row()
                        .key("piece-gapless-pill")
                        .max_w(pill_max_w)
                        .px(12.0)
                        .py(6.0)
                        .gap(8.0)
                        .items_center()
                        .radius(999.0)
                        .fill(theme::panel())
                        .border(1.5, theme::accent())
                        .child(dot(7.0, theme::ok()))
                        .child(
                            meta_bold(&msg, theme::text())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&msg),
                        )
                        .child(
                            compact_button(
                                "loading-cancel-btn",
                                "Cancel",
                                "Cancel this switch and stay on the current piece",
                            )
                            .h(22.0)
                            .px(7.0)
                            .on_press(|st: &mut DeskState| st.cancel_piece_switch()),
                        ),
                ),
        );
    }

    // Incompatible or initial piece load: width-capped loading card + Cancel + Play when ready
    let show_old_note = compiling_new
        && !prev_label.is_empty()
        && prev_label != target_name
        && !s.document.topology.tracks.is_empty();
    let subtitle = if show_old_note {
        format!("{phase_msg} · Previous piece ({prev_label}) is paused until ready")
    } else {
        phase_msg.to_owned()
    };
    let card_max_w = (stage_w - 32.0).clamp(240.0, 480.0);

    let mut actions = row().items_center().gap(6.0);
    if s.transport.play_when_ready {
        actions = actions.child(
            row()
                .px(8.0)
                .py(3.0)
                .radius(4.0)
                .fill(theme::ok())
                .child(meta_mono("▶ Will play when ready", theme::well())),
        );
    } else {
        actions = actions.child(
            compact_button(
                "loading-queue-play",
                "Play when ready",
                "Queue playback to start automatically as soon as loading finishes",
            )
            .on_press(|st: &mut DeskState| st.play()),
        );
    }
    actions = actions.child(
        compact_button(
            "loading-cancel-btn",
            "Cancel",
            "Cancel this piece switch and restore the previous piece",
        )
        .on_press(|st: &mut DeskState| st.cancel_piece_switch()),
    );

    let card = col()
        .key("piece-loading-banner")
        .max_w(card_max_w)
        .px(14.0)
        .py(11.0)
        .gap(8.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.5, theme::accent())
        .clip_rounded(8.0)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(dot(8.0, theme::accent()))
                .child(
                    heading_text(format!("Switching to {target_name}"))
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(format!("Switching to {target_name}")),
                ),
        )
        .child(
            text(subtitle)
                .font(theme::type_meta())
                .color(theme::dim())
                .wrap()
                .w_full()
                .min_w(0.0),
        )
        .child(row().w_full().justify_end().child(actions));

    Some(
        el().key("piece-loading-overlay")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(if compiling_new {
                theme::shade(0.45)
            } else {
                theme::shade(0.22)
            })
            .center()
            .child(card),
    )
}

// ============================================================================
// 1. Calm Top Bar: Library & Piece · Transport & Clock · Workspace Tabs
// ============================================================================

fn top_transport_bar(s: &DeskState, l: &DeskLayout) -> El {
    let compact = l.compact;
    let vw = l.vw;
    let narrow = vw < 1100.0;
    let ultra_narrow = vw < 940.0;
    let meter = s.active_meter();
    let tempo_lbl = s.active_tempo_label();
    let active_sec = s
        .active_section()
        .map(|sec| s.humanized_section_name(&sec.id))
        .unwrap_or_else(|| "Intro".into());
    let active_chord_raw = s.active_chord_label();
    let active_chord = if active_chord_raw == "—" {
        s.keyboard.guide.key_label()
    } else {
        active_chord_raw
    };

    let missing_vocals = s.vocals.missing_phrases();
    let has_vocal_chip = s.vocal_progress.is_some() || missing_vocals > 0;
    let has_update_chip = s.document.pending_workspace.is_some();
    let has_abx_chip = s.abx.compare_active;
    let has_qwerty_chip = s.qwerty_armed && !s.shell.keys_open && vw >= 1060.0;
    let transient_count = usize::from(has_vocal_chip)
        + usize::from(has_update_chip)
        + usize::from(has_abx_chip)
        + usize::from(has_qwerty_chip);
    let has_transient_chips = transient_count > 0;

    // Width-tiered progressive shedding so workspace tabs NEVER clip at 800..=1920px:
    // 1. Shed `top-live-lyric` below 1640px (or when transient chips are visible)
    // 2. Shed meter/BPM context pill below 1480px (or when transient chips are visible)
    // 3. Shed seconds readout below 1360px (or when transient chips are visible)
    // 4. Shed section/chord context below 1160px (or below 1380px with transient chips)
    // 5. Condense transient chips below 1520px; shed master mini below 1000px / Follow below 920px
    let show_lyric = s.vocals.has_lyrics()
        && vw >= 1640.0
        && ((!has_abx_chip && transient_count <= 1) || vw >= 1920.0);
    let show_meter_bpm = vw >= 1480.0 && !has_transient_chips;
    let show_secs = vw >= 1360.0 && !has_transient_chips;
    let show_context = vw >= 1160.0
        && match transient_count {
            0 => true,
            1 => vw >= 1380.0,
            _ => vw >= 1600.0,
        };
    let show_master_mini = vw >= 1000.0
        && match transient_count {
            0 => true,
            1 => vw >= 1140.0,
            _ => vw >= 1220.0,
        };
    let show_follow = vw >= 920.0;
    let compact_chips = if transient_count >= 2 {
        vw < 1780.0
    } else {
        vw < 1520.0
    };

    // ---- Left Zone: Library toggle + Piece Switcher ----
    let library_btn = toggle(
        "toggle-library",
        if ultra_narrow { "Lib" } else { "Library" },
        s.library.drawer_open,
        theme::accent(),
        theme::well(),
        "Toggle piece library sidebar",
    )
    .px(if ultra_narrow { 7.0 } else { 10.0 })
    .help_keys(["Ctrl", "B"])
    .on_press(|st: &mut DeskState| st.toggle_library_drawer());

    let loading_summary = s.piece_loading_summary();
    let is_loading_piece = loading_summary.is_some();
    let is_initial_scan =
        !is_loading_piece && s.library_scanning && s.document.compile_target_path.is_none();
    let (active_label, active_help) = s.library.target_display(
        s.document.compile_target_path.as_deref(),
        &s.document.topology.piece_name,
    );
    let piece_label = match &loading_summary {
        Some((lbl, _)) if s.recovery.status.defers_source() => format!("Waiting to load {lbl}…"),
        Some((lbl, _)) if s.loading_piece_label.is_some() => format!("Compiling {lbl}…"),
        Some((lbl, _)) => format!("Loading {lbl}…"),
        None if is_initial_scan => "Scanning library…".to_owned(),
        None => active_label,
    };
    let piece_max_w = if ultra_narrow {
        92.0
    } else if narrow {
        124.0
    } else if compact {
        164.0
    } else {
        228.0
    };
    let piece_btn = row()
        .key("piece-switcher-btn")
        .items_center()
        .gap(5.0)
        .px(if narrow { 7.0 } else { 10.0 })
        .h(28.0)
        .max_w(piece_max_w)
        .radius(6.0)
        .fill(if is_loading_piece || is_initial_scan {
            theme::accent_fill()
        } else {
            theme::raised()
        })
        .border(
            1.0,
            if is_loading_piece || is_initial_scan {
                theme::accent()
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(match &loading_summary {
            Some((lbl, phase)) => format!("Switching to {lbl}: {phase}"),
            None if is_initial_scan => "Scanning library folders for .mz pieces…".to_owned(),
            None => active_help,
        })
        .help_keys(["Ctrl", "K"])
        .on_press(|st: &mut DeskState| st.library.toggle_picker())
        .children((is_loading_piece || is_initial_scan).then(|| dot(6.0, theme::accent())))
        .child(
            styled_text(&piece_label, theme::type_heading(), theme::text())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&piece_label),
        )
        .child(meta_text("▾", theme::dim()));

    let left_group = row()
        .items_center()
        .gap(if narrow {
            4.0
        } else if compact {
            6.0
        } else {
            8.0
        })
        .child(library_btn)
        .child(piece_btn);

    // ---- Center Zone: Rewind, Play/Pause, Loop, Big Clock, Readout, Master Meter ----
    let ink = theme::text();
    let home_icon = Shape::new()
        .line([2.0, 2.0], [2.0, 12.0], 1.5, LineCap::Butt, ink)
        .fill(vec![[4.0, 7.0], [12.0, 2.0], [12.0, 12.0]], ink);
    let home_btn = widgets::compact_button_with_content(
        "transport-home",
        canvas(home_icon).size(14.0, 14.0),
        "Jump to bar 1",
    )
    .size(28.0, 28.0)
    .px(0.0)
    .help_keys(["Home"])
    .on_press(|st: &mut DeskState| st.jump_home());

    let play_btn = if let Some((target, phase)) = &loading_summary
        && !s.is_compatible_switch
    {
        let lbl = if s.transport.play_when_ready {
            "Queued"
        } else {
            "Loading…"
        };
        let tip = if s.transport.play_when_ready {
            format!("Queued to play {target} once ready ({phase}) — click or press Space to cancel")
        } else {
            format!(
                "{target} is still loading ({phase}) — click or press Space to play automatically when ready"
            )
        };
        toggle(
            "transport-play",
            lbl,
            s.transport.play_when_ready,
            theme::ok(),
            theme::well(),
            tip,
        )
        .px(if ultra_narrow { 7.0 } else { 10.0 })
        .border(
            1.0,
            if s.transport.play_when_ready {
                theme::ok()
            } else {
                theme::accent()
            },
        )
        .help_keys(["Space"])
        .on_press(|st: &mut DeskState| st.toggle_play())
    } else {
        toggle(
            "transport-play",
            if s.transport.playing { "Pause" } else { "Play" },
            s.transport.playing,
            theme::ok(),
            theme::well(),
            if s.transport.playing {
                "Pause playback"
            } else {
                "Start playback"
            },
        )
        .px(if ultra_narrow { 7.0 } else { 10.0 })
        .help_keys(["Space"])
        .on_press(|st: &mut DeskState| st.toggle_play())
    };

    let loop_btn = toggle(
        "transport-loop",
        "Loop",
        s.transport.looping,
        theme::playhead(),
        theme::well(),
        if s.transport.looping {
            "Turn loop playback off"
        } else {
            "Loop active selection or section"
        },
    )
    .px(if ultra_narrow { 7.0 } else { 10.0 })
    .help_keys(["L"])
    .on_press(|st: &mut DeskState| st.toggle_loop());

    let follow_btn = show_follow.then(|| {
        toggle(
            "transport-follow",
            "Follow",
            s.transport.follow_playhead,
            theme::accent(),
            theme::well(),
            "Follow playhead during playback (F)",
        )
        .px(if narrow { 7.0 } else { 10.0 })
        .help_keys(["F"])
        .on_press(|st: &mut DeskState| st.toggle_follow_playhead())
    });

    let clock_box = readout_well()
        .h(32.0)
        .px(if ultra_narrow { 7.0 } else { 10.0 })
        .help("Current bar, beat, and elapsed time")
        .child(
            text("000:0.0")
                .font(theme::type_clock())
                .color(theme::playhead())
                .live_text(&s.live.clock_text),
        )
        .children(show_secs.then(|| el().size(1.0, 14.0).fill(theme::line())))
        .children(show_secs.then(|| {
            text("000.00s")
                .font(theme::type_meta_mono())
                .color(theme::dim())
                .live_text(&s.live.secs_text)
        }));

    let mut center_group = row()
        .items_center()
        .gap(if narrow {
            4.0
        } else if compact {
            5.0
        } else {
            7.0
        })
        .min_w(0.0)
        .clip_rounded(0.0)
        .child(home_btn)
        .child(play_btn)
        .child(loop_btn)
        .children(follow_btn)
        .child(clock_box);

    if show_context {
        // Plain borderless musical readout (NOT a button!)
        let context_readout = row()
            .items_center()
            .gap(5.0)
            .px(3.0)
            .cursor(Cursor::Default)
            .help("Current section, chord, time signature, and tempo")
            .child(
                body_bold(&active_sec, theme::text())
                    .max_w(if compact { 88.0 } else { 144.0 })
                    .truncate()
                    .help_when_truncated(&active_sec),
            )
            .child(meta_text("·", theme::faint()))
            .child(body_bold(&active_chord, theme::dim()))
            .children(show_meter_bpm.then(|| meta_text("·", theme::faint())))
            .children(show_meter_bpm.then(|| {
                meta_mono(
                    format!("{}/{} {tempo_lbl}", meter.beats, meter.unit),
                    theme::dim(),
                )
            }));
        center_group = center_group.child(context_readout);
    }

    if show_lyric {
        let lyric_w = if vw >= 1760.0 && !has_transient_chips {
            208.0
        } else {
            156.0
        };
        center_group = center_group.child(
            row()
                .key("top-live-lyric")
                .items_center()
                .w(lyric_w)
                .h(24.0)
                .px(4.0)
                .clip_rounded(0.0)
                .cursor(Cursor::Default)
                .help("Words sung at the playhead (lead vocal track priority)")
                .child(
                    text("")
                        .w((lyric_w - 8.0).max(40.0))
                        .font(theme::type_meta())
                        .color(theme::accent())
                        .truncate_fade()
                        .live_text(&s.live.lyric_text),
                ),
        );
    }

    if show_master_mini {
        let master_mini = col()
            .key("top-master-meter")
            .px(6.0)
            .h(28.0)
            .justify_center()
            .gap(2.0)
            .radius(6.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .cursor(Cursor::Default)
            .help("Live stereo master output meter")
            .child(
                s.live
                    .master_bar_l
                    .horizontal_el(l.top_master_w, 4.0, theme::bg()),
            )
            .child(
                s.live
                    .master_bar_r
                    .horizontal_el(l.top_master_w, 4.0, theme::bg()),
            );
        center_group = center_group.child(master_mini);
    }

    if has_qwerty_chip {
        center_group = center_group.child(
            compact_button(
                "top-qwerty-armed",
                if compact_chips {
                    "Keys (Esc)"
                } else {
                    "Keys armed (Esc)"
                },
                "Computer keyboard note audition is armed — press Esc or click to disarm",
            )
            .h(28.0)
            .px(if compact_chips { 6.0 } else { 9.0 })
            .fill(theme::accent_fill())
            .border(1.0, theme::accent())
            .on_press(|st: &mut DeskState| {
                st.qwerty_armed = false;
                st.panic_audition();
                st.set_status("Computer keyboard disarmed · all notes off");
            }),
        );
    }

    if let Some(progress) = &s.vocal_progress {
        let count = format!("{}/{}", progress.ready, progress.total);
        let clock = progress.clock();
        let label = if progress.total == 0 {
            format!("♪ {clock}")
        } else if narrow {
            format!("{}%", progress.ready * 100 / progress.total)
        } else if compact_chips {
            format!("♪ {count}")
        } else {
            format!("♪ {count} · {clock}")
        };
        let width = if narrow {
            34.0
        } else if compact_chips {
            62.0
        } else {
            111.0
        };
        let fill = width * progress.ready as f32 / progress.total.max(1) as f32;
        let tip = format!(
            "{}\n{} phrases overall · {}",
            progress.detail(),
            count,
            s.vocals.backend_label
        );
        center_group = center_group.child(
            col()
                .key("top-vocal-synth")
                .h(28.0)
                .px(5.0)
                .gap(2.0)
                .center()
                .radius(5.0)
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .help(tip)
                .child(meta_bold(label, theme::text()))
                .child(
                    row()
                        .w(width)
                        .h(3.0)
                        .radius(1.5)
                        .fill(theme::well())
                        .child(el().w(fill).h(3.0).radius(1.5).fill(theme::warn())),
                ),
        );
    } else if missing_vocals > 0 {
        let lbl = if compact_chips {
            format!("♪ {missing_vocals}")
        } else {
            format!("♪ Synthesize {missing_vocals}")
        };
        let tip = format!(
            "Synthesize {missing_vocals} uncached vocal phrase(s) via {}",
            s.vocals.backend_label
        );
        center_group = center_group.child(
            compact_button("top-vocal-synth", lbl, tip)
                .h(28.0)
                .px(if compact_chips { 6.0 } else { 9.0 })
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .on_press(|st: &mut DeskState| st.synthesize_vocals(false)),
        );
    }

    if has_update_chip {
        center_group = center_group.child(
            button_cta(
                "rev-ready-switch",
                if compact_chips {
                    "Update"
                } else {
                    "Update available"
                },
                "Switch to newly compiled source changes",
            )
            .px(if compact_chips { 7.0 } else { 10.0 })
            .on_press(|st: &mut DeskState| st.apply_pending_workspace()),
        );
    }

    if has_abx_chip && vw >= 940.0 {
        let abx_mini = |side: AbxSide| {
            let active = s.abx.active == side;
            compact_toggle(
                format!("top-abx-{}", side.label()),
                side.label(),
                active,
                format!("Listen to candidate {}", side.label()),
            )
            .px(if compact_chips { 5.0 } else { 7.0 })
            .on_press(move |st: &mut DeskState| st.switch_abx(side))
        };
        let mut abx_pill = row()
            .key("top-abx-pill")
            .items_center()
            .gap(3.0)
            .px(if compact_chips { 5.0 } else { 6.0 })
            .h(28.0)
            .radius(6.0)
            .fill(theme::ok_fill())
            .border(1.0, theme::ok());

        if !compact_chips {
            abx_pill = abx_pill.child(meta_mono("Render", theme::ok()));
        }
        if vw >= 1060.0 {
            abx_pill = abx_pill
                .child(abx_mini(AbxSide::A))
                .child(abx_mini(AbxSide::B))
                .child(abx_mini(AbxSide::X));
        } else {
            abx_pill = abx_pill.child(meta_mono(
                format!("A/B:{}", s.abx.active.label()),
                theme::ok(),
            ));
        }
        abx_pill = abx_pill.child(
            link(
                "top-abx-back",
                if compact_chips {
                    "Live"
                } else {
                    "Back to live"
                },
                "Exit A/B render and return to live engine",
            )
            .on_press(|st: &mut DeskState| st.stop_abx_compare()),
        );
        center_group = center_group.child(abx_pill);
    }

    // ---- Right Zone: Explicit Studio Workspace Tabs (NEVER clips!) ----
    let open_reqs = s.review_badge_count();
    let review_label = if open_reqs > 0 {
        format!("Review ({open_reqs})")
    } else {
        "Review".into()
    };
    let tab_px = if ultra_narrow {
        5.0
    } else if narrow {
        6.0
    } else if compact {
        7.0
    } else {
        8.0
    };

    let right_group = row()
        .items_center()
        .gap(if compact { 2.0 } else { 4.0 })
        .child(
            tab(
                "toggle-mix",
                "Mix",
                s.shell.stage == Stage::Timeline && s.shell.dock == Some(Dock::Mix),
                false,
                "Open channel strip mixer",
            )
            .px(tab_px)
            .help_keys(["2"])
            .on_press(|st: &mut DeskState| st.toggle_mix()),
        )
        .child(
            tab(
                "toggle-flow",
                "Flow",
                s.shell.stage == Stage::Timeline && s.shell.dock == Some(Dock::Flow),
                false,
                "Open signal flow, live CPU, and track freeze",
            )
            .px(tab_px)
            .help_keys(["3"])
            .on_press(|st: &mut DeskState| st.toggle_flow()),
        )
        .child(
            tab(
                "toggle-sketch",
                "Sketch",
                s.shell.stage == Stage::Timeline && s.shell.dock == Some(Dock::Sketch),
                false,
                "Open note sketch workbench",
            )
            .px(tab_px)
            .help_keys(["4"])
            .on_press(|st: &mut DeskState| st.toggle_sketch()),
        )
        .child(
            tab(
                "toggle-keys",
                "Keys",
                s.shell.keys_open,
                false,
                "Open playable keyboard strip",
            )
            .px(tab_px)
            .help_keys(["K"])
            .on_press(|st: &mut DeskState| st.toggle_keys()),
        )
        .child(
            tab(
                "toggle-source",
                "Source",
                s.shell.stage == Stage::Source,
                false,
                "Inspect piece source files",
            )
            .px(tab_px)
            .help_keys(["5"])
            .on_press(|st: &mut DeskState| st.toggle_source()),
        )
        .child(
            tab(
                "toggle-review",
                review_label,
                s.shell.rail == Some(Rail::Review),
                s.has_pending_review_action(),
                if open_reqs > 0 {
                    format!("{open_reqs} unanswered listening request(s)")
                } else {
                    "Open listening notes, requests, and pending edits".into()
                },
            )
            .px(tab_px)
            .help_keys(["6"])
            .on_press(|st: &mut DeskState| st.toggle_review()),
        );

    row()
        .key("top-bar")
        .size(vw, l.bar_h)
        .px(if narrow {
            6.0
        } else if compact {
            8.0
        } else {
            12.0
        })
        .gap(if narrow { 4.0 } else { 8.0 })
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(0.0)
        .child(left_group)
        .child(center_group)
        .child(right_group)
}

// ============================================================================
// 2. Persistent 28px Status Bar + Engine & Diagnostics Popovers
// ============================================================================

fn persistent_status_bar(s: &DeskState, l: &DeskLayout) -> El {
    let compact_cpu = l.vw < 1200.0;
    let narrow = l.vw < 1040.0;

    let left_status = if let Some(err) = &s.error_banner {
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(6.0, theme::bad()))
            .child(
                meta_text(err, theme::bad())
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(err),
            )
            .child(
                link("status-dismiss-err", "Dismiss", "Dismiss this notice")
                    .on_press(|st: &mut DeskState| st.dismiss_error()),
            )
    } else if let Some((lbl, _)) = s.piece_loading_summary() {
        let msg = if s.is_compatible_switch {
            format!("Loading {lbl} in background…")
        } else {
            format!("Loading {lbl}…")
        };
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(6.0, theme::accent()))
            .child(
                meta_text(&msg, theme::accent())
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&msg),
            )
    } else if s.library_scanning
        && (s.document.compile_target_path.is_none() || s.last_status.is_empty())
    {
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(6.0, theme::accent()))
            .child(
                meta_text("Scanning library…", theme::accent())
                    .min_w(0.0)
                    .truncate(),
            )
    } else if let Some(progress) = &s.services.desk_progress {
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(6.0, theme::accent()))
            .child(
                meta_text(progress, theme::accent())
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(progress),
            )
    } else if let Some(progress) = &s.vocal_progress
        && s.active_bg_job()
            .is_some_and(|job| job.kind == BgJobKind::Vocals)
    {
        let detail = progress.detail();
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(6.0, theme::warn()))
            .child(
                meta_text(&detail, theme::text())
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&detail),
            )
            .child(
                link("status-cancel-job", "Cancel", "Cancel vocal synthesis")
                    .on_press(|st: &mut DeskState| st.cancel_bg_job_of_kind(&BgJobKind::Vocals)),
            )
    } else if let Some(stamp) = s.active_bounce_stamp() {
        let detail = format!(
            "#{} · source {} · rev {} · {} pending",
            stamp.id, stamp.source, stamp.revision, stamp.pending
        );
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(dot(
                6.0,
                if s.bounce_mix_stale {
                    theme::warn()
                } else {
                    theme::frozen()
                },
            ))
            .child(
                meta_text(
                    if s.bounce_mix_stale {
                        format!("Bounce out of date · {detail}")
                    } else {
                        format!("Bounce {detail}")
                    },
                    if s.bounce_mix_stale {
                        theme::warn()
                    } else {
                        theme::frozen()
                    },
                )
                .min_w(0.0)
                .truncate(),
            )
            .child(
                link(
                    "status-back-live",
                    "Back to live",
                    "Stop cached bounce and return to live synthesis",
                )
                .on_press(|st: &mut DeskState| st.return_to_live_playback()),
            )
    } else {
        row()
            .grow(1.0)
            .min_w(0.0)
            .items_center()
            .gap(8.0)
            .clip_rounded(0.0)
            .child(
                meta_text(&s.last_status, theme::dim())
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&s.last_status),
            )
            .children(s.active_bg_job().map(|job| {
                let pct = job.progress_pct.load(Ordering::Relaxed);
                let label = if job.prepass.load(Ordering::Relaxed) {
                    "Plugin stems"
                } else {
                    &job.label
                };
                row()
                    .items_center()
                    .gap(6.0)
                    .child(meta_mono(format!("{label} {pct}%"), theme::accent()))
                    .child(
                        link(
                            "status-cancel-job",
                            "Cancel",
                            "Cancel active background job",
                        )
                        .on_press(|st: &mut DeskState| st.cancel_active_bg_job()),
                    )
            }))
    };

    let silent_status = s.silent.then(|| {
        status_label(
            Some(theme::silent_ink()),
            if narrow { "Silent" } else { "No audio output" },
            theme::silent_ink(),
            Some("Running in silent mode without opening an audio device".into()),
        )
    });

    let rev_label = (!narrow).then(|| {
        status_label(
            None,
            format!("Rev {} · {} pending", s.document.revision,s.edits.changes.len()),
            theme::dim(),
            Some(format!("Source {} · store revision {} · {} unapplied edits. Open Engine for playback details.",s.document.source_generation,s.document.revision,s.edits.changes.len())),
        )
    });

    let cpu_color = crate::clock::cpu_load_color(&s.telemetry);
    let cpu_dot = crate::clock::cpu_dot_color(&s.telemetry, s.transport.playing);
    let cpu_placeholder = if compact_cpu {
        "CPU 99.9% · 48k · 0 xr"
    } else {
        "CPU 99.9% (peak 99.9%) · 48000Hz · 0 xruns"
    };
    let cpu_readout = row()
        .key("status-cpu-readout")
        .items_center()
        .gap(5.0)
        .cursor(Cursor::Default)
        .help(
            "Audio engine load: last block % (highest block % over the last 2 s), \
             output sample rate, and buffer dropouts (xruns). Open Flow for per-track CPU.",
        )
        .child(dot(6.0, cpu_dot).live_fill(&s.live.cpu_dot_color))
        .child(
            text(cpu_placeholder)
                .font(theme::type_meta_mono())
                .color(cpu_color)
                .live_text_color(&s.live.cpu_color)
                .live_text(&s.live.cpu_text),
        );

    let loading_bounce = s.loading_bounce_record_id().is_some();
    let bounce_job_pct = s
        .active_bg_job_of_kind(&BgJobKind::Bounce)
        .map(|job| job.progress_pct.load(Ordering::Relaxed));
    let bounce_badge = if let Some(pct) = bounce_job_pct {
        let label = if loading_bounce {
            if narrow {
                "Loading…".to_owned()
            } else {
                "Loading bounce…".to_owned()
            }
        } else if pct == 0 {
            if narrow {
                "Queued".to_owned()
            } else {
                "Bounce queued".to_owned()
            }
        } else if narrow {
            format!("Bounce {pct}%")
        } else {
            format!("Rendering bounce {pct}%")
        };
        Some(
            row()
                .key("status-bounce-badge")
                .h(20.0)
                .px(6.0)
                .gap(5.0)
                .items_center()
                .radius(5.0)
                .fill(theme::frozen_fill())
                .border(1.0, theme::frozen())
                .child(dot(5.0, theme::frozen()))
                .child(meta_mono(label, theme::frozen()))
                .child(
                    link(
                        "status-bounce-cancel",
                        if narrow { "×" } else { "Cancel" },
                        if loading_bounce {
                            "Cancel loading cached bounce"
                        } else {
                            "Cancel active bounce render"
                        },
                    )
                    .on_press(|st: &mut DeskState| st.cancel_bg_job_of_kind(&BgJobKind::Bounce)),
                ),
        )
    } else if s.transport.playback_source_mode == PlaybackSourceMode::Bounce
        || s.active_bounce_record_id().is_some()
    {
        Some(
            row()
                .key("status-bounce-badge")
                .h(20.0)
                .px(7.0)
                .gap(5.0)
                .items_center()
                .radius(5.0)
                .fill(theme::frozen_fill())
                .border(1.0, theme::frozen())
                .hover(theme::hover())
                .press(theme::press())
                .cursor(Cursor::Default)
                .help("Bounce playback active — click to open Engine playback options")
                .on_press(|st: &mut DeskState| {
                    st.shell.show_engine_popover = !st.shell.show_engine_popover;
                    if st.shell.show_engine_popover {
                        st.shell.show_diagnostics_popover = false;
                    }
                })
                .child(dot(5.0, theme::frozen()))
                .child(meta_bold("Bounce", theme::frozen())),
        )
    } else {
        None
    };

    let engine_btn = compact_toggle(
        "status-engine-btn",
        recovery::button_label(s),
        s.shell.show_engine_popover,
        "Engine options, recovery, plugin capture, playback source and daemon controls",
    )
    .h(20.0)
    .px(7.0)
    .on_press(|st: &mut DeskState| {
        st.shell.show_engine_popover = !st.shell.show_engine_popover;
        if st.shell.show_engine_popover {
            st.shell.show_diagnostics_popover = false;
        }
    });

    let gates_job_pct = s
        .active_bg_job_of_kind(&BgJobKind::Gates)
        .map(|job| job.progress_pct.load(Ordering::Relaxed));
    let gates_active =
        s.shell.show_diagnostics_popover && s.shell.diagnostics_tab == DiagnosticsTab::Gates;
    let (gates_lbl, gates_fg, gates_bg, gates_tip) = if let Some(pct) = gates_job_pct {
        (
            if narrow {
                "Gates…".to_owned()
            } else {
                format!("Gates {pct}%")
            },
            theme::accent(),
            theme::accent_fill(),
            "Evaluating score and audio gates… click to inspect".to_owned(),
        )
    } else if let Some(report) = &s.gates_report {
        if report.failed > 0 {
            (
                if narrow {
                    format!("Gates: {}", report.failed)
                } else {
                    format!("Gates: {} fail", report.failed)
                },
                theme::bad(),
                theme::bad_fill(),
                format!(
                    "{} passed, {} failed, {} unverified, {} warnings — click to inspect gates",
                    report.passed, report.failed, report.unverified, report.warnings
                ),
            )
        } else if report.unverified > 0 {
            (
                if narrow {
                    format!("Gates ?{}", report.unverified)
                } else {
                    format!("Gates: {} unverified", report.unverified)
                },
                theme::warn(),
                theme::warn_fill(),
                format!(
                    "{} checks lack inputs. Click to inspect gates",
                    report.unverified
                ),
            )
        } else if report.warnings > 0 {
            (
                if narrow {
                    format!("Gates !{}", report.warnings)
                } else {
                    format!("Gates: {} warn", report.warnings)
                },
                theme::warn(),
                theme::warn_fill(),
                format!(
                    "{} passed, {} warnings — click to inspect gates",
                    report.passed, report.warnings
                ),
            )
        } else if s.gates_stale {
            (
                "Gates*".to_owned(),
                theme::warn(),
                theme::warn_fill(),
                "Gates report is out of date with current edits — click to re-run".to_owned(),
            )
        } else {
            (
                "Gates ✓".to_owned(),
                theme::ok(),
                theme::ok_fill(),
                format!("All {} gate(s) passed — click to inspect", report.passed),
            )
        }
    } else {
        (
            "Gates".to_owned(),
            theme::dim(),
            theme::raised(),
            "Open Gates inspector to check score and audio rules".to_owned(),
        )
    };
    let gates_badge = row()
        .key("status-gates-btn")
        .h(20.0)
        .px(7.0)
        .gap(4.0)
        .items_center()
        .radius(5.0)
        .fill(if gates_active { gates_fg } else { gates_bg })
        .border(
            1.0,
            if s.gates_report.is_some() || gates_job_pct.is_some() || gates_active {
                gates_fg
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(gates_tip)
        .on_press(|st: &mut DeskState| st.toggle_diagnostics_tab(DiagnosticsTab::Gates))
        .child(meta_bold(
            gates_lbl,
            if gates_active {
                theme::well()
            } else {
                gates_fg
            },
        ));

    let diag_count = s.compile_diagnostics.len();
    let job_err_count = s.bg_job_errors.len();
    let diag_active =
        s.shell.show_diagnostics_popover && s.shell.diagnostics_tab == DiagnosticsTab::Diagnostics;
    let diag_badge = (diag_count > 0 || job_err_count > 0).then(|| {
        let is_compile_err = diag_count > 0;
        let lbl = match (diag_count, job_err_count) {
            (1, 0) => "1 error".to_owned(),
            (c, 0) => format!("{c} errors"),
            (0, 1) => "1 job issue".to_owned(),
            (0, j) => format!("{j} job issues"),
            (c, j) => format!("{c} err · {j} job"),
        };
        let fg = if is_compile_err {
            theme::bad()
        } else {
            theme::warn()
        };
        let bg = if is_compile_err {
            theme::bad_fill()
        } else {
            theme::warn_fill()
        };
        row()
            .key("status-diagnostics-btn")
            .h(20.0)
            .px(7.0)
            .gap(5.0)
            .items_center()
            .radius(5.0)
            .fill(if diag_active { fg } else { bg })
            .border(1.0, fg)
            .hover(theme::hover())
            .press(theme::press())
            .cursor(Cursor::Default)
            .help("Inspect compile diagnostics and background job issues")
            .on_press(|st: &mut DeskState| st.toggle_diagnostics_tab(DiagnosticsTab::Diagnostics))
            .child(dot(5.0, if diag_active { theme::well() } else { fg }))
            .child(meta_bold(lbl, if diag_active { theme::well() } else { fg }))
    });

    let shortcuts_link = link(
        "status-shortcuts",
        if narrow { "?" } else { "Keys ?" },
        "Show keyboard shortcuts",
    )
    .on_press(|st: &mut DeskState| st.shell.show_shortcuts_popup = !st.shell.show_shortcuts_popup);

    row()
        .key("status-bar")
        .size(l.vw, l.status_h)
        .px(if narrow { 8.0 } else { 12.0 })
        .gap(if narrow { 6.0 } else { 10.0 })
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(0.0)
        .child(left_status)
        .child(
            row()
                .items_center()
                .gap(if narrow { 6.0 } else { 9.0 })
                .children(silent_status)
                .children(rev_label)
                .children((!s.recovery.status.stopped()).then_some(cpu_readout))
                .children(bounce_badge)
                .child(engine_btn)
                .child(gates_badge)
                .children(diag_badge)
                .child(shortcuts_link),
        )
}

/// Anchored popover from the status bar's `Engine ▾` button holding playback source
/// (`Auto | Live | Bounce`), `Auto-reload`, `Perfect seek`, and `Restart daemon`.
fn engine_popover(s: &DeskState, l: &DeskLayout) -> El {
    let source_row = col()
        .w_full()
        .gap(6.0)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(8.0)
                .child(body_bold("Playback source", theme::text()))
                .child(playback_source_selector(s, "engine-src", false)),
        )
        .child(meta_text(
            match s.transport.playback_source_mode {
                PlaybackSourceMode::Auto => {
                    "Auto plays live synthesis and switches to cached bounces when requested"
                }
                PlaybackSourceMode::Live => "Live always plays real-time synthesis directly",
                PlaybackSourceMode::Bounce => {
                    "Bounce plays a cached offline render for glitch-free listening"
                }
            },
            theme::dim(),
        ));

    let auto_reload_row = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(10.0)
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .gap(1.0)
                .child(body_bold("Auto-reload", theme::text()))
                .child(meta_text(
                    "Reload automatically when .mz files change",
                    theme::dim(),
                )),
        )
        .child(
            compact_toggle(
                "status-auto-reload",
                if s.auto_follow { "On" } else { "Off" },
                s.auto_follow,
                "Reload automatically when .mz files change on disk",
            )
            .on_press(|st: &mut DeskState| {
                st.auto_follow = !st.auto_follow;
                st.set_status(if st.auto_follow {
                    "Auto-reload on"
                } else {
                    "Auto-reload off"
                });
            }),
        );

    let perfect_seek_row = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(10.0)
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .gap(1.0)
                .child(body_bold("Perfect seek", theme::text()))
                .child(meta_text(
                    "Exact seek checkpoints (off = fast 4 s pre-roll)",
                    theme::dim(),
                )),
        )
        .child(
            compact_toggle(
                "status-perfect-seek",
                if s.transport.perfect_seek {
                    "On"
                } else {
                    "Off"
                },
                s.transport.perfect_seek,
                "Sample-identical seeks by saving checkpoints while playing (slower far seeks); \
                 off uses a fast 4 s pre-roll that sounds the same without being bit-identical",
            )
            .on_press(|st: &mut DeskState| {
                st.set_perfect_seek(!st.transport.perfect_seek);
                st.set_status(if st.transport.perfect_seek {
                    "Perfect seek on (exact)"
                } else {
                    "Perfect seek off (4 s pre-roll)"
                });
            }),
        );

    let daemon_row = s.can_restart_daemon().then(|| {
        let btn = if s.daemon_restarting() {
            button_disabled(
                "status-restart-daemon",
                "Restarting daemon…",
                "Stopping mz-daemon and starting a fresh one for this project",
            )
            .h(24.0)
            .px(8.0)
            .radius(5.0)
        } else {
            let tip = if s.services.daemon.is_some() {
                "Restart mz-daemon for this project (force-stops the running daemon and cancels \
                 any active jobs, including from other clients)"
            } else {
                "Stop any running or incompatible mz-daemon and start a fresh one for this \
                 project (cancels any active daemon jobs)"
            };
            compact_button("status-restart-daemon", "Restart daemon", tip)
                .h(24.0)
                .px(8.0)
                .on_press(|st: &mut DeskState| st.restart_daemon())
        };
        row()
            .w_full()
            .items_center()
            .justify_between()
            .gap(10.0)
            .pt(6.0)
            .child(meta_text(
                if s.services.daemon.is_some() {
                    "Daemon connected"
                } else {
                    "Daemon disconnected"
                },
                theme::dim(),
            ))
            .child(btn)
    });

    el().key("engine-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(theme::shade(0.12))
        .on_background_press(|st: &mut DeskState| st.shell.show_engine_popover = false)
        .child(
            col()
                .key("engine-popover")
                .modal(true, |st: &mut DeskState| {
                    st.shell.show_engine_popover = false
                })
                .pin(None, Some(12.0), Some(l.status_h + 6.0), None)
                .max_h((l.vh - l.status_h - 18.0).max(180.0))
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .w(340.0)
                .padding(12.0)
                .gap(10.0)
                .radius(8.0)
                .fill(theme::panel())
                .border(1.0, theme::line_strong())
                .clip_rounded(8.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .child(heading_text("Engine options"))
                        .child(
                            close_button("engine-popover-close", "Close engine options").on_press(
                                |st: &mut DeskState| st.shell.show_engine_popover = false,
                            ),
                        ),
                )
                .children(recovery::panel(s))
                .child(source_row)
                .child(el().w_full().h(1.0).fill(theme::line()))
                .child(auto_reload_row)
                .child(perfect_seek_row)
                .children(daemon_row)
                .child(el().w_full().h(1.0).fill(theme::line()))
                .child(
                    meta_mono(
                        format!(
                            "Source {} · Rev {} · {} pending",
                            s.document.source_generation,
                            s.document.revision,
                            s.edits.changes.len()
                        ),
                        theme::dim(),
                    )
                    .key("engine-document"),
                )
                .child(
                    meta_text(
                        if s.recovery.status.stopped() {
                            "Output offline".to_string()
                        } else {
                            s.output_summary()
                        },
                        theme::text(),
                    )
                    .key("engine-output"),
                )
                .children(s.abx.pair_summary().map(|msg| {
                    meta_text(&msg, theme::dim())
                        .key("engine-pair")
                        .w_full()
                        .truncate()
                        .help(msg)
                }))
                .children(s.active_bounce_stamp().map(|stamp| {
                    meta_text(
                        format!(
                            "Bounce #{} · source {} · rev {} · {} pending",
                            stamp.id, stamp.source, stamp.revision, stamp.pending
                        ),
                        theme::dim(),
                    )
                    .key("engine-bounce")
                })),
        )
}

/// Anchored Diagnostics & Gates popover with a `Diagnostics | Gates` tab toggle:
/// - Diagnostics tab: structured compile diagnostics (click to jump to `Stage::Source`)
///   and dismissible background job errors.
/// - Gates tab: run/cancel score & audio gates, stale notice, pass/fail/warn summary,
///   and scrollable gate metrics with click-to-source navigation.
fn diagnostics_popover(s: &DeskState, l: &DeskLayout) -> El {
    let pop_w = (l.vw - 24.0).clamp(320.0, 580.0);
    let pop_max_h = (l.vh - l.bar_h - l.status_h - 36.0).clamp(200.0, 460.0);
    let scroll_max_h = (pop_max_h - 92.0).max(100.0);

    let diag_total = s.compile_diagnostics.len() + s.bg_job_errors.len();
    let diag_tab_lbl = if diag_total > 0 {
        format!("Diagnostics ({diag_total})")
    } else {
        "Diagnostics".to_owned()
    };
    let gates_tab_lbl = match &s.gates_report {
        Some(r) if r.failed > 0 => format!("Gates ({} fail)", r.failed),
        Some(r) if r.warnings > 0 => format!("Gates ({} warn)", r.warnings),
        Some(r) => format!("Gates ({})", r.metrics.len()),
        None => "Gates".to_owned(),
    };

    let tab_bar = row()
        .w_full()
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(4.0)
                .min_w(0.0)
                .child(
                    compact_toggle(
                        "diag-tab-diagnostics",
                        diag_tab_lbl,
                        s.shell.diagnostics_tab == DiagnosticsTab::Diagnostics,
                        "View compile diagnostics and background job issues",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.shell.diagnostics_tab = DiagnosticsTab::Diagnostics;
                    }),
                )
                .child(
                    compact_toggle(
                        "diag-tab-gates",
                        gates_tab_lbl,
                        s.shell.diagnostics_tab == DiagnosticsTab::Gates,
                        "Run and inspect score and audio gate checks",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.shell.diagnostics_tab = DiagnosticsTab::Gates;
                    }),
                ),
        )
        .child(
            close_button("diagnostics-close-btn", "Close diagnostics and gates")
                .on_press(|st: &mut DeskState| st.shell.show_diagnostics_popover = false),
        );

    let body = match s.shell.diagnostics_tab {
        DiagnosticsTab::Diagnostics => {
            let mut list = col().w_full().gap(6.0);

            if s.compile_diagnostics.is_empty() && s.bg_job_errors.is_empty() {
                list = list.child(body_text(
                    "No active diagnostics or job issues.",
                    theme::dim(),
                ));
            }

            for (di, diag) in s.compile_diagnostics.iter().enumerate() {
                let loc = s.diagnostic_location_label(diag);
                let code_str = diag.code.as_str().to_owned();
                let msg = diag.message.clone();
                list = list.child(
                    col()
                        .key(format!("diag-item-{di}"))
                        .w_full()
                        .padding(8.0)
                        .gap(4.0)
                        .radius(6.0)
                        .fill(theme::bg())
                        .border(1.0, theme::bad())
                        .hover(theme::hover())
                        .press(theme::press())
                        .cursor(Cursor::Default)
                        .help(format!("Jump to {loc} in Source ({code_str})"))
                        .on_press_tx(move |st: &mut DeskState, tx: &mut Tx| {
                            st.jump_to_diagnostic(di, tx);
                        })
                        .child(
                            row()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(6.0)
                                .child(
                                    row()
                                        .items_center()
                                        .gap(6.0)
                                        .min_w(0.0)
                                        .grow(1.0)
                                        .child(tag(code_str, theme::bad_fill(), theme::bad()))
                                        .child(
                                            meta_mono(&loc, theme::text())
                                                .min_w(0.0)
                                                .truncate()
                                                .help_when_truncated(&loc),
                                        ),
                                )
                                .child(meta_text("↗ Source", theme::accent())),
                        )
                        .child(
                            text(msg)
                                .font(theme::type_meta())
                                .color(theme::dim())
                                .wrap()
                                .w_full()
                                .min_w(0.0),
                        ),
                );
            }

            for (ei, job_err) in s.bg_job_errors.iter().enumerate() {
                let kind_lbl = match &job_err.kind {
                    BgJobKind::Freeze(track) => format!("Freeze · {track}"),
                    BgJobKind::Gates => "Gates".to_owned(),
                    BgJobKind::Bounce => "Bounce".to_owned(),
                    BgJobKind::MeasureCpu => "Measure CPU".to_owned(),
                    BgJobKind::Abx => "A/B/X".to_owned(),
                    BgJobKind::Vocals => "Vocals".to_owned(),
                    BgJobKind::Engine => "Engine".to_owned(),
                };
                list = list.child(
                    col()
                        .key(format!("bg-err-item-{ei}"))
                        .w_full()
                        .padding(8.0)
                        .gap(4.0)
                        .radius(6.0)
                        .fill(theme::bg())
                        .border(1.0, theme::warn())
                        .child(
                            row()
                                .w_full()
                                .items_center()
                                .justify_between()
                                .gap(6.0)
                                .child(tag(kind_lbl, theme::warn_fill(), theme::warn()))
                                .child(
                                    link(
                                        format!("bg-err-dismiss-{ei}"),
                                        "Dismiss",
                                        "Dismiss this background job error",
                                    )
                                    .on_press(
                                        move |st: &mut DeskState| st.dismiss_bg_job_error(ei),
                                    ),
                                ),
                        )
                        .child(
                            text(job_err.message.clone())
                                .font(theme::type_meta())
                                .color(theme::dim())
                                .wrap()
                                .w_full()
                                .min_w(0.0),
                        ),
                );
            }

            let summary = match (s.compile_diagnostics.len(), s.bg_job_errors.len()) {
                (c, 0) => format!("{c} compile diagnostic(s)"),
                (0, j) => format!("{j} background job issue(s)"),
                (c, j) => format!("{c} diagnostic(s) · {j} job issue(s)"),
            };

            col()
                .w_full()
                .gap(8.0)
                .child(meta_text(summary, theme::dim()))
                .child(
                    col()
                        .key("diagnostics-scroll")
                        .w_full()
                        .max_h(scroll_max_h)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .clip_rounded(4.0)
                        .child(list),
                )
        }
        DiagnosticsTab::Gates => {
            let running_pct = s
                .active_bg_job_of_kind(&BgJobKind::Gates)
                .map(|job| job.progress_pct.load(Ordering::Relaxed));

            let summary_el = if let Some(report) = &s.gates_report {
                row()
                    .items_center()
                    .gap(6.0)
                    .min_w(0.0)
                    .child(tag(
                        format!("{} passed", report.passed),
                        theme::ok_fill(),
                        theme::ok(),
                    ))
                    .children((report.failed > 0).then(|| {
                        tag(
                            format!("{} failed", report.failed),
                            theme::bad_fill(),
                            theme::bad(),
                        )
                    }))
                    .children((report.unverified > 0).then(|| {
                        tag(
                            format!("{} unverified", report.unverified),
                            theme::warn_fill(),
                            theme::warn(),
                        )
                    }))
                    .children((report.warnings > 0).then(|| {
                        tag(
                            format!("{} warnings", report.warnings),
                            theme::warn_fill(),
                            theme::warn(),
                        )
                    }))
                    .children(s.gates_stale.then(|| {
                        tag("Stale", theme::warn_fill(), theme::warn()).key("gates-stale-pill")
                    }))
            } else {
                row().items_center().gap(6.0).min_w(0.0).child(meta_text(
                    "Check score and acoustic gates for this piece",
                    theme::dim(),
                ))
            };

            let action_el = if let Some(pct) = running_pct {
                row()
                    .items_center()
                    .gap(6.0)
                    .child(meta_mono(format!("Checking {pct}%"), theme::accent()))
                    .child(
                        compact_button("gates-cancel-btn", "Cancel", "Cancel running gate checks")
                            .on_press(|st: &mut DeskState| {
                                st.cancel_bg_job_of_kind(&BgJobKind::Gates);
                            }),
                    )
            } else {
                compact_button(
                    "gates-run-btn",
                    if s.gates_report.is_some() {
                        "Re-run gates"
                    } else {
                        "Run gates"
                    },
                    "Evaluate all score and acoustic gate checks for the current piece",
                )
                .on_press(|st: &mut DeskState| st.run_gates())
            };

            let mut list = col().w_full().gap(6.0);
            match &s.gates_report {
                None => {
                    list = list.child(body_text(
                        "No gate results yet. Click Run gates to check range, loudness, peak, and acoustic assertions.",
                        theme::dim(),
                    ));
                }
                Some(report) if report.metrics.is_empty() => {
                    list = list.child(body_text(
                        "No check or gate rules declared in this piece.",
                        theme::dim(),
                    ));
                }
                Some(report) => {
                    for (mi, metric) in report.metrics.iter().enumerate() {
                        use muz_types::GateStatus;
                        let (badge_lbl, badge_bg, badge_fg, border_col) = match metric.status {
                            GateStatus::Passed => {
                                ("Pass", theme::ok_fill(), theme::ok(), theme::line())
                            }
                            GateStatus::Warned => {
                                ("Warn", theme::warn_fill(), theme::warn(), theme::warn())
                            }
                            GateStatus::Unverified => (
                                "Unverified",
                                theme::warn_fill(),
                                theme::warn(),
                                theme::warn(),
                            ),
                            GateStatus::Measured => (
                                "Measured",
                                theme::accent_fill(),
                                theme::accent(),
                                theme::line(),
                            ),
                            GateStatus::Failed => {
                                ("Fail", theme::bad_fill(), theme::bad(), theme::bad())
                            }
                        };
                        let target_lbl = match &metric.section {
                            Some(sec) => format!("{} · {}", metric.target, sec),
                            None => metric.target.clone(),
                        };
                        let value_lbl = if metric.threshold.is_empty() {
                            metric.measured.clone()
                        } else {
                            format!("{} (target {})", metric.measured, metric.threshold)
                        };
                        let has_source = metric.source_file.is_some();
                        let src_tip = metric.source_file.as_ref().map(|file| {
                            let name = file
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("source");
                            match metric.source_line {
                                Some(line) => format!("Jump to {name}:{line} in Source"),
                                None => format!("Jump to {name} in Source"),
                            }
                        });

                        let mut card = col()
                            .key(format!("gate-metric-{mi}"))
                            .w_full()
                            .padding(8.0)
                            .gap(4.0)
                            .radius(6.0)
                            .fill(theme::bg())
                            .border(1.0, border_col)
                            .child(
                                row()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap(6.0)
                                    .child(
                                        row()
                                            .items_center()
                                            .gap(6.0)
                                            .min_w(0.0)
                                            .grow(1.0)
                                            .child(tag(badge_lbl, badge_bg, badge_fg))
                                            .child(
                                                body_bold(&metric.id, theme::text())
                                                    .min_w(0.0)
                                                    .truncate(),
                                            )
                                            .child(
                                                meta_text(&target_lbl, theme::dim())
                                                    .min_w(0.0)
                                                    .truncate()
                                                    .help_when_truncated(&target_lbl),
                                            ),
                                    )
                                    .children(
                                        has_source.then(|| meta_text("↗ Source", theme::accent())),
                                    ),
                            )
                            .child(
                                row()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap(8.0)
                                    .child(
                                        meta_mono(&value_lbl, theme::text())
                                            .min_w(0.0)
                                            .truncate()
                                            .help_when_truncated(&value_lbl),
                                    )
                                    .children(metric.source_line.map(|line| {
                                        meta_mono(format!("line {line}"), theme::faint())
                                    })),
                            );

                        if let Some(tip) = src_tip {
                            card = card
                                .hover(theme::hover())
                                .press(theme::press())
                                .cursor(Cursor::Default)
                                .help(tip)
                                .on_press_tx(move |st: &mut DeskState, tx: &mut Tx| {
                                    st.jump_to_gate_metric(mi, tx);
                                });
                        }
                        list = list.child(card);
                    }
                }
            }

            col()
                .w_full()
                .gap(8.0)
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(8.0)
                        .child(summary_el)
                        .child(action_el),
                )
                .child(
                    col()
                        .key("gates-scroll")
                        .w_full()
                        .max_h(scroll_max_h)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .clip_rounded(4.0)
                        .child(list),
                )
        }
    };

    el().key("diagnostics-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(theme::shade(0.18))
        .on_background_press(|st: &mut DeskState| st.shell.show_diagnostics_popover = false)
        .child(
            col()
                .key("diagnostics-popover")
                .modal(true, |st: &mut DeskState| {
                    st.shell.show_diagnostics_popover = false
                })
                .pin(None, Some(12.0), Some(l.status_h + 6.0), None)
                .w(pop_w)
                .max_h(pop_max_h)
                .padding(12.0)
                .gap(8.0)
                .radius(8.0)
                .fill(theme::panel())
                .border(1.0, theme::line_strong())
                .clip_rounded(8.0)
                .child(tab_bar)
                .child(body),
        )
}

// ============================================================================
// 3. Playable Keys Strip (`muz-kb`)
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if h < 140.0 { 6.0 } else { 8.0 };
    let v_gap = if h < 140.0 { 3.0 } else { 5.0 };
    let inner_w = (w - pad * 2.0).max(160.0);
    let inner_h = (h - pad * 2.0).max(88.0);
    let replay_hdr_h = 24.0;
    let replay_roll_h = if h < 140.0 {
        26.0
    } else if compact {
        34.0
    } else {
        42.0
    };
    let kb_row_h = (inner_h - replay_hdr_h - replay_roll_h - v_gap * 2.0).max(46.0);
    let tight = inner_w < 740.0;
    let very_tight = inner_w < 580.0;

    let action_w = if inner_w < 520.0 {
        156.0
    } else if compact {
        196.0
    } else {
        232.0
    };
    let strip_w = (inner_w - action_w - 8.0).max(120.0);
    let key_h = (kb_row_h - 18.0).clamp(30.0, 68.0);
    let mut opts = StripOptions::compact_dark(strip_w);
    opts.key_height = key_h;
    opts.show_note_names = true;

    let bindings = StripBindings::new(
        |st: &mut DeskState| &mut st.keyboard,
        |st: &mut DeskState, ev| {
            st.handle_kb_event(ev);
        },
    );

    let captured_count = s.noodle.captured.len();
    let selected_count = s.noodle.selected_count();
    let track_name = s.selected_track_name();
    let score_muted = s.is_selected_track_score_muted();
    let replaying = s.noodle_replay_progress.is_some();

    // ---- Top Row: Replay Buffer Controls ----
    let buf_summary = if captured_count == 0 {
        if very_tight {
            "Replay".into()
        } else {
            "Replay buffer · empty".into()
        }
    } else if selected_count > 0 {
        format!("Replay · {captured_count} ({selected_count} sel)")
    } else {
        format!("Replay · {captured_count} notes")
    };

    let replay_btn = if captured_count > 0 {
        compact_toggle(
            "kb-replay-play-btn",
            if replaying {
                if very_tight { "■" } else { "■ Stop" }
            } else if very_tight {
                "▶"
            } else {
                "▶ Replay"
            },
            replaying,
            "Audition captured replay notes through the selected track's live instrument & FX",
        )
        .px(if very_tight { 6.0 } else { 9.0 })
        .on_press(|st: &mut DeskState| st.toggle_play_noodle_replay())
    } else {
        button_disabled(
            "kb-replay-play-btn",
            if very_tight { "▶" } else { "▶ Replay" },
            "Play notes first to audition the replay buffer",
        )
        .px(if very_tight { 6.0 } else { 10.0 })
        .h(22.0)
    };

    let send_label = if very_tight {
        "Send to Sketch".into()
    } else if selected_count > 0 {
        format!("Send {selected_count} to Sketch")
    } else if captured_count > 0 {
        format!("Send {captured_count} to Sketch")
    } else {
        "Send to Sketch".into()
    };

    let send_btn = if captured_count > 0 {
        widgets::button_ok(
            "kb-capture-btn",
            send_label,
            "Insert captured replay notes (or selected subset) into Sketch and open Sketch",
        )
        .px(if very_tight { 7.0 } else { 10.0 })
        .h(22.0)
        .on_press(|st: &mut DeskState| {
            st.capture_noodle_into_sketch();
            st.open_sketch_on_selection();
        })
    } else {
        button_disabled(
            "kb-capture-btn",
            "Send to Sketch",
            "Play notes on Keys first before sending them to Sketch",
        )
        .px(if very_tight { 7.0 } else { 10.0 })
        .h(22.0)
    };

    let mut replay_controls = row()
        .items_center()
        .gap(if very_tight { 3.0 } else { 4.0 })
        .child(replay_btn);

    if captured_count > 0 {
        replay_controls = replay_controls.child(
            compact_button(
                "kb-replay-quantize",
                if tight { "Snap" } else { "Quantize" },
                format!(
                    "Snap replay buffer notes (or selection) to {}",
                    s.sketch.grid.label()
                ),
            )
            .px(5.0)
            .on_press(|st: &mut DeskState| st.quantize_noodle_buffer()),
        );
        if !very_tight {
            replay_controls = replay_controls
                .child(
                    compact_button(
                        "kb-replay-oct-dn",
                        "−8va",
                        "Transpose replay buffer down one octave",
                    )
                    .px(5.0)
                    .on_press(|st: &mut DeskState| st.transpose_noodle_buffer(-12)),
                )
                .child(
                    compact_button(
                        "kb-replay-oct-up",
                        "+8va",
                        "Transpose replay buffer up one octave",
                    )
                    .px(5.0)
                    .on_press(|st: &mut DeskState| st.transpose_noodle_buffer(12)),
                );
        }

        if selected_count > 0 {
            replay_controls = replay_controls
                .child(
                    compact_button(
                        "kb-replay-trim",
                        "Trim",
                        "Keep only the selected notes in the replay buffer",
                    )
                    .px(5.0)
                    .on_press(|st: &mut DeskState| st.trim_noodle_to_selected()),
                )
                .child(
                    compact_button(
                        "kb-replay-del",
                        "Del",
                        "Delete selected notes from the replay buffer",
                    )
                    .px(5.0)
                    .on_press(|st: &mut DeskState| st.delete_noodle_selected()),
                );
        } else if !very_tight {
            replay_controls = replay_controls.child(
                compact_button(
                    "kb-replay-drop-last",
                    if tight { "Undo" } else { "Undo last" },
                    "Remove the most recently played note from the replay buffer",
                )
                .px(5.0)
                .on_press(|st: &mut DeskState| st.drop_last_noodle_note()),
            );
        }

        replay_controls = replay_controls.child(
            compact_button(
                "kb-replay-clear",
                "Clear",
                "Clear all notes from the replay buffer",
            )
            .px(5.0)
            .on_press(|st: &mut DeskState| st.clear_noodle_buffer()),
        );
    }

    replay_controls = replay_controls.child(send_btn);

    let replay_hdr = row()
        .w(inner_w)
        .h(replay_hdr_h)
        .items_center()
        .justify_between()
        .gap(6.0)
        .clip_rounded(0.0)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .grow(1.0)
                .min_w(0.0)
                .clip_rounded(0.0)
                .child(body_bold(buf_summary, theme::text()).min_w(0.0).truncate())
                .children((s.shell.stage != Stage::Timeline || s.shell.dock != Some(Dock::Sketch)).then(||
                    compact_toggle(
                        "kb-mute-score-btn",
                        if score_muted {
                            if tight { "Muted" } else { "Score muted" }
                        } else if tight {
                            "Mute"
                        } else {
                            "Mute score"
                        },
                        score_muted,
                        format!(
                            "Silence {track_name}'s written score while keeping its instrument & FX live so you can noodle over the band"
                        ),
                    )
                    .px(if tight { 5.0 } else { 7.0 })
                    .on_press(|st: &mut DeskState| st.toggle_selected_track_score_mute())
                )),
        )
        .child(
            row()
                .items_center()
                .gap(4.0)
                .child(replay_controls)
                .child(
                    close_button("kb-close-btn", "Close Keys & Replay strip")
                        .on_press(|st: &mut DeskState| st.toggle_keys()),
                ),
        );

    // ---- Visual Replay Buffer Mini Piano Roll ----
    let now_tick =
        s.noodle
            .effective_tick_readonly(s.playhead_tick(), s.transport.playing, s.active_bpm());
    let (t_lo, t_hi) = s.noodle.visual_time_bounds(now_tick);
    let t_span = (t_hi.0 - t_lo.0).max(CANONICAL_PPQ) as f64;
    let (p_lo, p_hi) = s.noodle.visual_pitch_bounds();
    let p_span = (p_hi.saturating_sub(p_lo)).max(1) as f32;
    let held_notes = s.noodle.held_preview_notes(now_tick);
    let roll_w = inner_w;

    let mut replay_roll = el()
        .key("kb-replay-roll")
        .size(roll_w, replay_roll_h)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .clip_rounded(5.0)
        .cursor(Cursor::Crosshair)
        .help("Drag across notes to select a phrase · click a note to select & audition · right-click a note to delete")
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => {
                if !tx.mods().shift {
                    st.noodle.clear_selection();
                }
                st.noodle_replay_marquee = Some((d.x, d.x));
            }
            Phase::Move => {
                if let Some((x0, _)) = st.noodle_replay_marquee {
                    let x1 = d.x.clamp(0.0, roll_w);
                    st.noodle_replay_marquee = Some((x0, x1));
                    if (x1 - x0).abs() > 3.0 {
                        let a = (x0.min(x1) / roll_w.max(1.0)) as f64;
                        let b = (x0.max(x1) / roll_w.max(1.0)) as f64;
                        let s0 = ScoreTick(t_lo.0 + (a * t_span).floor() as i64);
                        let s1 = ScoreTick(t_lo.0 + (b * t_span).ceil() as i64);
                        st.noodle.select_in_tick_range(s0, s1, tx.mods().shift);
                    }
                }
            }
            Phase::Up => {
                if let Some((x0, _)) = st.noodle_replay_marquee.take()
                    && !d.cancelled()
                {
                    let x1 = d.x.clamp(0.0, roll_w);
                    if (x1 - x0).abs() > 3.0 {
                        let a = (x0.min(x1) / roll_w.max(1.0)) as f64;
                        let b = (x0.max(x1) / roll_w.max(1.0)) as f64;
                        let s0 = ScoreTick(t_lo.0 + (a * t_span).floor() as i64);
                        let s1 = ScoreTick(t_lo.0 + (b * t_span).ceil() as i64);
                        let count = st.noodle.select_in_tick_range(s0, s1, tx.mods().shift);
                        if count > 0 {
                            st.set_status(format!("Selected {count} replay note(s)"));
                        }
                    }
                }
            }
        });

    if s.noodle.is_empty() {
        replay_roll = replay_roll.child(
            row()
                .size(roll_w, replay_roll_h)
                .px(10.0)
                .items_center()
                .justify_between()
                .child(meta_text(
                    "Play keys or type on your keyboard — notes appear here live to replay, quantize, trim, clear, or send to Sketch",
                    theme::faint(),
                ))
                .child(meta_mono(format!("{:.0} BPM", s.active_bpm()), theme::faint())),
        );
    } else {
        // Subtle beat grid lines inside replay roll
        let beats_in_span = (t_span / CANONICAL_PPQ as f64).ceil() as usize;
        let step_beats = if beats_in_span > 32 { 4 } else { 1 };
        for b in (0..=beats_in_span).step_by(step_beats) {
            let bx = (((b as f64 * CANONICAL_PPQ as f64) / t_span) as f32) * roll_w;
            if bx > 1.0 && bx < roll_w - 1.0 {
                replay_roll = replay_roll.child(
                    el().size(1.0, replay_roll_h)
                        .fill(if b % 4 == 0 {
                            theme::line_strong()
                        } else {
                            theme::line()
                        })
                        .absolute(bx, 0.0),
                );
            }
        }

        // Pitch range labels on far left edge
        replay_roll = replay_roll
            .child(
                meta_mono(muz_sketch::format_midi_name(p_hi as f64), theme::faint())
                    .absolute(4.0, 2.0),
            )
            .child(
                meta_mono(muz_sketch::format_midi_name(p_lo as f64), theme::faint())
                    .absolute(4.0, (replay_roll_h - 14.0).max(2.0)),
            );

        let bar_h = (replay_roll_h / (p_span + 2.0)).clamp(5.0, 12.0);
        let pad_y = 4.0;
        let usable_h = (replay_roll_h - pad_y * 2.0 - bar_h).max(2.0);
        let track_col = theme::track(s.selection.track);

        // Captured notes
        let max_cap_x0 = (roll_w - 6.0).max(0.0);
        for cn in &s.noodle.captured {
            let x0 = (((cn.start_tick.0 - t_lo.0) as f64 / t_span) as f32 * roll_w)
                .clamp(0.0, max_cap_x0);
            let raw_x1 = (((cn.start_tick.0 + cn.dur_ticks.0 - t_lo.0) as f64 / t_span) as f32
                * roll_w)
                .clamp(x0, roll_w);
            let norm_p = ((cn.pitch_midi.saturating_sub(p_lo)) as f32 / p_span).clamp(0.0, 1.0);
            let y = pad_y + (1.0 - norm_p) * usable_h;
            let nw = (raw_x1 - x0).max(6.0).min((roll_w - x0).max(1.0));
            let note_id = cn.id;
            let midi = cn.pitch_midi as f64;
            let vel = cn.velocity;
            let name = muz_sketch::format_midi_name(midi);

            let mut pill = el()
                .key(format!("rb-note-{note_id}"))
                .size(nw, bar_h)
                .radius(2.0)
                .fill(if cn.selected {
                    theme::accent()
                } else {
                    track_col
                })
                .opacity(0.72 + 0.28 * cn.velocity)
                .border(
                    1.0,
                    if cn.selected {
                        theme::text()
                    } else {
                        theme::shade(0.35)
                    },
                )
                .cursor(Cursor::Default)
                .help(format!(
                    "{name} · click to select & audition · Shift+click multi-select · right-click to delete"
                ))
                .on_secondary_press_local(
                    move |st: &mut DeskState, _e: PointerEvent, _tx: &mut Tx| {
                        if st.noodle.delete_note(note_id) {
                            st.set_status(format!("Removed {name} from replay buffer"));
                        }
                    },
                )
                .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| match d.phase {
                    Phase::Down => {
                        if tx.mods().shift {
                            st.noodle.toggle_select(note_id);
                        } else {
                            st.noodle.select_only(note_id);
                        }
                        st.audition_sketch_pitch(midi, vel);
                    }
                    Phase::Up => {
                        st.release_sketch_pitch(midi);
                    }
                    Phase::Move => {}
                })
                .absolute(x0, y);

            if nw >= 28.0 && bar_h >= 10.0 {
                pill = pill.child(
                    meta_mono(muz_sketch::format_midi_name(midi), theme::well())
                        .absolute(2.0, -1.0),
                );
            }
            replay_roll = replay_roll.child(pill);
        }

        // Currently held live notes (glowing accent)
        let max_held_x0 = (roll_w - 8.0).max(0.0);
        for (hi_idx, hn) in held_notes.iter().enumerate() {
            let x0 = (((hn.start_tick.0 - t_lo.0) as f64 / t_span) as f32 * roll_w)
                .clamp(0.0, max_held_x0);
            let raw_x1 = (((hn.start_tick.0 + hn.dur_ticks.0 - t_lo.0) as f64 / t_span) as f32
                * roll_w)
                .clamp(x0, roll_w);
            let nw = (raw_x1 - x0).max(8.0).min((roll_w - x0).max(1.0));
            let norm_p = ((hn.pitch_midi.saturating_sub(p_lo)) as f32 / p_span).clamp(0.0, 1.0);
            let y = pad_y + (1.0 - norm_p) * usable_h;
            replay_roll = replay_roll.child(
                el().key(format!("rb-held-{hi_idx}"))
                    .size(nw, bar_h)
                    .radius(2.0)
                    .fill(theme::accent())
                    .border(1.0, theme::text())
                    .absolute(x0, y),
            );
        }

        // Active drag range marquee on replay roll
        if let Some((x0, x1)) = s.noodle_replay_marquee {
            let rx = x0.min(x1);
            let rw = (x1 - x0).abs();
            if rw > 2.0 {
                replay_roll = replay_roll.child(
                    el().key("kb-replay-marquee")
                        .size(rw, replay_roll_h)
                        .fill(theme::accent_fill())
                        .border(1.0, theme::accent())
                        .opacity(0.55)
                        .absolute(rx, 0.0),
                );
            }
        }

        // Live replay audition playhead
        if let Some(prog) = s.noodle_replay_progress {
            let px = (prog.clamp(0.0, 1.0) * (roll_w - 2.0)).max(0.0);
            replay_roll = replay_roll.child(
                el().key("kb-replay-playhead")
                    .size(2.0, replay_roll_h)
                    .fill(theme::playhead())
                    .absolute(px, 0.0),
            );
        }
    }

    // ---- Bottom Row: Playable Keys Strip + Compact Control Card ----
    let actions = col()
        .key("kb-actions")
        .size(action_w, kb_row_h)
        .justify_between()
        .padding(7.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .clip_rounded(6.0)
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .gap(6.0)
                .child(
                    body_bold(
                        format!("Playing: {}", s.track_label(s.selection.track)),
                        theme::text(),
                    )
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(format!("Playing {track_name}'s instrument")),
                ),
        )
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(6.0)
                .child(
                    row()
                        .grow(1.0)
                        .min_w(0.0)
                        .items_center()
                        .gap(5.0)
                        .child(dot(
                            6.0,
                            if s.qwerty_armed {
                                theme::accent()
                            } else {
                                theme::faint()
                            },
                        ))
                        .child(
                            meta_text(
                                if s.qwerty_armed {
                                    "Keys armed (Esc)"
                                } else {
                                    "Keyboard off"
                                },
                                if s.qwerty_armed {
                                    theme::accent()
                                } else {
                                    theme::dim()
                                },
                            )
                            .min_w(0.0)
                            .truncate(),
                        ),
                )
                .child(
                    compact_toggle(
                        "toggle-qwerty-keys",
                        "Typing",
                        s.qwerty_armed,
                        "Toggle computer keyboard note entry",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.qwerty_armed = !st.qwerty_armed;
                        if !st.qwerty_armed {
                            st.panic_audition();
                        }
                    }),
                ),
        )
        .child(
            row().w_full().gap(6.0).items_center().child(
                compact_button(
                    "kb-panic-btn",
                    "All notes off",
                    "Stop all sounding audition & replay notes immediately",
                )
                .grow(1.0)
                .h(24.0)
                .on_press(|st: &mut DeskState| st.panic_audition()),
            ),
        );

    col()
        .key("kb-panel")
        .size(w, h)
        .padding(pad)
        .gap(v_gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(replay_hdr)
        .child(replay_roll)
        .child(
            row()
                .size(inner_w, kb_row_h)
                .gap(8.0)
                .items_center()
                .child(view_strip(&s.keyboard, &opts, bindings))
                .child(actions),
        )
}

// ============================================================================
// 4. Keyboard Shortcuts Reference Modal (`?`)
// ============================================================================

fn shortcuts_overlay() -> El {
    let mut list = col().w_full().gap(6.0);
    for &(k, desc) in keys::SHORTCUT_ENTRIES {
        list = list.child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .gap(12.0)
                .child(control_mono(k, theme::accent()))
                .child(body_text(desc, theme::dim()).min_w(0.0).truncate()),
        );
    }

    el().key("shortcuts-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(theme::shade(0.55))
        .center()
        .on_background_press(|st: &mut DeskState| st.shell.show_shortcuts_popup = false)
        .child(
            col()
                .key("shortcuts-modal")
                .modal(true, |st: &mut DeskState| {
                    st.shell.show_shortcuts_popup = false
                })
                .w(540.0)
                .max_h(520.0)
                .padding(16.0)
                .gap(12.0)
                .radius(10.0)
                .fill(theme::panel())
                .border(1.0, theme::line_strong())
                .clip_rounded(10.0)
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(heading_text("Keyboard shortcuts"))
                        .child(
                            close_button("shortcuts-close", "Close shortcuts").on_press(
                                |st: &mut DeskState| st.shell.show_shortcuts_popup = false,
                            ),
                        ),
                )
                .child(
                    col()
                        .key("shortcuts-scroll")
                        .w_full()
                        .max_h(390.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .clip_rounded(4.0)
                        .child(list),
                )
                .child(
                    row().w_full().justify_end().child(
                        button("shortcuts-done", "Done", "Close shortcuts")
                            .on_press(|st: &mut DeskState| st.shell.show_shortcuts_popup = false),
                    ),
                ),
        )
}

fn scope_overlay(review: &crate::desk_worker::ScopeReview) -> El {
    let impact = &review.impact;
    let mut controls = col().w_full().gap(6.0);
    for c in &impact.controls {
        controls = controls.child(
            row()
                .w_full()
                .justify_between()
                .gap(12.0)
                .child(control_mono(
                    format!("{}.{}", c.node_path, c.param_id),
                    theme::text(),
                ))
                .child(control_mono(
                    format!("{} → {}", c.from_value, c.to_value),
                    theme::accent(),
                )),
        );
    }
    let mut actions = row().w_full().justify_end().gap(8.0).child(
        button("scope-cancel", "Cancel", "Leave the pending mix unchanged")
            .on_press(|s: &mut DeskState| s.choose_scope(None)),
    );
    if let Some(why) = &review.local_error {
        controls = controls.child(body_text(why.clone(), theme::dim()));
    } else {
        actions = actions.child(
            button(
                "scope-local",
                "Only this control",
                "Replace this reference with a literal",
            )
            .on_press(|s: &mut DeskState| s.choose_scope(Some(false))),
        );
    }
    actions = actions.child(
        button(
            "scope-linked",
            format!("Change all {}", impact.controls.len()),
            "Edit the shared source",
        )
        .on_press(|s: &mut DeskState| s.choose_scope(Some(true))),
    );
    el().key("scope-scrim")
        .pin(Some(0.), Some(0.), Some(0.), Some(0.))
        .fill(theme::shade(0.55))
        .center()
        .on_background_press(|s: &mut DeskState| s.choose_scope(None))
        .child(
            col()
                .key("scope-modal")
                .modal(true, |s: &mut DeskState| s.choose_scope(None))
                .w(530.)
                .max_h(520.)
                .padding(16.)
                .gap(12.)
                .radius(10.)
                .fill(theme::panel())
                .border(1., theme::line_strong())
                .child(heading_text("Which controls should change?"))
                .child(body_text(review.record.summary.clone(), theme::text()))
                .child(body_text(impact.file.clone(), theme::dim()))
                .child(control_mono(impact.source.clone(), theme::accent()))
                .child(
                    col()
                        .w_full()
                        .max_h(248.)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .clip_rounded(4.)
                        .child(controls),
                )
                .child(actions),
        )
}
