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
use rune::{Cursor, Cx, Drag, El, Phase, Tx, col, el, row, text};
use std::sync::atomic::Ordering;

/// Top-level `rune` view for `mz desk`.
pub fn desk_view(s: &DeskState, cx: &mut Cx<DeskState>) -> El {
    cx.help_look(theme::help_look());
    let l = s.layout();

    let mut center_col = col()
        .key("center-col")
        .size(l.center_w, l.body_h)
        .clip_rounded(0.0);

    match s.stage {
        Stage::Timeline => {
            center_col = center_col.child(arrangement_panel(s, &l));

            if let Some(dock) = s.dock
                && l.dock_h > 0.0
            {
                // Draggable horizontal splitter between Arrangement and bottom dock
                let avail_h = (l.stage_h + l.dock_h).max(200.0);
                let init_ratio = s.dock_ratio;
                center_col = center_col.child(
                    el().key("dock-splitter")
                        .size(l.center_w, l.splitter_h)
                        .center()
                        .cursor(Cursor::ResizeRow)
                        .hover(theme::wash(0.10))
                        .help("Drag to resize panel")
                        .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                            Phase::Down => d.data = init_ratio,
                            Phase::Move => {
                                st.dock_maximized = false;
                                let next = (d.data - d.dy / avail_h).clamp(0.30, 0.72);
                                st.dock_ratio = next;
                                st.sync_live_bindings();
                            }
                            Phase::Up if d.cancelled() => {
                                st.dock_ratio = d.data;
                                st.sync_live_bindings();
                            }
                            Phase::Up => {}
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

    if s.keys_open && l.keys_h > 0.0 {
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

    if let Some(rail) = s.rail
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
    if s.show_shortcuts_popup {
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

    let piece_label = match &s.loading_piece_label {
        Some(lbl) => format!("Loading {lbl}…"),
        None => s.topology.piece_name.clone(),
    };
    let piece_btn = row()
        .key("piece-switcher-btn")
        .items_center()
        .gap(6.0)
        .px(10.0)
        .h(28.0)
        .max_w(if compact { 168.0 } else { 232.0 })
        .radius(6.0)
        .fill(theme::raised())
        .border(
            1.0,
            if s.loading_piece_label.is_some() {
                theme::accent()
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help("Switch piece")
        .help_keys(["Ctrl", "K"])
        .on_press(|st: &mut DeskState| st.library.toggle_picker())
        .children(s.loading_piece_label.is_some().then(|| dot(6.0, theme::accent())))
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

    let play_btn = toggle(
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
    .on_press(|st: &mut DeskState| st.toggle_play());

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
        .child(context_readout)
        .child(master_mini);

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
                    link("top-abx-back", "Back to live", "Exit A/B render and return to live engine")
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
                s.stage == Stage::Timeline && s.dock == Some(Dock::Mix),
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
                s.stage == Stage::Timeline && s.dock == Some(Dock::Flow),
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
                s.stage == Stage::Timeline && s.dock == Some(Dock::Sketch),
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
                s.keys_open,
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
                s.stage == Stage::Source,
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
                s.rail == Some(Rail::Review),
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
                        link("status-cancel-job", "Cancel", "Cancel active background job")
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

    let silent_status = s.silent.then(|| {
        status_label(
            Some(theme::silent_ink()),
            "No audio output",
            theme::silent_ink(),
            Some("Running in silent mode without opening an audio device".into()),
        )
    });

    let cpu_pct = s.telemetry.cpu_load_permille as f32 / 10.0;
    let xruns = s.telemetry.underrun_count;
    let cpu_color = if xruns > 0 || cpu_pct > 85.0 {
        theme::bad()
    } else if cpu_pct > 65.0 {
        theme::warn()
    } else {
        theme::dim()
    };
    let cpu_readout = row()
        .key("status-cpu-readout")
        .items_center()
        .gap(5.0)
        .cursor(Cursor::Default)
        .help("Live audio engine CPU load and dropout count (open Flow to inspect per-track CPU)")
        .child(dot(
            6.0,
            if xruns > 0 {
                theme::bad()
            } else if s.playing {
                theme::ok()
            } else {
                theme::faint()
            },
        ))
        .child(
            text("CPU 100.0% · 48000Hz · 00 xruns")
                .font(theme::type_meta_mono())
                .color(cpu_color)
                .live_text(&s.live.cpu_text),
        );

    let shortcuts_link = link(
        "status-shortcuts",
        "Keys ?",
        "Show keyboard shortcuts",
    )
    .on_press(|st: &mut DeskState| st.show_shortcuts_popup = !st.show_shortcuts_popup);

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
                .child(cpu_readout)
                .child(shortcuts_link),
        )
}

// ============================================================================
// 3. Playable Keys Strip (`muz-kb`)
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 8.0;
    let action_w = if compact { 228.0 } else { 264.0 };
    let strip_w = (w - pad * 2.0 - action_w - 10.0).max(260.0);
    let key_h = (h - pad * 2.0 - 30.0).clamp(48.0, 74.0);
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
    let track_name = s.selected_track_name();

    let send_btn = if captured_count > 0 {
        widgets::button_ok(
            "kb-capture-btn",
            format!("Send {captured_count} to Sketch"),
            "Insert played notes into Sketch and open Sketch",
        )
        .grow(1.0)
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
        .grow(1.0)
    };

    let actions = col()
        .key("kb-actions")
        .size(action_w, h - pad * 2.0)
        .justify_between()
        .padding(8.0)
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
                )
                .child(
                    close_button("kb-close-btn", "Close Keys strip")
                        .on_press(|st: &mut DeskState| st.toggle_keys()),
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
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(send_btn)
                .child(
                    compact_button(
                        "kb-panic-btn",
                        "All notes off",
                        "Stop all sounding audition notes immediately",
                    )
                    .h(26.0)
                    .on_press(|st: &mut DeskState| st.panic_audition()),
                ),
        );

    row()
        .key("kb-panel")
        .size(w, h)
        .padding(pad)
        .gap(10.0)
        .items_center()
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(view_strip(&s.keyboard, &opts, bindings))
        .child(actions)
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
        ("Esc", "Close popup -> disarm Keys -> clear selection -> close panels"),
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
        .on_background_press(|st: &mut DeskState| st.show_shortcuts_popup = false)
        .child(
            col()
                .key("shortcuts-modal")
                .modal(true, |st: &mut DeskState| st.show_shortcuts_popup = false)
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
                            close_button("shortcuts-close", "Close shortcuts")
                                .on_press(|st: &mut DeskState| st.show_shortcuts_popup = false),
                        ),
                )
                .child(list)
                .child(
                    row().w_full().justify_end().child(
                        button("shortcuts-done", "Done", "Close shortcuts")
                            .on_press(|st: &mut DeskState| st.show_shortcuts_popup = false),
                    ),
                ),
        )
}
