//! Progressive-disclosure native `rune` UI for `mz desk` ("Listen First, Studio Tools On Demand").
//!
//! Default landing view presents a calm, spacious Arrangement / Section / Harmony timeline
//! with tactile transport controls and explicit top-bar toggles (`Mix`, `Sketch`, `Keys`,
//! `Source`, `Review`, `Lib`) that open studio panels cleanly on demand.

use crate::collab_view::{collab_rail, source_drawer};
use crate::keys;
use crate::lanes_view::arrangement_panel;
use crate::mixer_view::mixer_dock_panel;
use crate::sketch_view::sketch_panel;
use crate::state::{AbxSide, DeskLayout, DeskState};
use crate::switcher_view::{library_drawer, switcher_overlay};
use crate::theme;
use muz_kb::ui::{StripBindings, StripOptions, view_strip};
use rune::{Color, Cursor, Cx, El, TextStyle, Tx, col, el, row, text};

pub fn ui_text(s: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(s.into())
        .font(TextStyle::new(size, weight))
        .color(color)
}

pub fn mono(s: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(s.into())
        .font(TextStyle::new(size, weight).mono())
        .color(color)
}

pub fn pill(fill: Color, border: Color) -> El {
    row()
        .items_center()
        .gap(5.0)
        .px(8.0)
        .h(24.0)
        .radius(5.0)
        .fill(fill)
        .border(1.0, border)
}

pub fn badge(label: &str, fill: Color, fg: Color, size: f32) -> El {
    el().px(5.0)
        .py(2.0)
        .radius(4.0)
        .fill(fill)
        .child(mono(label, size, 650.0, fg))
}

pub fn dot(size: f32, color: Color) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

/// Top-level `rune` view for `mz desk`.
pub fn desk_view(s: &DeskState, _cx: &mut Cx<DeskState>) -> El {
    let l = s.layout();

    let mut center_col = col()
        .key("center-col")
        .size(l.center_w, l.body_h)
        .gap(l.gap)
        .child(arrangement_panel(s, &l));

    if s.panels.sketch && l.sketch_h > 0.0 {
        center_col = center_col.child(sketch_panel(s, l.center_w, l.sketch_h, l.compact));
    }
    if s.panels.mix && l.mix_h > 0.0 {
        center_col = center_col.child(mixer_dock_panel(
            s,
            l.center_w,
            l.mix_h,
            l.fader_h,
            l.compact,
        ));
    }
    if s.panels.keys && l.keys_h > 0.0 {
        center_col = center_col.child(keyboard_panel(s, l.center_w, l.keys_h, l.compact));
    }

    let mut body_row = row()
        .key("desk-body")
        .size(l.vw, l.vh - l.bar_h)
        .padding(l.pad)
        .gap(l.gap);

    if s.library.drawer_open && l.drawer_w > 0.0 {
        body_row = body_row.child(library_drawer(s, l.drawer_w, l.body_h, l.compact));
    }
    body_row = body_row.child(center_col);

    if s.panels.source && l.right_w > 0.0 {
        body_row = body_row.child(source_drawer(s, l.right_w, l.body_h, l.compact));
    } else if s.panels.review && l.right_w > 0.0 {
        body_row = body_row.child(collab_rail(s, l.right_w, l.body_h, l.compact));
    }

    let mut root = col()
        .key("desk-root")
        .w_full()
        .h_full()
        .fill(theme::bg())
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
        .child(body_row);

    if let Some(modal) = switcher_overlay(s) {
        root = root.child(modal);
    }
    root
}

// ============================================================================
// 1. Calm Top Bar: Library & Piece · Tactile Transport · Explicit Tool Pills
// ============================================================================

