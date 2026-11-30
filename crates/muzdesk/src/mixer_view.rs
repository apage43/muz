//! Explicit Channel Strips, Signal-Flow DAG, and Device Parameter Inspector drawer (`mixer_dock_panel`).
//!
//! - Channel Strips: draggable vertical faders (`-60..+6 dB`), draggable pan
//!   (`-1..+1`), draggable `DeviceSpec.params` sliders sending immediate live
//!   `EngineCmd::SetDeviceParam` + coalescing `.muzdesk/changes/<ulid>.toml` on release,
//!   bus-aware M/S buttons, `RenderHorizon` badges, clickable Device Inspector, and
//!   zero-rebuild `LiveBar` meters.
//! - Signal-Flow DAG: renders real `topology.edges` (including sidechain callouts),
//!   clickable nodes opening the inline Device Parameter Inspector, and live bus M/S routing.

use crate::state::{DeskState, DockMode, StripInfo};
use crate::theme;
use crate::view::{badge, mono, ui_text};
use rune::{Color, Cursor, Drag, El, Phase, ScrollSpec, TextStyle, Tx, col, el, row, text};

pub fn mixer_dock_panel(s: &DeskState, w: f32, h: f32, fader_h: f32, compact: bool) -> El {
    let pad = 8.0;
    let header_h = if compact { 24.0 } else { 26.0 };
    let body_w = (w - pad * 2.0).max(260.0);
    let body_h = (h - pad * 2.0 - header_h - 6.0).max(110.0);

    let mode_btn = |mode: DockMode, lbl: &str| {
        let active = s.dock_mode == mode;
        el().key(format!("dock-mode-{lbl}"))
            .px(8.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(if active { theme::accent() } else { theme::raised() })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.dock_mode = mode)
            .child(mono(
                lbl,
                if compact { 8.5 } else { 9.5 },
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let header = row()
        .size(body_w, header_h)
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(mono("MIXER & SIGNAL FLOW", 9.5, 700.0, theme::faint()))
                .child(mode_btn(DockMode::ChannelStrips, "Channel Strips"))
                .child(mode_btn(DockMode::SignalFlow, "Signal Flow DAG")),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(
                    text("CPU 00.0% · 48000Hz · 0 xruns")
                        .font(TextStyle::new(9.0, 520.0).mono())
                        .color(theme::faint())
                        .live_text(&s.live.cpu_text),
                )
                .child(
                    el().px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::ok_fill())
                        .child(
                            text("Master -12.0 dBFS")
                                .font(TextStyle::new(9.0, 650.0).mono())
                                .color(theme::ok())
                                .live_text(&s.live.master_text),
                        ),
                )
                .child(
                    el().key("mixer-close-btn")
                        .px(5.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.toggle_mix())
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        );

    let content = match s.dock_mode {
        DockMode::ChannelStrips => {
            let has_inspector = s.selected_flow_node.is_some();
            let inspector_w = if has_inspector {
                if compact { 190.0 } else { 236.0 }
            } else {
                0.0
            };
            let strips_area_w = (body_w - inspector_w - if has_inspector { 8.0 } else { 0.0 }).max(260.0);
            let count = s.strips.len().max(1);
            let gap = if compact { 5.0 } else { 6.0 };
            let strip_w = ((strips_area_w - gap * (count - 1) as f32) / count as f32)
                .floor()
                .clamp(102.0, 290.0);
            let mut strips_row = row().h(body_h).gap(gap);
            for (idx, strip) in s.strips.iter().enumerate() {
                strips_row = strips_row.child(channel_strip_card(
                    s, strip, idx, strip_w, body_h, fader_h, compact,
                ));
            }
            let strips_box = el()
                .key("mixer-strips-scroll")
                .size(strips_area_w, body_h)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(strips_row);

            if let Some(insp) = device_inspector_panel(s, inspector_w, body_h, compact) {
                row()
                    .size(body_w, body_h)
                    .gap(8.0)
                    .child(strips_box)
                    .child(insp)
            } else {
                strips_box
            }
        }
        DockMode::SignalFlow => signal_flow_view(s, body_w, body_h, compact),
    };

    col()
        .key("mixer-dock")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(header)
        .child(content)
}

#[allow(clippy::too_many_arguments)]
fn channel_strip_card(
    s: &DeskState,
    strip: &StripInfo,
    idx: usize,
    w: f32,
    h: f32,
    fader_h: f32,
    compact: bool,
) -> El {
    let accent = if strip.is_bus {
        theme::accent()
    } else {
        theme::track(idx)
    };
    let (h_bg, h_fg, h_lbl) = theme::horizon_colors(&strip.horizon);

    let fader_norm = ((strip.gain_db + 60.0) / 66.0).clamp(0.0, 1.0);
    let inner_w = (w - 14.0).max(74.0);
    let inspected = s.selected_flow_node == Some(strip.node_id);
    let strip_nid = strip.node_id;

    // Draggable DeviceSpec.params sliders (live update during drag, stage ISO change on release)
    let param_slots = if h >= 260.0 { 3 } else { 2 };
    let mut params_col = col().w(inner_w).gap(if compact { 3.0 } else { 4.0 });
    for (p_idx, p) in strip.params.iter().take(param_slots).enumerate() {
        let fill_w = (inner_w * p.normalized.clamp(0.02, 1.0)).max(4.0);
        let init_norm = p.normalized;
        params_col = params_col.child(
            col()
                .key(format!("strip-{idx}-param-{p_idx}"))
                .w(inner_w)
                .gap(1.5)
                .cursor(Cursor::ResizeColumn)
                .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                    Phase::Down => {
                        d.data = init_norm;
                        let n = (d.x / inner_w.max(1.0)).clamp(0.0, 1.0);
                        st.set_strip_param_norm(idx, p_idx, n, false);
                    }
                    Phase::Move => {
                        let n = (d.x / inner_w.max(1.0)).clamp(0.0, 1.0);
                        st.set_strip_param_norm(idx, p_idx, n, false);
                    }
                    Phase::Up => {
                        if d.cancelled() {
                            st.set_strip_param_norm(idx, p_idx, d.data, false);
                        } else {
                            let n = (d.x / inner_w.max(1.0)).clamp(0.0, 1.0);
                            st.set_strip_param_norm(idx, p_idx, n, true);
                        }
                    }
                })
                .child(
                    row()
                        .w(inner_w)
                        .justify_between()
                        .child(
                            mono(&p.label, if compact { 8.0 } else { 8.5 }, 500.0, theme::faint())
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(mono(
                            &p.formatted,
                            if compact { 8.0 } else { 8.5 },
                            620.0,
                            theme::dim(),
                        )),
                )
                .child(
                    el().size(inner_w, 5.0)
                        .radius(2.5)
                        .fill(theme::well())
                        .child(el().size(fill_w, 5.0).radius(2.5).fill(accent)),
                ),
        );
    }

    let pan_str = if strip.pan.abs() < 0.02 {
        "C".into()
    } else if strip.pan < 0.0 {
        format!("L{:02}", (-strip.pan * 100.0).round() as u32)
    } else {
        format!("R{:02}", (strip.pan * 100.0).round() as u32)
    };
    let init_pan = strip.pan;

    let pan_control = el()
        .key(format!("strip-pan-{idx}"))
        .px(5.0)
        .py(2.0)
        .radius(3.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .cursor(Cursor::ResizeColumn)
        .on_double_press(move |st: &mut DeskState| st.set_strip_pan(idx, 0.0))
        .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
            Phase::Down => d.data = init_pan,
            Phase::Move => {
                let next = (d.data + d.dx / 45.0).clamp(-1.0, 1.0);
                st.set_strip_pan(idx, next);
            }
            Phase::Up if d.cancelled() => st.set_strip_pan(idx, d.data),
            Phase::Up => {}
        })
        .child(mono(
            format!("Pan {pan_str}"),
            if compact { 8.0 } else { 8.5 },
            520.0,
            theme::dim(),
        ));

    let (meter_l_el, meter_r_el) = match strip.telemetry_index {
        Some(ti) => {
            let bl = s
                .live
                .strip_l
                .get(ti)
                .map(|b| b.vertical_el(6.0, fader_h, theme::well()))
                .unwrap_or_else(|| el().size(6.0, fader_h).fill(theme::well()));
            let br = s
                .live
                .strip_r
                .get(ti)
                .map(|b| b.vertical_el(6.0, fader_h, theme::well()))
                .unwrap_or_else(|| el().size(6.0, fader_h).fill(theme::well()));
            (bl, br)
        }
        None => (
            s.live.master_l.vertical_el(6.0, fader_h, theme::well()),
            s.live.master_r.vertical_el(6.0, fader_h, theme::well()),
        ),
    };

    // Draggable vertical gain fader (-60..+6 dB)
    let init_gain = strip.gain_db;
    let default_gain = strip.default_gain_db;
    let fader_bar = {
        let fill_h = (fader_h * fader_norm).max(4.0);
        el().key(format!("strip-fader-{idx}"))
            .size(16.0, fader_h)
            .radius(3.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .cursor(Cursor::ResizeRow)
            .on_double_press(move |st: &mut DeskState| st.set_strip_gain_db(idx, default_gain))
            .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                Phase::Down => {
                    d.data = init_gain;
                    let norm = (1.0 - (d.y / fader_h.max(1.0))).clamp(0.0, 1.0);
                    st.set_strip_gain_db(idx, -60.0 + norm * 66.0);
                }
                Phase::Move => {
                    let norm = (1.0 - (d.y / fader_h.max(1.0))).clamp(0.0, 1.0);
                    st.set_strip_gain_db(idx, -60.0 + norm * 66.0);
                }
                Phase::Up if d.cancelled() => st.set_strip_gain_db(idx, d.data),
                Phase::Up => {}
            })
            .child(
                el().size(14.0, fill_h)
                    .radius(2.0)
                    .fill(theme::accent_fill())
                    .absolute(1.0, (fader_h - fill_h).max(0.0)),
            )
            .child(
                el().size(16.0, 4.0)
                    .radius(2.0)
                    .fill(theme::text())
                    .absolute(0.0, (fader_h - fill_h).clamp(0.0, fader_h - 4.0)),
            )
    };

    let ms_btn = |lbl: &str, active: bool, active_col: Color, is_mute: bool| {
        el().key(format!("strip-{lbl}-{idx}"))
            .size(19.0, 17.0)
            .radius(3.0)
            .center()
            .fill(if active { active_col } else { theme::raised() })
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| {
                if is_mute {
                    st.toggle_mute(idx);
                } else {
                    st.toggle_solo(idx);
                }
            })
            .child(mono(
                lbl,
                8.5,
                700.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    col()
        .key(format!("strip-card-{idx}"))
        .size(w, h)
        .padding(7.0)
        .justify_between()
        .radius(6.0)
        .fill(if strip.is_bus {
            theme::surface()
        } else {
            theme::bg()
        })
        .border(
            1.0,
            if inspected || (!strip.is_bus && idx == s.selected_track) {
                theme::accent()
            } else {
                theme::line()
            },
        )
        .child(
            col()
                .w(inner_w)
                .gap(if compact { 3.0 } else { 4.0 })
                .child(el().size(inner_w, 3.0).radius(1.5).fill(accent))
                .child(
                    row()
                        .w(inner_w)
                        .justify_between()
                        .items_center()
                        .gap(4.0)
                        .child(
                            col()
                                .min_w(0.0)
                                .grow(1.0)
                                .gap(1.0)
                                .cursor(Cursor::Pointer)
                                .on_press(move |st: &mut DeskState| {
                                    if idx < st.topology.tracks.len() {
                                        st.select_track(idx);
                                    }
                                    st.selected_flow_node = if st.selected_flow_node == Some(strip_nid) {
                                        None
                                    } else {
                                        Some(strip_nid)
                                    };
                                })
                                .child(
                                    ui_text(
                                        &strip.id,
                                        if compact { 10.0 } else { 11.0 },
                                        660.0,
                                        theme::text(),
                                    )
                                    .min_w(0.0)
                                    .truncate(),
                                )
                                .child(
                                    mono(
                                        &strip.device_label,
                                        if compact { 8.0 } else { 8.5 },
                                        500.0,
                                        if inspected { theme::accent() } else { theme::faint() },
                                    )
                                    .min_w(0.0)
                                    .truncate(),
                                ),
                        ),
                )
                .child(badge(h_lbl, h_bg, h_fg, if compact { 7.5 } else { 8.0 }))
                .child(params_col),
        )
        .child(
            col()
                .w(inner_w)
                .gap(4.0)
                .child(
                    row()
                        .w(inner_w)
                        .items_center()
                        .justify_between()
                        .child(
                            row()
                                .items_center()
                                .gap(3.0)
                                .child(fader_bar)
                                .child(meter_l_el)
                                .child(meter_r_el),
                        )
                        .child(
                            col()
                                .items_end()
                                .gap(3.0)
                                .child(mono(
                                    format!("{:+.1}dB", strip.gain_db),
                                    if compact { 8.5 } else { 9.5 },
                                    650.0,
                                    theme::text(),
                                ))
                                .child(pan_control)
                                .child(
                                    row()
                                        .gap(3.0)
                                        .child(ms_btn("M", strip.mute, theme::bad(), true))
                                        .child(ms_btn("S", strip.solo, theme::warn(), false)),
                                ),
                        ),
                )
                .child(
                    row()
                        .w(inner_w)
                        .justify_between()
                        .child(mono("OUT", 7.5, 600.0, theme::faint()))
                        .child(mono(&strip.output_target, 8.0, 550.0, theme::dim()).truncate()),
                ),
        )
}

fn signal_flow_view(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let has_inspector = s.selected_flow_node.is_some();
    let inspector_w = if has_inspector {
        if compact { 196.0 } else { 244.0 }
    } else {
        0.0
    };
    let dag_w = (w - inspector_w - if has_inspector { 8.0 } else { 0.0 }).max(360.0);
    let col_w = ((dag_w - 40.0) / 3.0).floor().max(110.0);

    let sidechain_edges: Vec<_> = s
        .topology
        .edges
        .iter()
        .filter(|e| e.is_sidechain)
        .collect();

    let make_node = |strip_idx: usize, st: &StripInfo, sub: String, accent: Color| {
        let (h_bg, h_fg, h_lbl) = theme::horizon_colors(&st.horizon);
        let nid = st.node_id;
        let selected = s.selected_flow_node == Some(nid);
        row()
            .key(format!("flow-node-{}", st.id))
            .w(col_w)
            .px(8.0)
            .py(if compact { 5.0 } else { 6.0 })
            .radius(5.0)
            .items_center()
            .justify_between()
            .fill(if selected { theme::surface() } else { theme::bg() })
            .border(1.0, if selected { theme::accent() } else { theme::line() })
            .cursor(Cursor::Pointer)
            .hover(theme::hover())
            .on_press(move |state: &mut DeskState| {
                state.selected_flow_node = Some(nid);
                if strip_idx < state.topology.tracks.len() {
                    state.select_track(strip_idx);
                }
            })
            .child(
                row()
                    .items_center()
                    .gap(5.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .child(el().size(3.0, 18.0).radius(1.5).fill(accent))
                    .child(
                        col()
                            .min_w(0.0)
                            .grow(1.0)
                            .child(ui_text(&st.id, 10.0, 650.0, theme::text()).truncate())
                            .child(mono(sub, 8.0, 500.0, theme::faint()).truncate()),
                    ),
            )
            .child(
                row()
                    .items_center()
                    .gap(3.0)
                    .child(
                        el().key(format!("flow-m-{strip_idx}"))
                            .size(15.0, 15.0)
                            .radius(3.0)
                            .center()
                            .fill(if st.mute { theme::bad() } else { theme::raised() })
                            .on_press(move |state: &mut DeskState| state.toggle_mute(strip_idx))
                            .child(mono(
                                "M",
                                7.5,
                                700.0,
                                if st.mute { theme::well() } else { theme::dim() },
                            )),
                    )
                    .child(badge(h_lbl, h_bg, h_fg, 7.5)),
            )
    };

    let mut sources = col().w(col_w).gap(4.0);
    for (i, st) in s.strips.iter().enumerate() {
        if !st.is_bus {
            sources = sources.child(make_node(
                i,
                st,
                format!("{} -> {} ({:+.1}dB)", st.device_label, st.output_target, st.gain_db),
                theme::track(i),
            ));
        }
    }

    let mut buses = col().w(col_w).gap(6.0).justify_center();
    for (i, st) in s.strips.iter().enumerate() {
        if st.is_bus && st.id != "master" {
            let sc_note = if !sidechain_edges.is_empty() {
                format!("{} · SC ({})", st.device_label, sidechain_edges.len())
            } else {
                format!("{} -> {}", st.device_label, st.output_target)
            };
            buses = buses.child(make_node(i, st, sc_note, theme::accent()));
        }
    }
    if !sidechain_edges.is_empty() {
        buses = buses.child(
            row()
                .w(col_w)
                .px(6.0)
                .py(3.0)
                .radius(4.0)
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .justify_between()
                .child(mono("SIDECHAIN EDGE", 7.5, 700.0, theme::warn()))
                .child(mono(
                    format!("{} dashed", sidechain_edges.len()),
                    7.5,
                    550.0,
                    theme::text(),
                )),
        );
    }

    let mut master_col = col().w(col_w).gap(6.0).justify_center();
    if let Some((i, st)) = s.strips.iter().enumerate().find(|(_, st)| st.id == "master") {
        master_col = master_col.child(make_node(
            i,
            st,
            format!("{} · {} edges", st.device_label, s.topology.edges.len()),
            theme::ok(),
        ));
    }

    let dag_row = row()
        .size(dag_w, h)
        .items_center()
        .justify_between()
        .child(
            el().size(col_w, h)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(sources),
        )
        .child(mono("->", 11.0, 700.0, theme::faint()))
        .child(buses)
        .child(mono("->", 11.0, 700.0, theme::faint()))
        .child(master_col);

    if let Some(insp) = device_inspector_panel(s, inspector_w, h, compact) {
        row().size(w, h).gap(8.0).child(dag_row).child(insp)
    } else {
        dag_row
    }
}

fn device_inspector_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> Option<El> {
    let sel_nid = s.selected_flow_node?;
    let (si, st) = s
        .strips
        .iter()
        .enumerate()
        .find(|(_, st)| st.node_id == sel_nid)?;

    let bar_w = (w - 18.0).max(90.0);
    let mut param_rows = col().w(bar_w).gap(6.0);
    if st.params.is_empty() {
        param_rows = param_rows.child(mono(
            "No exposed device parameters.",
            8.5,
            500.0,
            theme::faint(),
        ));
    } else {
        for (pi, p) in st.params.iter().enumerate() {
            let init_n = p.normalized;
            let def_n = crate::mix::param_to_norm(p.default_value, p.scale);
            param_rows = param_rows.child(
                col()
                    .key(format!("flow-p-{si}-{pi}"))
                    .w(bar_w)
                    .gap(2.0)
                    .cursor(Cursor::ResizeColumn)
                    .on_double_press(move |state: &mut DeskState| {
                        state.set_strip_param_norm(si, pi, def_n, true);
                    })
                    .on_drag(move |state: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                        Phase::Down => {
                            d.data = init_n;
                            state.set_strip_param_norm(
                                si,
                                pi,
                                (d.x / bar_w.max(1.0)).clamp(0.0, 1.0),
                                false,
                            );
                        }
                        Phase::Move => {
                            state.set_strip_param_norm(
                                si,
                                pi,
                                (d.x / bar_w.max(1.0)).clamp(0.0, 1.0),
                                false,
                            );
                        }
                        Phase::Up => {
                            if d.cancelled() {
                                state.set_strip_param_norm(si, pi, d.data, false);
                            } else {
                                state.set_strip_param_norm(
                                    si,
                                    pi,
                                    (d.x / bar_w.max(1.0)).clamp(0.0, 1.0),
                                    true,
                                );
                            }
                        }
                    })
                    .child(
                        row()
                            .w(bar_w)
                            .justify_between()
                            .child(
                                mono(&p.label, if compact { 8.0 } else { 8.5 }, 520.0, theme::dim())
                                    .min_w(0.0)
                                    .truncate(),
                            )
                            .child(mono(&p.formatted, 8.5, 650.0, theme::text())),
                    )
                    .child(
                        el().size(bar_w, 5.0)
                            .radius(2.5)
                            .fill(theme::surface())
                            .child(
                                el().size((bar_w * p.normalized).max(3.0), 5.0)
                                    .radius(2.5)
                                    .fill(theme::accent()),
                            ),
                    ),
            );
        }
    }

    Some(
        col()
            .key("flow-inspector")
            .size(w, h)
            .padding(8.0)
            .gap(5.0)
            .radius(6.0)
            .fill(theme::well())
            .border(1.0, theme::accent())
            .child(
                row()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        mono(
                            format!("INSPECT · {}", st.id),
                            8.5,
                            700.0,
                            theme::accent(),
                        )
                        .min_w(0.0)
                        .truncate(),
                    )
                    .child(
                        el().key("flow-insp-close")
                            .px(4.0)
                            .radius(3.0)
                            .fill(theme::raised())
                            .cursor(Cursor::Pointer)
                            .on_press(|state: &mut DeskState| state.selected_flow_node = None)
                            .child(mono("×", 9.0, 700.0, theme::dim())),
                    ),
            )
            .child(mono(
                format!("{} -> {} ({:+.1} dB)", st.device_label, st.output_target, st.gain_db),
                8.0,
                500.0,
                theme::faint(),
            ))
            .child(
                el().key("flow-insp-scroll")
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec { stick_bottom: false })
                    .child(param_rows),
            )
            .child(mono(
                "Drag to adjust · double-click resets",
                7.5,
                480.0,
                theme::faint(),
            )),
    )
}
