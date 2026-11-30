//! Responsive native `rune` UI for `mz desk` supporting both desktop (`1680x980`)
//! and compact laptop (`1280x800`) viewports with live 60fps playhead/meters,
//! full pointer/drag/keyboard interaction, and zero overlapping labels.

use crate::collab_view::collab_rail;
use crate::keys;
use crate::lanes_view::arrangement_panel;
use crate::mixer_view::mixer_dock_panel;
use crate::sketch_view::sketch_panel;
use crate::state::{AbxSide, DeskState};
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
        .px(7.0)
        .h(22.0)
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
    let (vw, vh) = s.viewport;
    let compact = vw < 1420.0 || vh < 860.0;
    let bar_h = if compact { 40.0 } else { 44.0 };
    let pad = if compact { 6.0 } else { 8.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let drawer_w = if s.library.drawer_open { 220.0 } else { 0.0 };
    let rail_w = if compact { 318.0 } else { 392.0 };
    let body_h = (vh - bar_h - pad * 2.0).max(320.0);
    let center_w = (vw
        - rail_w
        - drawer_w
        - pad * 2.0
        - gap * if s.library.drawer_open { 2.0 } else { 1.0 })
    .max(520.0);

    // Compute exact panel heights inside Center Workspace so nothing ever overflows.
    let kb_h = if compact { 96.0 } else { 108.0 };
    let remaining = (body_h - kb_h - gap * 3.0).max(300.0);
    let arr_h = (remaining * 0.33).round();
    let sketch_h = (remaining * 0.35).round();
    let dock_h = (remaining - arr_h - sketch_h).max(158.0);

    let center_col = col()
        .key("center-col")
        .size(center_w, body_h)
        .gap(gap)
        .child(arrangement_panel(s, center_w, arr_h, compact))
        .child(sketch_panel(s, center_w, sketch_h, compact))
        .child(mixer_dock_panel(s, center_w, dock_h, compact))
        .child(keyboard_panel(s, center_w, kb_h, compact));

    let rail_col = collab_rail(s, rail_w, body_h, compact);

    let mut body_row = row()
        .key("desk-body")
        .size(vw, vh - bar_h)
        .padding(pad)
        .gap(gap);
    if s.library.drawer_open {
        body_row = body_row.child(library_drawer(s, drawer_w, body_h, compact));
    }
    body_row = body_row.child(center_col).child(rail_col);

    let mut root = col()
        .key("desk-root")
        .w_full()
        .h_full()
        .fill(theme::bg())
        .on_layout_tx(|st: &mut DeskState, r: [f32; 4], tx: &mut Tx| {
            if r[2] > 100.0 && r[3] > 100.0
                && ((st.viewport.0 - r[2]).abs() > 0.5 || (st.viewport.1 - r[3]).abs() > 0.5)
            {
                st.viewport = (r[2], r[3]);
                st.sync_live_bindings();
            } else {
                tx.live_only();
            }
        })
        .on_key_up(keys::on_key_up)
        .child(top_transport_bar(s, vw, bar_h, compact))
        .child(body_row);

    if let Some(modal) = switcher_overlay(s) {
        root = root.child(modal);
    }
    root
}

// ============================================================================
// 1. Top Transport, Piece Switcher, Auto-Follow & A/B/X Bar
// ============================================================================