fn top_transport_bar(s: &DeskState, l: &DeskLayout) -> El {
    let compact = l.compact;
    let meter = s.active_meter();
    let tempo_lbl = s.active_tempo_label();

    // ---- Left Zone: Brand, Library drawer toggle, Piece Switcher pill ----
    let library_btn = pill(
        if s.library.drawer_open {
            theme::accent_fill()
        } else {
            theme::surface()
        },
        if s.library.drawer_open {
            theme::accent()
        } else {
            theme::line()
        },
    )
    .key("toggle-library")
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| st.toggle_library_drawer())
    .child(mono(
        "Lib",
        if compact { 9.0 } else { 9.5 },
        650.0,
        if s.library.drawer_open {
            theme::text()
        } else {
            theme::dim()
        },
    ));

    let piece_btn = row()
        .key("piece-switcher-btn")
        .items_center()
        .gap(6.0)
        .px(9.0)
        .h(26.0)
        .max_w(if compact { 190.0 } else { 250.0 })
        .radius(6.0)
        .fill(theme::surface())
        .border(1.0, theme::line())
        .hover(theme::hover())
        .cursor(Cursor::Pointer)
        .on_press(|st: &mut DeskState| st.library.toggle_picker())
        .child(
            ui_text(
                &s.topology.piece_name,
                if compact { 12.0 } else { 13.0 },
                660.0,
                theme::text(),
            )
            .min_w(0.0)
            .truncate(),
        )
        .child(mono("Ctrl+K", 8.0, 560.0, theme::faint()));

    let left_group = row()
        .items_center()
        .gap(if compact { 5.0 } else { 7.0 })
        .child(library_btn)
        .child(piece_btn);

    // ---- Center Zone: Play/Pause, Loop, Clock, Meter/BPM, Master Peak, Status ----
    let play_btn = pill(
        if s.playing {
            theme::ok_fill()
        } else {
            theme::raised()
        },
        if s.playing { theme::ok() } else { theme::line_strong() },
    )
    .key("transport-play")
    .px(if compact { 9.0 } else { 12.0 })
    .h(26.0)
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| st.toggle_play())
    .child(dot(
        6.0,
        if s.playing { theme::ok() } else { theme::accent() },
    ))
    .child(mono(
        if s.playing { "PAUSE" } else { "PLAY" },
        if compact { 9.5 } else { 10.0 },
        700.0,
        theme::text(),
    ));

    let loop_btn = pill(
        if s.looping {
            theme::accent_fill()
        } else {
            theme::surface()
        },
        if s.looping {
            theme::accent()
        } else {
            theme::line()
        },
    )
    .key("transport-loop")
    .h(26.0)
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| st.toggle_loop())
    .child(mono(
        "LOOP",
        9.0,
        650.0,
        if s.looping { theme::text() } else { theme::dim() },
    ));

    let clock_box = row()
        .items_center()
        .gap(7.0)
        .px(8.0)
        .h(26.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .child(
            text("00:0.0")
                .font(TextStyle::new(if compact { 11.0 } else { 12.0 }, 700.0).mono())
                .color(theme::playhead())
                .live_text(&s.live.clock_text),
        )
        .child(el().size(1.0, 12.0).fill(theme::line()))
        .child(
            text("000.00s")
                .font(TextStyle::new(if compact { 10.0 } else { 11.0 }, 520.0).mono())
                .color(theme::dim())
                .live_text(&s.live.secs_text),
        );

    let meter_tempo = pill(theme::surface(), theme::line())
        .h(26.0)
        .child(mono(
            format!("{}/{}", meter.beats, meter.unit),
            9.5,
            650.0,
            theme::text(),
        ))
        .child(el().size(1.0, 11.0).fill(theme::line()))
        .child(mono(tempo_lbl, 9.5, 540.0, theme::dim()));

    let master_mini = col()
        .key("top-master-meter")
        .px(5.0)
        .h(26.0)
        .justify_center()
        .gap(2.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .child(
            s.live
                .master_bar_l
                .horizontal_el(l.top_master_w, 3.5, theme::bg()),
        )
        .child(
            s.live
                .master_bar_r
                .horizontal_el(l.top_master_w, 3.5, theme::bg()),
        );

    let mut center_group = row()
        .items_center()
        .gap(if compact { 5.0 } else { 7.0 })
        .child(play_btn)
        .child(loop_btn)
        .child(clock_box)
        .child(meter_tempo)
        .child(master_mini);

    if s.pending_workspace.is_some() {
        center_group = center_group.child(
            pill(theme::warn_fill(), theme::warn())
                .key("rev-ready-switch")
                .h(26.0)
                .cursor(Cursor::Pointer)
                .hover(theme::hover())
                .on_press(|st: &mut DeskState| st.apply_pending_workspace())
                .child(dot(5.5, theme::warn()))
                .child(mono("rev ready · Switch", 9.0, 680.0, theme::warn())),
        );
    } else {
        let rev_label = if s.silent {
            format!(
                "rev {} · {} · silent",
                s.revision,
                if s.auto_follow { "follow" } else { "manual" }
            )
        } else {
            format!(
                "rev {} · {}",
                s.revision,
                if s.auto_follow { "follow" } else { "manual" }
            )
        };
        center_group = center_group.child(
            pill(
                if s.silent {
                    theme::silent_pill()
                } else {
                    theme::surface()
                },
                if s.silent {
                    theme::silent_ink()
                } else {
                    theme::line()
                },
            )
            .key("toggle-auto-follow")
            .h(26.0)
            .cursor(Cursor::Pointer)
            .hover(theme::hover())
            .on_press(|st: &mut DeskState| {
                st.auto_follow = !st.auto_follow;
                st.last_status = if st.auto_follow {
                    "Auto-follow revisions ON".into()
                } else {
                    "Auto-follow revisions OFF (manual switch)".into()
                };
            })
            .child(dot(
                5.0,
                if s.silent {
                    theme::silent_ink()
                } else if s.auto_follow {
                    theme::ok()
                } else {
                    theme::faint()
                },
            ))
            .child(mono(
                rev_label,
                if compact { 8.5 } else { 9.0 },
                560.0,
                if s.silent {
                    theme::silent_ink()
                } else {
                    theme::dim()
                },
            )),
        );
    }

    // Only surface active A/B/X mini-pill in the top bar while an A/B/X compare is running.
    if s.abx.compare_active {
        let abx_mini = |side: AbxSide| {
            let active = s.abx.active == side;
            el().key(format!("top-abx-{}", side.label()))
                .size(19.0, 18.0)
                .radius(3.0)
                .center()
                .fill(if active { theme::ok() } else { theme::raised() })
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut DeskState| st.switch_abx(side))
                .child(mono(
                    side.label(),
                    8.5,
                    700.0,
                    if active { theme::well() } else { theme::dim() },
                ))
        };
        center_group = center_group.child(
            row()
                .key("top-abx-pill")
                .items_center()
                .gap(3.0)
                .px(5.0)
                .h(26.0)
                .radius(5.0)
                .fill(theme::ok_fill())
                .border(1.0, theme::ok())
                .child(mono("ABX", 8.0, 700.0, theme::ok()))
                .child(abx_mini(AbxSide::A))
                .child(abx_mini(AbxSide::B))
                .child(abx_mini(AbxSide::X)),
        );
    }

    // ---- Right Zone: Explicit Studio Tool-Toggle Pills ----
    let tool_pill = |key: &str, label: String, active: bool, attention: bool, action: fn(&mut DeskState)| {
        let fill = if active {
            theme::accent_fill()
        } else if attention {
            theme::warn_fill()
        } else {
            theme::surface()
        };
        let border = if active {
            theme::accent()
        } else if attention {
            theme::warn()
        } else {
            theme::line()
        };
        let fg = if active {
            theme::text()
        } else if attention {
            theme::warn()
        } else {
            theme::dim()
        };
        pill(fill, border)
            .key(key)
            .h(26.0)
            .px(if compact { 7.0 } else { 9.0 })
            .cursor(Cursor::Pointer)
            .hover(theme::hover())
            .on_press(action)
            .children(attention.then(|| dot(5.0, if active { theme::text() } else { theme::warn() })))
            .child(mono(label, if compact { 8.5 } else { 9.5 }, 640.0, fg))
    };

    let review_count = s.review_badge_count();
    let review_label = if review_count > 0 {
        format!("Review ({review_count})")
    } else {
        "Review".into()
    };

    let right_group = row()
        .items_center()
        .gap(if compact { 4.0 } else { 5.0 })
        .child(tool_pill(
            "toggle-mix",
            "Mix".into(),
            s.panels.mix,
            false,
            |st| st.toggle_mix(),
        ))
        .child(tool_pill(
            "toggle-sketch",
            "Sketch".into(),
            s.panels.sketch,
            false,
            |st| st.toggle_sketch(),
        ))
        .child(tool_pill(
            "toggle-keys",
            "Keys".into(),
            s.panels.keys,
            false,
            |st| st.toggle_keys(),
        ))
        .child(tool_pill(
            "toggle-source",
            "Source".into(),
            s.panels.source,
            false,
            |st| st.toggle_source(),
        ))
        .child(tool_pill(
            "toggle-review",
            review_label,
            s.panels.review,
            s.has_pending_review_action(),
            |st| st.toggle_review(),
        ));

    row()
        .key("top-bar")
        .size(l.vw, l.bar_h)
        .px(if compact { 8.0 } else { 12.0 })
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(left_group)
        .child(center_group)
        .child(right_group)
}

