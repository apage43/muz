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

use crate::collab_view::collab_rail;
use crate::keys;
use crate::lanes_view::arrangement_panel;
use crate::mixer_view::{device_inspector_rail, flow_dock_panel, mixer_dock_panel};
use crate::sketch_view::sketch_panel;
use crate::source_view::source_stage_view;
use crate::state::{AbxSide, DeskLayout, DeskState, Dock, Rail, Stage};
use crate::switcher_view::{library_drawer, switcher_overlay};
use crate::theme;
use crate::widgets::{
    self, body_bold, body_text, button, button_cta, button_disabled, close_button, compact_button,
    compact_toggle, control_mono, dot, heading_text, link, meta_mono, meta_text, readout_well,
    status_label, styled_text, tab, toggle,
};
use muz_kb::ui::{StripBindings, StripOptions, view_strip};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use rune::{Cursor, Cx, Drag, El, Phase, PointerEvent, Tx, col, el, row, text};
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

            if let Some((target_name, phase_msg)) = s.piece_loading_summary() {
                let compiling_new = s.loading_piece_label.is_some();
                let (prev_label, _) = s
                    .library
                    .target_display(s.compile_target_path.as_deref(), &s.topology.piece_name);
                let show_old_note = compiling_new
                    && !prev_label.is_empty()
                    && prev_label != target_name
                    && !s.topology.tracks.is_empty();
                let subtitle = if show_old_note {
                    format!(
                        "{phase_msg} · Previous piece ({prev_label}) is paused until {target_name} is ready"
                    )
                } else {
                    phase_msg.to_owned()
                };

                let mut card = row()
                    .key("piece-loading-banner")
                    .px(14.0)
                    .py(10.0)
                    .gap(10.0)
                    .items_center()
                    .radius(8.0)
                    .fill(theme::panel())
                    .border(1.5, theme::accent())
                    .child(dot(8.0, theme::accent()))
                    .child(
                        col()
                            .gap(2.0)
                            .child(heading_text(format!("Switching to {target_name}")))
                            .child(meta_text(subtitle, theme::dim())),
                    );

                if s.play_when_ready {
                    card = card.child(
                        row()
                            .px(8.0)
                            .py(3.0)
                            .radius(4.0)
                            .fill(theme::ok())
                            .child(meta_mono("▶ Will play when ready", theme::well())),
                    );
                } else {
                    card = card.child(
                        compact_button(
                            "loading-queue-play",
                            "Play when ready",
                            "Queue playback to start automatically as soon as loading finishes",
                        )
                        .on_press(|st: &mut DeskState| st.play()),
                    );
                }

                // Dim the old arrangement clearly while compiling a new piece so it's unmistakable
                // that the old piece is inactive and we're waiting on the switch.
                let overlay = el()
                    .key("piece-loading-overlay")
                    .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                    .fill(if compiling_new {
                        theme::shade(0.45)
                    } else {
                        theme::shade(0.22)
                    })
                    .center()
                    .child(card);
                arr_box = arr_box.child(overlay);
            }

            center_col = center_col.child(arr_box);

            if let Some(dock) = s.shell.dock
                && l.dock_h > 0.0
            {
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
                        .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| {
                            match d.phase {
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
                            }
                        })
                        .child(el().size(42.0, 2.0).radius(1.0).fill(theme::line_strong())),
                );

                let dock_el = match dock {
                    Dock::Mix => mixer_dock_panel(s, l.center_w, l.dock_h, l.fader_h, l.compact),
                    Dock::Flow => flow_dock_panel(s, l.center_w, l.dock_h, l.compact),
                    Dock::Sketch => sketch_panel(s, l.center_w, l.dock_h, l.compact),
                };
                center_col = center_col.child(dock_el);
            }
        }
        Stage::Source => {
            center_col = center_col.child(source_stage_view(s, l.center_w, l.stage_h, l.compact));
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
            if r[2] > 100.0
                && r[3] > 100.0
                && ((st.viewport.0 - r[2]).abs() > 0.5 || (st.viewport.1 - r[3]).abs() > 0.5)
            {
                st.viewport = (r[2], r[3]);
                st.sync_live_bindings();
            } else {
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
    if s.shell.show_shortcuts_popup {
        root = root.child(shortcuts_overlay());
    }
    root
}

// ============================================================================
// 1. Calm Top Bar: Library & Piece · Transport & Clock · Workspace Tabs
// ============================================================================

fn top_transport_bar(s: &DeskState, l: &DeskLayout) -> El {
    let compact = l.compact;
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

    // ---- Left Zone: Library toggle + Piece Switcher ----
    let library_btn = toggle(
        "toggle-library",
        "Library",
        s.library.drawer_open,
        theme::accent(),
        theme::well(),
        "Toggle piece library sidebar",
    )
    .help_keys(["Ctrl", "B"])
    .on_press(|st: &mut DeskState| st.toggle_library_drawer());

    let loading_summary = s.piece_loading_summary();
    let is_loading_piece = loading_summary.is_some();
    let (active_label, active_help) = s
        .library
        .target_display(s.compile_target_path.as_deref(), &s.topology.piece_name);
    let piece_label = match &loading_summary {
        Some((lbl, _)) if s.loading_piece_label.is_some() => format!("Compiling {lbl}…"),
        Some((lbl, _)) => format!("Loading {lbl}…"),
        None => active_label,
    };
    let piece_btn = row()
        .key("piece-switcher-btn")
        .items_center()
        .gap(6.0)
        .px(10.0)
        .h(28.0)
        .max_w(if compact { 176.0 } else { 244.0 })
        .radius(6.0)
        .fill(if is_loading_piece {
            theme::accent_fill()
        } else {
            theme::raised()
        })
        .border(
            1.0,
            if is_loading_piece {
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
            None => active_help,
        })
        .help_keys(["Ctrl", "K"])
        .on_press(|st: &mut DeskState| st.library.toggle_picker())
        .children(is_loading_piece.then(|| dot(6.0, theme::accent())))
        .child(
            styled_text(&piece_label, theme::type_heading(), theme::text())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&piece_label),
        )
        .child(meta_text("▾", theme::dim()));

    let left_group = row()
        .items_center()
        .gap(if compact { 6.0 } else { 8.0 })
        .child(library_btn)
        .child(piece_btn);

    // ---- Center Zone: Rewind, Play/Pause, Loop, Big Clock, Readout, Master Meter ----
    let home_btn = compact_button("transport-home", "|<", "Jump to bar 1")
        .h(28.0)
        .px(8.0)
        .help_keys(["Home"])
        .on_press(|st: &mut DeskState| st.jump_home());

    let play_btn = if let Some((target, phase)) = &loading_summary {
        let lbl = if s.play_when_ready {
            "Queued"
        } else {
            "Loading…"
        };
        let tip = if s.play_when_ready {
            format!("Queued to play {target} once ready ({phase}) — click or press Space to cancel")
        } else {
            format!(
                "{target} is still loading ({phase}) — click or press Space to play automatically when ready"
            )
        };
        toggle(
            "transport-play",
            lbl,
            s.play_when_ready,
            theme::ok(),
            theme::well(),
            tip,
        )
        .border(
            1.0,
            if s.play_when_ready {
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
            if s.playing { "Pause" } else { "Play" },
            s.playing,
            theme::ok(),
            theme::well(),
            if s.playing {
                "Pause playback"
            } else {
                "Start playback"
            },
        )
        .help_keys(["Space"])
        .on_press(|st: &mut DeskState| st.toggle_play())
    };

    let loop_btn = toggle(
        "transport-loop",
        "Loop",
        s.looping,
        theme::playhead(),
        theme::well(),
        if s.looping {
            "Turn loop playback off"
        } else {
            "Loop active selection or section"
        },
    )
    .help_keys(["L"])
    .on_press(|st: &mut DeskState| st.toggle_loop());

    let follow_btn = toggle(
        "transport-follow",
        "Follow",
        s.follow_playhead,
        theme::accent(),
        theme::well(),
        "Follow playhead during playback (F)",
    )
    .help_keys(["F"])
    .on_press(|st: &mut DeskState| st.toggle_follow_playhead());

    let clock_box = readout_well()
        .h(32.0)
        .px(10.0)
        .help("Current bar, beat, and elapsed time")
        .child(
            text("000:0.0")
                .font(theme::type_clock())
                .color(theme::playhead())
                .live_text(&s.live.clock_text),
        )
        .children((!compact).then(|| el().size(1.0, 14.0).fill(theme::line())))
        .children((!compact).then(|| {
            text("000.00s")
                .font(theme::type_meta_mono())
                .color(theme::dim())
                .live_text(&s.live.secs_text)
        }));

    // Plain borderless musical readout (NOT a button!)
    let context_readout = row()
        .items_center()
        .gap(6.0)
        .px(4.0)
        .cursor(Cursor::Default)
        .help("Current section, chord, time signature, and tempo")
        .child(
            body_bold(&active_sec, theme::text())
                .max_w(if compact { 100.0 } else { 150.0 })
                .truncate()
                .help_when_truncated(&active_sec),
        )
        .child(meta_text("·", theme::faint()))
        .child(body_bold(&active_chord, theme::dim()))
        .children((!compact).then(|| meta_text("·", theme::faint())))
        .children((!compact).then(|| {
            meta_mono(
                format!("{}/{} {tempo_lbl}", meter.beats, meter.unit),
                theme::dim(),
            )
        }));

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

    let mut center_group = row()
        .items_center()
        .gap(if compact { 5.0 } else { 7.0 })
        .child(home_btn)
        .child(play_btn)
        .child(loop_btn)
        .child(follow_btn)
        .child(clock_box)
        .child(context_readout);

    if !compact && s.vocals.has_lyrics() {
        let lyric_w = if l.vw >= 1560.0 { 208.0 } else { 148.0 };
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

    center_group = center_group.child(master_mini);

    let missing_vocals = s.vocals.missing_phrases();
    if s.synthesizing_vocals || missing_vocals > 0 {
        let lbl = if s.synthesizing_vocals {
            "♪ Synthesizing…".to_owned()
        } else {
            format!("♪ Synthesize {missing_vocals}")
        };
        let tip = if s.synthesizing_vocals {
            format!("Synthesizing vocal phrases via {}…", s.vocals.backend_label)
        } else {
            format!(
                "Synthesize {missing_vocals} uncached vocal phrase(s) via {}",
                s.vocals.backend_label
            )
        };
        center_group = center_group.child(
            compact_button("top-vocal-synth", lbl, tip)
                .h(28.0)
                .px(9.0)
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .on_press(|st: &mut DeskState| st.synthesize_vocals(false)),
        );
    }

    if s.pending_workspace.is_some() {
        center_group = center_group.child(
            button_cta(
                "rev-ready-switch",
                "Update available",
                "Switch to newly compiled source changes",
            )
            .on_press(|st: &mut DeskState| st.apply_pending_workspace()),
        );
    }

    if s.abx.compare_active {
        let abx_mini = |side: AbxSide| {
            let active = s.abx.active == side;
            compact_toggle(
                format!("top-abx-{}", side.label()),
                side.label(),
                active,
                format!("Listen to candidate {}", side.label()),
            )
            .px(7.0)
            .on_press(move |st: &mut DeskState| st.switch_abx(side))
        };
        center_group = center_group.child(
            row()
                .key("top-abx-pill")
                .items_center()
                .gap(3.0)
                .px(6.0)
                .h(28.0)
                .radius(6.0)
                .fill(theme::ok_fill())
                .border(1.0, theme::ok())
                .child(meta_mono("Render", theme::ok()))
                .child(abx_mini(AbxSide::A))
                .child(abx_mini(AbxSide::B))
                .child(abx_mini(AbxSide::X))
                .child(
                    link(
                        "top-abx-back",
                        "Back to live",
                        "Exit A/B render and return to live engine",
                    )
                    .on_press(|st: &mut DeskState| st.stop_abx_compare()),
                ),
        );
    }

    // ---- Right Zone: Explicit Studio Workspace Tabs ----
    let open_reqs = s.review_badge_count();
    let review_label = if open_reqs > 0 {
        format!("Review ({open_reqs})")
    } else {
        "Review".into()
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
            .help_keys(["6"])
            .on_press(|st: &mut DeskState| st.toggle_review()),
        );

    row()
        .key("top-bar")
        .size(l.vw, l.bar_h)
        .px(if compact { 8.0 } else { 12.0 })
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
// 2. Persistent 28px Status Bar (visible in ALL views, never hides errors!)
// ============================================================================

fn persistent_status_bar(s: &DeskState, l: &DeskLayout) -> El {
    let left_status = if let Some(err) = &s.error_banner {
        row()
            .items_center()
            .gap(8.0)
            .min_w(0.0)
            .child(dot(6.0, theme::bad()))
            .child(
                meta_text(err, theme::bad())
                    .max_w(l.vw * 0.44)
                    .truncate()
                    .help_when_truncated(err),
            )
            .child(
                link("status-dismiss-err", "Dismiss", "Dismiss this notice")
                    .on_press(|st: &mut DeskState| st.dismiss_error()),
            )
    } else if let Some(lbl) = &s.loading_piece_label {
        row()
            .items_center()
            .gap(8.0)
            .min_w(0.0)
            .child(dot(6.0, theme::accent()))
            .child(
                meta_text(format!("Loading {lbl}…"), theme::accent())
                    .max_w(l.vw * 0.36)
                    .truncate(),
            )
    } else if let Some(progress) = &s.services.desk_progress {
        row()
            .items_center()
            .gap(8.0)
            .min_w(0.0)
            .child(dot(6.0, theme::accent()))
            .child(
                meta_text(progress, theme::accent())
                    .max_w(l.vw * 0.36)
                    .truncate()
                    .help_when_truncated(progress),
            )
    } else if s.render_play_active {
        let rev = s.render_play_revision.unwrap_or(s.revision);
        row()
            .items_center()
            .gap(8.0)
            .child(dot(6.0, theme::ok()))
            .child(meta_text(
                format!("Playing rendered copy of Revision {rev}"),
                theme::ok(),
            ))
            .child(
                link(
                    "status-back-live",
                    "Back to live",
                    "Stop rendered copy and return to live synthesis",
                )
                .on_press(|st: &mut DeskState| st.stop_render_and_play()),
            )
    } else {
        row()
            .items_center()
            .gap(8.0)
            .min_w(0.0)
            .child(
                meta_text(&s.last_status, theme::dim())
                    .max_w(l.vw * 0.36)
                    .truncate()
                    .help_when_truncated(&s.last_status),
            )
            .children(s.active_bg_job.as_ref().map(|job| {
                let pct = job.progress_pct.load(Ordering::Relaxed);
                row()
                    .items_center()
                    .gap(6.0)
                    .child(meta_mono(format!("{} {pct}%", job.label), theme::accent()))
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

    let rev_label = status_label(
        None,
        format!("Revision {}", s.revision),
        theme::dim(),
        Some("Current compiled revision of this piece".into()),
    );

    let auto_reload_toggle = compact_toggle(
        "status-auto-reload",
        "Auto-reload",
        s.auto_follow,
        "Reload automatically when .mz files change on disk",
    )
    .h(22.0)
    .px(7.0)
    .on_press(|st: &mut DeskState| {
        st.auto_follow = !st.auto_follow;
        st.set_status(if st.auto_follow {
            "Auto-reload on"
        } else {
            "Auto-reload off"
        });
    });

    let perfect_seek_toggle = compact_toggle(
        "status-perfect-seek",
        "Perfect seek",
        s.perfect_seek,
        "Sample-identical seeks by saving checkpoints while playing (slower far seeks); \
         off uses a fast 4 s pre-roll that sounds the same without being bit-identical",
    )
    .h(22.0)
    .px(7.0)
    .on_press(|st: &mut DeskState| {
        st.set_perfect_seek(!st.perfect_seek);
        st.set_status(if st.perfect_seek {
            "Perfect seek on (exact)"
        } else {
            "Perfect seek off (4 s pre-roll)"
        });
    });

    let silent_status = s.silent.then(|| {
        status_label(
            Some(theme::silent_ink()),
            "No audio output",
            theme::silent_ink(),
            Some("Running in silent mode without opening an audio device".into()),
        )
    });

    let cpu_color = crate::clock::cpu_load_color(&s.telemetry);
    let cpu_dot = crate::clock::cpu_dot_color(&s.telemetry, s.playing);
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
            text("CPU 100.0% (peak 999.9%) · 48000Hz · 00 xruns")
                .font(theme::type_meta_mono())
                .color(cpu_color)
                .live_text_color(&s.live.cpu_color)
                .live_text(&s.live.cpu_text),
        );

    let daemon_restart = s.can_restart_daemon().then(|| {
        if s.daemon_restarting() {
            button_disabled(
                "status-restart-daemon",
                "Restarting daemon…",
                "Stopping mz-daemon and starting a fresh one for this project",
            )
            .h(22.0)
            .px(7.0)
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
                .h(22.0)
                .px(7.0)
                .fill(theme::surface())
                .border(1.0, theme::line())
                .on_press(|st: &mut DeskState| st.restart_daemon())
        }
    });

    let shortcuts_link = link("status-shortcuts", "Keys ?", "Show keyboard shortcuts").on_press(
        |st: &mut DeskState| st.shell.show_shortcuts_popup = !st.shell.show_shortcuts_popup,
    );

    row()
        .key("status-bar")
        .size(l.vw, l.status_h)
        .px(12.0)
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(0.0)
        .child(left_status)
        .child(
            row()
                .items_center()
                .gap(10.0)
                .children(silent_status)
                .child(rev_label)
                .child(auto_reload_toggle)
                .child(perfect_seek_toggle)
                .child(cpu_readout)
                .children(daemon_restart)
                .child(shortcuts_link),
        )
}

// ============================================================================
// 3. Playable Keys Strip (`muz-kb`)
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 8.0;
    let inner_w = (w - pad * 2.0).max(260.0);
    let inner_h = (h - pad * 2.0).max(110.0);
    let replay_hdr_h = 24.0;
    let replay_roll_h = if compact { 38.0 } else { 44.0 };
    let replay_section_h = replay_hdr_h + 4.0 + replay_roll_h;
    let kb_row_h = (inner_h - replay_section_h - 6.0).max(58.0);

    let action_w = if compact { 210.0 } else { 236.0 };
    let strip_w = (inner_w - action_w - 10.0).max(240.0);
    let key_h = (kb_row_h - 24.0).clamp(40.0, 68.0);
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
        "Replay buffer · empty".into()
    } else if selected_count > 0 {
        format!("Replay · {captured_count} notes ({selected_count} sel)")
    } else {
        format!("Replay · {captured_count} notes")
    };

    let replay_btn = if captured_count > 0 {
        compact_toggle(
            "kb-replay-play-btn",
            if replaying { "■ Stop" } else { "▶ Replay" },
            replaying,
            "Audition captured replay notes through the selected track's live instrument & FX",
        )
        .on_press(|st: &mut DeskState| st.toggle_play_noodle_replay())
    } else {
        button_disabled(
            "kb-replay-play-btn",
            "▶ Replay",
            "Play notes first to audition the replay buffer",
        )
        .h(22.0)
    };

    let send_label = if selected_count > 0 {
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
        .h(22.0)
    };

    let mut replay_controls = row().items_center().gap(4.0).child(replay_btn);

    if captured_count > 0 {
        replay_controls = replay_controls
            .child(
                compact_button(
                    "kb-replay-quantize",
                    "Quantize",
                    format!(
                        "Snap replay buffer notes (or selection) to {}",
                        s.sketch.grid.label()
                    ),
                )
                .px(6.0)
                .on_press(|st: &mut DeskState| st.quantize_noodle_buffer()),
            )
            .child(
                compact_button(
                    "kb-replay-oct-dn",
                    "−8va",
                    "Transpose replay buffer down one octave",
                )
                .px(6.0)
                .on_press(|st: &mut DeskState| st.transpose_noodle_buffer(-12)),
            )
            .child(
                compact_button(
                    "kb-replay-oct-up",
                    "+8va",
                    "Transpose replay buffer up one octave",
                )
                .px(6.0)
                .on_press(|st: &mut DeskState| st.transpose_noodle_buffer(12)),
            );

        if selected_count > 0 {
            replay_controls = replay_controls
                .child(
                    compact_button(
                        "kb-replay-trim",
                        "Trim",
                        "Keep only the selected notes in the replay buffer",
                    )
                    .px(6.0)
                    .on_press(|st: &mut DeskState| st.trim_noodle_to_selected()),
                )
                .child(
                    compact_button(
                        "kb-replay-del",
                        "Del",
                        "Delete selected notes from the replay buffer",
                    )
                    .px(6.0)
                    .on_press(|st: &mut DeskState| st.delete_noodle_selected()),
                );
        } else {
            replay_controls = replay_controls.child(
                compact_button(
                    "kb-replay-drop-last",
                    "Undo last",
                    "Remove the most recently played note from the replay buffer",
                )
                .px(6.0)
                .on_press(|st: &mut DeskState| st.drop_last_noodle_note()),
            );
        }

        replay_controls = replay_controls.child(
            compact_button(
                "kb-replay-clear",
                "Clear",
                "Clear all notes from the replay buffer",
            )
            .px(6.0)
            .on_press(|st: &mut DeskState| st.clear_noodle_buffer()),
        );
    }

    replay_controls = replay_controls.child(send_btn);

    let replay_hdr = row()
        .w(inner_w)
        .h(replay_hdr_h)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .min_w(0.0)
                .child(body_bold(buf_summary, theme::text()).truncate())
                .child(
                    compact_toggle(
                        "kb-mute-score-btn",
                        if score_muted {
                            "Score muted"
                        } else {
                            "Mute score"
                        },
                        score_muted,
                        format!(
                            "Silence {track_name}'s written score while keeping its instrument & FX live so you can noodle over the band"
                        ),
                    )
                    .px(7.0)
                    .on_press(|st: &mut DeskState| st.toggle_selected_track_score_mute()),
                ),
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
    let now_tick = s
        .noodle
        .effective_tick_readonly(s.playhead_tick(), s.playing, s.active_bpm());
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
        let track_col = theme::track(s.selected_track);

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
                    theme::playhead()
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
                    body_bold(format!("Playing: {track_name}"), theme::text())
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
                                    "Keyboard active · Esc"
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
        .gap(5.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(replay_hdr)
        .child(replay_roll)
        .child(
            row()
                .size(inner_w, kb_row_h)
                .gap(10.0)
                .items_center()
                .child(view_strip(&s.keyboard, &opts, bindings))
                .child(actions),
        )
}

// ============================================================================
// 4. Keyboard Shortcuts Reference Modal (`?`)
// ============================================================================

fn shortcuts_overlay() -> El {
    let entries: &[(&str, &str)] = &[
        ("Space", "Play / Pause"),
        ("L", "Toggle loop on selection or section"),
        ("F", "Toggle Follow playhead during playback"),
        ("A", "Toggle automation & expression curves"),
        ("1", "Return to calm Listen view"),
        ("2 / 3 / 4", "Open Mix / Signal flow / Sketch"),
        ("K", "Toggle playable Keys strip"),
        ("5 / 6", "Open Source / Review"),
        ("G", "Jump to selected track in Source"),
        ("[ / ]", "Previous / Next section"),
        ("← / → / Home", "Step bars / Jump to bar 1"),
        ("+ / − / 0", "Zoom timeline in / out / fit"),
        ("Ctrl+K / Ctrl+B", "Switch piece / Toggle Library"),
        ("↑ / ↓ / ← / → / Enter", "Navigate focused Library tree"),
        (
            "Esc",
            "Close popup -> disarm Keys -> clear selection -> close panels",
        ),
    ];

    let mut list = col().w_full().gap(6.0);
    for (k, desc) in entries {
        list = list.child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(control_mono(*k, theme::accent()))
                .child(body_text(*desc, theme::dim())),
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
                .w(460.0)
                .padding(16.0)
                .gap(12.0)
                .radius(10.0)
                .fill(theme::panel())
                .border(1.0, theme::line_strong())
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
                .child(list)
                .child(
                    row().w_full().justify_end().child(
                        button("shortcuts-done", "Done", "Close shortcuts")
                            .on_press(|st: &mut DeskState| st.shell.show_shortcuts_popup = false),
                    ),
                ),
        )
}