fn top_transport_bar(s: &DeskState, vw: f32, h: f32, compact: bool) -> El {
    let meter = s.active_meter();
    let key_lbl = s.keyboard.guide.key_label();
    let tempo_lbl = s.active_tempo_label();

    let library_btn = pill(
        if s.library.drawer_open {
            theme::accent_fill()
        } else {
            theme::raised()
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
    .on_press(|st: &mut DeskState| st.library.drawer_open = !st.library.drawer_open)
    .child(mono("Lib", 9.0, 650.0, theme::text()));

    let piece_btn = row()
        .key("piece-switcher-btn")
        .items_center()
        .gap(5.0)
        .px(7.0)
        .h(24.0)
        .radius(5.0)
        .fill(theme::surface())
        .border(1.0, theme::line())
        .hover(theme::hover())
        .cursor(Cursor::Pointer)
        .on_press(|st: &mut DeskState| st.library.toggle_picker())
        .child(ui_text(
            &s.topology.piece_name,
            if compact { 12.0 } else { 13.5 },
            680.0,
            theme::text(),
        ))
        .child(mono("Ctrl+K", 8.0, 600.0, theme::faint()));

    let brand = row()
        .items_center()
        .gap(5.0)
        .child(
            el().px(6.0)
                .py(3.0)
                .radius(5.0)
                .fill(theme::accent_fill())
                .border(1.0, theme::accent())
                .child(mono(
                    "mz desk",
                    if compact { 10.0 } else { 11.0 },
                    700.0,
                    theme::text(),
                )),
        )
        .child(library_btn)
        .child(piece_btn)
        .child(badge(&key_lbl, theme::surface(), theme::dim(), 9.0));

    let play_btn = pill(
        if s.playing {
            theme::ok_fill()
        } else {
            theme::raised()
        },
        if s.playing { theme::ok() } else { theme::line() },
    )
    .key("transport-play")
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| st.toggle_play())
    .child(mono(
        if s.playing { "PAUSE" } else { "PLAY" },
        9.5,
        650.0,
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
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| st.toggle_loop())
    .child(mono("LOOP", 9.0, 650.0, theme::text()));

    let clock_box = row()
        .items_center()
        .gap(7.0)
        .px(7.0)
        .h(24.0)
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
                .font(TextStyle::new(if compact { 10.0 } else { 11.0 }, 550.0).mono())
                .color(theme::dim())
                .live_text(&s.live.secs_text),
        );

    let meter_tempo = pill(theme::surface(), theme::line())
        .child(mono(
            format!("{}/{}", meter.beats, meter.unit),
            9.5,
            650.0,
            theme::text(),
        ))
        .child(el().size(1.0, 11.0).fill(theme::line()))
        .child(mono(tempo_lbl, 9.5, 560.0, theme::dim()));

    let left_group = row()
        .items_center()
        .gap(if compact { 5.0 } else { 8.0 })
        .child(brand)
        .child(el().size(1.0, 18.0).fill(theme::line()))
        .child(play_btn)
        .child(loop_btn)
        .child(clock_box)
        .child(meter_tempo);

    // Right side: silent indicator, auto-follow / rev ready badge, QWERTY arm, A/B/X switcher
    let mut right_group = row()
        .items_center()
        .gap(if compact { 4.0 } else { 6.0 });

    if s.silent {
        right_group = right_group.child(
            pill(theme::silent_pill(), theme::silent_ink())
                .child(dot(5.5, theme::silent_ink()))
                .child(mono(
                    if compact { "silent" } else { "silent (no audio)" },
                    9.0,
                    650.0,
                    theme::silent_ink(),
                )),
        );
    }

    if s.pending_workspace.is_some() {
        right_group = right_group.child(
            pill(theme::warn_fill(), theme::warn())
                .key("rev-ready-switch")
                .cursor(Cursor::Pointer)
                .hover(theme::hover())
                .on_press(|st: &mut DeskState| st.apply_pending_workspace())
                .child(dot(5.5, theme::warn()))
                .child(mono("rev ready · Switch", 9.0, 680.0, theme::warn())),
        );
    } else {
        right_group = right_group.child(
            pill(
                if s.auto_follow {
                    theme::surface()
                } else {
                    theme::bg()
                },
                theme::line(),
            )
            .key("toggle-auto-follow")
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
            .child(dot(5.5, if s.auto_follow { theme::ok() } else { theme::faint() }))
            .child(mono(
                format!(
                    "rev {} · {}",
                    s.revision,
                    if s.auto_follow { "follow" } else { "manual" }
                ),
                if compact { 8.5 } else { 9.0 },
                560.0,
                theme::dim(),
            )),
        );
    }

    let keys_btn = pill(
        if s.qwerty_armed {
            theme::accent_fill()
        } else {
            theme::surface()
        },
        if s.qwerty_armed {
            theme::accent()
        } else {
            theme::line()
        },
    )
    .key("toggle-qwerty-keys")
    .cursor(Cursor::Pointer)
    .hover(theme::hover())
    .on_press(|st: &mut DeskState| {
        st.qwerty_armed = !st.qwerty_armed;
        if !st.qwerty_armed {
            st.panic_audition();
        }
    })
    .child(mono(
        if s.qwerty_armed { "Keys ON" } else { "Keys" },
        8.5,
        650.0,
        theme::text(),
    ));
    right_group = right_group.child(keys_btn);

    let abx_btn = |side: AbxSide| {
        let active = s.abx.active == side;
        el().key(format!("abx-{}", side.label()))
            .size(21.0, 20.0)
            .radius(4.0)
            .center()
            .fill(if active {
                theme::accent()
            } else {
                theme::raised()
            })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.switch_abx(side))
            .child(mono(
                side.label(),
                9.0,
                700.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let reveal_btn = el()
        .key("abx-reveal")
        .px(5.0)
        .h(20.0)
        .radius(4.0)
        .center()
        .fill(if s.abx.revealed {
            theme::warn_fill()
        } else {
            theme::raised()
        })
        .hover(theme::hover())
        .cursor(Cursor::Pointer)
        .on_press(|st: &mut DeskState| st.toggle_abx_reveal())
        .child(mono(
            if s.abx.revealed {
                s.abx.status_text()
            } else {
                "Reveal".into()
            },
            8.5,
            600.0,
            if s.abx.revealed {
                theme::warn()
            } else {
                theme::dim()
            },
        ));

    let abx_group = row()
        .items_center()
        .gap(3.0)
        .px(5.0)
        .h(26.0)
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, if s.abx.compare_active { theme::ok() } else { theme::line() })
        .child(mono("ABX", 8.5, 650.0, theme::faint()))
        .child(abx_btn(AbxSide::A))
        .child(abx_btn(AbxSide::B))
        .child(abx_btn(AbxSide::X))
        .child(reveal_btn);

    right_group = right_group.child(abx_group);

    row()
        .key("top-bar")
        .size(vw, h)
        .px(if compact { 8.0 } else { 10.0 })
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(left_group)
        .child(right_group)
}

// ============================================================================
// 5. Bottom `muz-kb` Virtual Keyboard Strip + Capture into Sketch
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 6.0;
    let action_w = if compact { 126.0 } else { 148.0 };
    let strip_w = (w - pad * 2.0 - action_w - 8.0).max(320.0);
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
        .padding(5.0)
        .radius(5.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            col()
                .gap(2.0)
                .child(mono(
                    format!("TARGET: {}", s.selected_track_name()),
                    8.0,
                    700.0,
                    theme::accent(),
                ))
                .child(
                    mono(&s.last_status, 8.0, 480.0, theme::faint()).truncate(),
                ),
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
                        .on_press(|st: &mut DeskState| st.capture_noodle_into_sketch())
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