// ============================================================================
// 2. Explicit `muz-kb` Virtual Keyboard Dock + Capture into Sketch
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 6.0;
    let action_w = if compact { 148.0 } else { 172.0 };
    let strip_w = (w - pad * 2.0 - action_w - 8.0).max(280.0);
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
    let actions = col()
        .key("kb-actions")
        .size(action_w, h - pad * 2.0)
        .justify_between()
        .padding(6.0)
        .radius(5.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(
                    mono(
                        format!("KEYS · {}", s.selected_track_name()),
                        8.0,
                        700.0,
                        theme::accent(),
                    )
                    .min_w(0.0)
                    .truncate(),
                )
                .child(
                    row()
                        .gap(3.0)
                        .child(
                            el().key("toggle-qwerty-keys")
                                .px(5.0)
                                .py(2.0)
                                .radius(3.0)
                                .fill(if s.qwerty_armed {
                                    theme::accent_fill()
                                } else {
                                    theme::raised()
                                })
                                .border(
                                    1.0,
                                    if s.qwerty_armed {
                                        theme::accent()
                                    } else {
                                        theme::line()
                                    },
                                )
                                .cursor(Cursor::Pointer)
                                .on_press(|st: &mut DeskState| {
                                    st.qwerty_armed = !st.qwerty_armed;
                                    if !st.qwerty_armed {
                                        st.panic_audition();
                                    }
                                })
                                .child(mono(
                                    if s.qwerty_armed { "QWERTY" } else { "Muted" },
                                    7.5,
                                    650.0,
                                    if s.qwerty_armed {
                                        theme::text()
                                    } else {
                                        theme::dim()
                                    },
                                )),
                        )
                        .child(
                            el().key("kb-close-btn")
                                .px(4.0)
                                .py(2.0)
                                .radius(3.0)
                                .fill(theme::raised())
                                .cursor(Cursor::Pointer)
                                .on_press(|st: &mut DeskState| st.toggle_keys())
                                .child(mono("×", 8.5, 700.0, theme::dim())),
                        ),
                ),
        )
        .child(
            mono(
                format!(
                    "Key {} · Chord {}",
                    s.keyboard.guide.key_label(),
                    s.active_chord_label()
                ),
                8.0,
                500.0,
                theme::faint(),
            )
            .truncate(),
        )
        .child(
            row()
                .w_full()
                .gap(4.0)
                .child(
                    el().key("kb-capture-btn")
                        .grow(1.0)
                        .h(22.0)
                        .radius(4.0)
                        .center()
                        .fill(if captured_count > 0 {
                            theme::ok_fill()
                        } else {
                            theme::raised()
                        })
                        .border(
                            1.0,
                            if captured_count > 0 {
                                theme::ok()
                            } else {
                                theme::line()
                            },
                        )
                        .hover(theme::hover())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| {
                            st.capture_noodle_into_sketch();
                            if !st.panels.sketch {
                                st.panels.sketch = true;
                                st.sync_live_bindings();
                            }
                        })
                        .child(mono(
                            if captured_count > 0 {
                                format!("Capture ({captured_count})")
                            } else {
                                "Capture".into()
                            },
                            8.0,
                            650.0,
                            if captured_count > 0 {
                                theme::ok()
                            } else {
                                theme::dim()
                            },
                        )),
                )
                .child(
                    el().key("kb-panic-btn")
                        .px(6.0)
                        .h(22.0)
                        .radius(4.0)
                        .center()
                        .fill(theme::raised())
                        .border(1.0, theme::line())
                        .hover(theme::hover())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| st.panic_audition())
                        .child(mono("Off", 8.0, 620.0, theme::dim())),
                ),
        );

    row()
        .key("kb-panel")
        .size(w, h)
        .padding(pad)
        .gap(8.0)
        .items_center()
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(view_strip(&s.keyboard, &opts, bindings))
        .child(actions)
}
