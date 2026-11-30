//! Scalable 25+ track Mixer (`Mix` dock), Signal Flow (`Flow` dock with `List` &
//! hierarchical `Graph`), and headed Device Inspector (`Inspector` rail).
//!
//! Key guarantees:
//! - Horizontal `.scroll_x().scroll_edge_fade(16.0)` strips with Master pinned right.
//! - Relative drag on ALL faders, pans, and param sliders (clicking NEVER jumps values;
//!   Shift = fine; double-click = reset to source value).
//! - Sibling controls with `.hover_alone()` (ZERO pressable inside pressable).
//! - Signal Flow `List` uses `virtual_rows` (`36px`), real live `node_micros` CPU %,
//!   and working background `Freeze`/`Unfreeze` + `Render & Play`.
//! - Signal Flow `Graph` uses `.scroll_xy().clip_rounded(0.0)` and hierarchical drill-down
//!   (`Piece -> Bus -> Track Chain`) with accurate per-bus sidechain counts.
//! - Zero `Checkpoint`/`FiniteHist`/`CachedStem` internal jargon anywhere.

use crate::mix::param_to_norm;
use crate::state::{
    DeskState, FlowDrill, FlowMode, FlowSort, FreezeStatus, MixFilter, Rail, StripInfo,
    format_pan_short,
};
use crate::theme;
use crate::widgets::{
    body_bold, body_text, button_ok, close_button, compact_button, compact_toggle, control_mono,
    control_text, dot, heading_text, link, meta_bold, meta_mono, meta_text, ms_toggle, tag,
};
use muz_types::NodeId;
use rune::{
    Color, Cursor, Drag, El, GrowthSpec, Phase, ScrollSpec, Tx, col, el, row, text,
};
use std::collections::BTreeSet;

// ============================================================================
// 1. Mix Dock: Horizontal Bus-Grouped Strips + Pinned Master
// ============================================================================

pub fn mixer_dock_panel(s: &DeskState, w: f32, h: f32, fader_h: f32, compact: bool) -> El {
    let pad = 8.0;
    let body_w = (w - pad * 2.0).max(260.0);
    let header_h = 30.0;
    let unsaved_count = s.unsaved_mix_change_count();
    let unsaved_h = if unsaved_count > 0 { 30.0 } else { 0.0 };
    let body_h = (h - pad * 2.0 - header_h - unsaved_h - if unsaved_count > 0 { 12.0 } else { 6.0 })
        .max(140.0);

    let filter_btn = |f: MixFilter, lbl: &str, tip: &str| {
        compact_toggle(format!("mix-filter-{lbl}"), lbl, s.mix_filter == f, tip)
            .on_press(move |st: &mut DeskState| st.mix_filter = f)
    };

    let header = row()
        .size(body_w, header_h)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(heading_text("Mix"))
                .child(filter_btn(
                    MixFilter::All,
                    "All",
                    "Show all track and bus strips",
                ))
                .child(filter_btn(
                    MixFilter::Tracks,
                    "Tracks",
                    "Show track strips only",
                ))
                .child(filter_btn(
                    MixFilter::Buses,
                    "Buses",
                    "Show bus strips only",
                )),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(
                    compact_toggle(
                        "mix-render-play",
                        if s.render_play_active {
                            "Back to live"
                        } else {
                            "Render & Play"
                        },
                        s.render_play_active,
                        if s.render_play_active {
                            "Stop rendered playback and return to live engine"
                        } else {
                            "Render an offline copy in the background for glitch-free listening"
                        },
                    )
                    .on_press(|st: &mut DeskState| st.start_render_and_play()),
                )
                .child(
                    compact_toggle(
                        "mix-max-btn",
                        if s.dock_maximized { "Split" } else { "Full" },
                        s.dock_maximized,
                        "Toggle full-height Mixer view",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.dock_maximized = !st.dock_maximized;
                        st.sync_live_bindings();
                    }),
                )
                .child(
                    close_button("mixer-close-btn", "Close Mix")
                        .on_press(|st: &mut DeskState| st.toggle_mix()),
                ),
        );

    let unsaved_bar = (unsaved_count > 0).then(|| {
        row()
            .key("mix-unsaved-bar")
            .size(body_w, unsaved_h)
            .px(10.0)
            .gap(10.0)
            .items_center()
            .justify_between()
            .radius(6.0)
            .fill(theme::accent_fill())
            .border(1.0, theme::accent())
            .child(meta_bold(
                format!("{unsaved_count} unsaved mix change(s)"),
                theme::text(),
            ))
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .child(
                        compact_button(
                            "mix-compare-btn",
                            "Compare",
                            "Render A/B comparison between current source and pending mix edits",
                        )
                        .on_press(|st: &mut DeskState| {
                            st.rail = Some(Rail::Review);
                            st.review_tab = crate::state::ReviewTab::PendingEdits;
                            st.prepare_live_vs_staged_abx();
                        }),
                    )
                    .child(
                        button_ok(
                            "mix-apply-all",
                            "Apply to source",
                            "Write all pending mix edits to the piece source",
                        )
                        .h(24.0)
                        .on_press(|st: &mut DeskState| st.apply_all_mix_changes()),
                    )
                    .child(
                        compact_button(
                            "mix-discard-all",
                            "Discard",
                            "Revert all unsaved mix edits back to source values",
                        )
                        .on_press(|st: &mut DeskState| st.discard_all_mix_changes()),
                    ),
            )
    });

    let strip_w = if compact { 96.0 } else { 112.0 };
    let master_w = if compact { 104.0 } else { 118.0 };
    let master_entry = s
        .strips
        .iter()
        .enumerate()
        .find(|(_, st)| st.is_bus && st.id == "master");

    let scroll_area_w = (body_w - master_w - 8.0).max(160.0);
    let strip_gap = 6.0;
    let grp_hdr_h = 22.0;
    let strip_card_h = (body_h - grp_hdr_h - 4.0).max(120.0);

    // Build bus-grouped horizontal strip row inside `.scroll_x().scroll_edge_fade(16.0)`
    let mut strips_row = row().h(body_h).gap(10.0).items_end();

    if s.mix_filter != MixFilter::Buses {
        let groups = s.bus_groups();
        for grp in &groups {
            if grp.track_indices.is_empty() {
                continue;
            }
            let grp_w = grp.track_indices.len() as f32 * strip_w
                + (grp.track_indices.len().saturating_sub(1)) as f32 * strip_gap;
            let hue = theme::bus_hue(grp.color_idx);
            let mut inner_row = row().gap(strip_gap).h(strip_card_h);
            for &ti in &grp.track_indices {
                if let Some(st) = s.strips.get(ti) {
                    inner_row = inner_row.child(channel_strip_card(
                        s,
                        st,
                        ti,
                        strip_w,
                        strip_card_h,
                        fader_h,
                        hue,
                        compact,
                    ));
                }
            }
            let grp_col = col()
                .key(format!("mix-grp-{}", grp.bus_id))
                .w(grp_w)
                .h(body_h)
                .gap(4.0)
                .child(
                    row()
                        .w(grp_w)
                        .h(grp_hdr_h)
                        .px(6.0)
                        .gap(6.0)
                        .items_center()
                        .radius(4.0)
                        .fill(theme::surface())
                        .child(dot(6.0, hue))
                        .child(
                            meta_bold(&grp.display_name, theme::dim())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&grp.display_name),
                        ),
                )
                .child(inner_row);
            strips_row = strips_row.child(grp_col);
        }
    }

    if s.mix_filter != MixFilter::Tracks {
        let sub_buses: Vec<(usize, &StripInfo)> = s
            .strips
            .iter()
            .enumerate()
            .filter(|(_, st)| st.is_bus && st.id != "master")
            .collect();
        if !sub_buses.is_empty() {
            let buses_w = sub_buses.len() as f32 * strip_w
                + (sub_buses.len().saturating_sub(1)) as f32 * strip_gap;
            let mut b_row = row().gap(strip_gap).h(strip_card_h);
            for (idx, st) in sub_buses {
                b_row = b_row.child(channel_strip_card(
                    s,
                    st,
                    idx,
                    strip_w,
                    strip_card_h,
                    fader_h,
                    theme::accent(),
                    compact,
                ));
            }
            strips_row = strips_row.child(
                col()
                    .key("mix-grp-buses")
                    .w(buses_w)
                    .h(body_h)
                    .gap(4.0)
                    .child(
                        row()
                            .w(buses_w)
                            .h(grp_hdr_h)
                            .px(6.0)
                            .gap(6.0)
                            .items_center()
                            .radius(4.0)
                            .fill(theme::surface())
                            .child(dot(6.0, theme::accent()))
                            .child(meta_bold("Buses", theme::dim())),
                    )
                    .child(b_row),
            );
        }
    }

    let scrollable_strips = el()
        .key("mixer-strips-scroll")
        .size(scroll_area_w, body_h)
        .scroll_x()
        .scroll_edge_fade(16.0)
        .clip_rounded(4.0)
        .child(strips_row);

    let pinned_master = if let Some((mi, mstrip)) = master_entry {
        col()
            .key("mix-pinned-master")
            .w(master_w)
            .h(body_h)
            .gap(4.0)
            .child(
                row()
                    .w(master_w)
                    .h(grp_hdr_h)
                    .px(6.0)
                    .gap(6.0)
                    .items_center()
                    .radius(4.0)
                    .fill(theme::ok_fill())
                    .child(dot(6.0, theme::ok()))
                    .child(meta_bold("Master", theme::ok())),
            )
            .child(channel_strip_card(
                s,
                mstrip,
                mi,
                master_w,
                strip_card_h,
                fader_h,
                theme::ok(),
                compact,
            ))
    } else {
        el().size(master_w, body_h)
    };

    let strips_deck = row()
        .size(body_w, body_h)
        .gap(8.0)
        .clip_rounded(0.0)
        .child(scrollable_strips)
        .child(pinned_master);

    col()
        .key("mixer-dock")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(header)
        .children(unsaved_bar)
        .child(strips_deck)
}

#[allow(clippy::too_many_arguments)]
fn channel_strip_card(
    s: &DeskState,
    strip: &StripInfo,
    idx: usize,
    w: f32,
    h: f32,
    fader_h: f32,
    accent: Color,
    _compact: bool,
) -> El {
    let inner_w = (w - 14.0).max(74.0);
    let inspected = s.selected_flow_node == Some(strip.node_id) && s.rail == Some(Rail::Inspector);
    let strip_nid = strip.node_id;
    let frozen = !strip.is_bus && s.freeze_status_for(&strip.id) == FreezeStatus::Frozen;

    let fader_norm = ((strip.gain_db + 60.0) / 66.0).clamp(0.0, 1.0);
    let eff_fader_h = (h - 178.0).clamp(44.0, fader_h.max(64.0));
    let gain_dirty = (strip.gain_db - strip.default_gain_db).abs() > 0.05;
    let pan_dirty = (strip.pan - strip.default_pan).abs() > 0.02;

    let (meter_l_el, meter_r_el) = match strip.telemetry_index {
        Some(ti) => {
            let bl = s
                .live
                .strip_l
                .get(ti)
                .map(|b| b.vertical_el(6.0, eff_fader_h, theme::well()))
                .unwrap_or_else(|| el().size(6.0, eff_fader_h).fill(theme::well()));
            let br = s
                .live
                .strip_r
                .get(ti)
                .map(|b| b.vertical_el(6.0, eff_fader_h, theme::well()))
                .unwrap_or_else(|| el().size(6.0, eff_fader_h).fill(theme::well()));
            (bl, br)
        }
        None => (
            s.live.master_l.vertical_el(6.0, eff_fader_h, theme::well()),
            s.live.master_r.vertical_el(6.0, eff_fader_h, theme::well()),
        ),
    };

    // RELATIVE DRAG Fader — clicking NEVER jumps! Shift = fine; double-click = reset!
    let init_gain = strip.gain_db;
    let default_gain = strip.default_gain_db;
    let fill_h = (eff_fader_h * fader_norm).max(4.0);
    let fader_bar = el()
        .key(format!("strip-fader-{idx}"))
        .size(20.0, eff_fader_h)
        .radius(4.0)
        .fill(theme::well())
        .border(1.0, theme::line_strong())
        .cursor(Cursor::ResizeRow)
        .help(format!(
            "Gain {:+.1} dB (source {:+.1} dB) · drag vertically, Shift for fine, double-click to reset",
            strip.gain_db, default_gain
        ))
        .on_double_press(move |st: &mut DeskState| st.set_strip_gain_db(idx, default_gain, true))
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => {
                // Record starting value — NEVER jump on click!
                d.data = init_gain;
            }
            Phase::Move => {
                let scale = if tx.mods().shift { 0.10 } else { 0.42 };
                let next = (d.data - d.dy * scale).clamp(-60.0, 6.0);
                st.set_strip_gain_db(idx, next, false);
            }
            Phase::Up => {
                if d.cancelled() {
                    st.set_strip_gain_db(idx, d.data, false);
                } else if d.dy.abs() > 1.5 {
                    let scale = if tx.mods().shift { 0.10 } else { 0.42 };
                    let next = (d.data - d.dy * scale).clamp(-60.0, 6.0);
                    st.set_strip_gain_db(idx, next, true);
                }
            }
        })
        .child(
            el().size(18.0, fill_h)
                .radius(3.0)
                .fill(theme::accent_fill())
                .absolute(1.0, (eff_fader_h - fill_h).max(0.0)),
        )
        .child(
            el().size(20.0, 5.0)
                .radius(2.0)
                .fill(theme::text())
                .absolute(0.0, (eff_fader_h - fill_h).clamp(0.0, eff_fader_h - 5.0)),
        );

    // RELATIVE DRAG Pan — clicking NEVER jumps! Shift = fine; double-click = reset!
    let pan_str = format_pan_short(strip.pan);
    let init_pan = strip.pan;
    let default_pan = strip.default_pan;
    let pan_ctrl = row()
        .key(format!("strip-pan-{idx}"))
        .w(inner_w)
        .h(22.0)
        .px(6.0)
        .items_center()
        .justify_between()
        .radius(4.0)
        .fill(theme::well())
        .border(1.0, if pan_dirty { theme::accent() } else { theme::line() })
        .cursor(Cursor::ResizeColumn)
        .help(format!(
            "Pan {pan_str} (source {}) · drag left/right, Shift for fine, double-click to reset",
            format_pan_short(default_pan)
        ))
        .on_double_press(move |st: &mut DeskState| st.set_strip_pan(idx, default_pan, true))
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => d.data = init_pan,
            Phase::Move => {
                let denom = if tx.mods().shift { 220.0 } else { 64.0 };
                let next = (d.data + d.dx / denom).clamp(-1.0, 1.0);
                st.set_strip_pan(idx, next, false);
            }
            Phase::Up => {
                if d.cancelled() {
                    st.set_strip_pan(idx, d.data, false);
                } else if d.dx.abs() > 1.5 {
                    let denom = if tx.mods().shift { 220.0 } else { 64.0 };
                    let next = (d.data + d.dx / denom).clamp(-1.0, 1.0);
                    st.set_strip_pan(idx, next, true);
                }
            }
        })
        .child(meta_text("Pan", theme::faint()))
        .child(meta_mono(&pan_str, theme::dim()));

    // Strip name header button -> opens headed Inspector rail (sibling, not wrapping M/S!)
    let name_btn = col()
        .key(format!("strip-name-{idx}"))
        .w(inner_w)
        .px(4.0)
        .py(3.0)
        .gap(2.0)
        .radius(4.0)
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(format!("Inspect {} devices and parameters", strip.id))
        .on_press(move |st: &mut DeskState| st.open_inspector_for_node(strip_nid))
        .child(
            control_text(&strip.id, theme::text())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&strip.id),
        )
        .child(if frozen {
            meta_bold("Frozen", theme::frozen())
        } else {
            meta_text(&strip.device_label, theme::faint())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&strip.device_label)
        });

    let out_target = strip.output_target.clone();
    let bus_link = if strip.id == "master" {
        meta_text("→ Stereo out", theme::faint())
    } else {
        let out_clone = out_target.clone();
        link(
            format!("strip-out-{idx}"),
            format!("→ {out_target}"),
            format!("Inspect output bus {out_target}"),
        )
        .on_press(move |st: &mut DeskState| {
            if let Some(bus_strip) = st.strips.iter().find(|s| s.is_bus && s.id == out_clone) {
                let nid = bus_strip.node_id;
                st.open_inspector_for_node(nid);
            }
        })
    };

    col()
        .key(format!("strip-card-{idx}"))
        .size(w, h)
        .padding(7.0)
        .justify_between()
        .radius(6.0)
        .fill(if inspected {
            theme::focus_card()
        } else if strip.is_bus {
            theme::surface()
        } else {
            theme::bg()
        })
        .border(
            1.0,
            if inspected {
                theme::accent()
            } else {
                theme::line()
            },
        )
        .clip_rounded(6.0)
        .child(
            col()
                .w(inner_w)
                .gap(4.0)
                .child(el().size(inner_w, 3.0).radius(1.5).fill(accent))
                .child(name_btn),
        )
        .child(
            row()
                .w(inner_w)
                .items_center()
                .justify_center()
                .gap(5.0)
                .child(fader_bar)
                .child(meter_l_el)
                .child(meter_r_el),
        )
        .child(
            col()
                .w(inner_w)
                .gap(4.0)
                .items_center()
                .child(
                    row()
                        .items_center()
                        .gap(4.0)
                        .children(gain_dirty.then(|| dot(5.0, theme::accent())))
                        .child(meta_mono(format!("{:+.1} dB", strip.gain_db), theme::text())),
                )
                .child(pan_ctrl)
                .child(
                    row()
                        .gap(4.0)
                        .items_center()
                        .justify_center()
                        .child(
                            ms_toggle(format!("strip-M-{idx}"), true, strip.mute, &strip.id)
                                .on_press(move |st: &mut DeskState| st.toggle_mute(idx)),
                        )
                        .child(
                            ms_toggle(format!("strip-S-{idx}"), false, strip.solo, &strip.id)
                                .on_press(move |st: &mut DeskState| st.toggle_solo(idx)),
                        ),
                )
                .child(bus_link),
        )
}

// ============================================================================
// 2. Signal Flow Dock: List (default, virtualized CPU + Freeze) & Hierarchical Graph
// ============================================================================

pub fn flow_dock_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 8.0;
    let body_w = (w - pad * 2.0).max(260.0);
    let header_h = 30.0;
    let body_h = (h - pad * 2.0 - header_h - 6.0).max(140.0);

    let mode_btn = |mode: FlowMode, lbl: &str, tip: &str| {
        compact_toggle(format!("flow-mode-{lbl}"), lbl, s.flow_mode == mode, tip)
            .on_press(move |st: &mut DeskState| st.flow_mode = mode)
    };

    let sort_btn = (s.flow_mode == FlowMode::List).then(|| {
        compact_button(
            "flow-sort-btn",
            match s.flow_sort {
                FlowSort::Routing => "Sort: Routing ▾",
                FlowSort::Cpu => "Sort: CPU ▾",
            },
            "Switch Signal flow list sort order",
        )
        .on_press(|st: &mut DeskState| {
            st.flow_sort = match st.flow_sort {
                FlowSort::Routing => FlowSort::Cpu,
                FlowSort::Cpu => FlowSort::Routing,
            };
        })
    });

    let header = row()
        .size(body_w, header_h)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(heading_text("Signal flow"))
                .child(mode_btn(
                    FlowMode::List,
                    "List",
                    "Scrollable table of tracks, buses, live CPU %, and Freeze controls",
                ))
                .child(mode_btn(
                    FlowMode::Graph,
                    "Graph",
                    "Hierarchical routing diagram (Piece -> Bus -> Track chain)",
                ))
                .children(sort_btn),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(
                    compact_button(
                        "flow-measure-cpu",
                        "Measure CPU",
                        "Run a quick background offline pass to measure per-track CPU cost",
                    )
                    .on_press(|st: &mut DeskState| st.start_measure_cpu()),
                )
                .child(
                    compact_toggle(
                        "flow-render-play",
                        if s.render_play_active {
                            "Back to live"
                        } else {
                            "Render & Play"
                        },
                        s.render_play_active,
                        "Render the piece in the background for glitch-free audition playback",
                    )
                    .on_press(|st: &mut DeskState| st.start_render_and_play()),
                )
                .child(
                    compact_toggle(
                        "flow-max-btn",
                        if s.dock_maximized { "Split" } else { "Full" },
                        s.dock_maximized,
                        "Toggle full-height Signal flow view",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.dock_maximized = !st.dock_maximized;
                        st.sync_live_bindings();
                    }),
                )
                .child(
                    close_button("flow-close-btn", "Close Signal flow")
                        .on_press(|st: &mut DeskState| st.toggle_flow()),
                ),
        );

    let body = match s.flow_mode {
        FlowMode::List => flow_list_view(s, body_w, body_h, compact),
        FlowMode::Graph => flow_graph_view(s, body_w, body_h, compact),
    };

    col()
        .key("flow-dock")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(header)
        .child(body)
}

fn flow_list_view(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let row_h = 36.0_f32;
    let col_hdr_h = 26.0_f32;
    let master_h = 38.0_f32;
    let list_h = (h - col_hdr_h - master_h - 8.0).max(72.0);

    // Build ordered non-master row indices (respecting Routing vs CPU sort)
    let mut row_indices: Vec<usize> = s
        .strips
        .iter()
        .enumerate()
        .filter(|(_, st)| !(st.is_bus && st.id == "master"))
        .map(|(i, _)| i)
        .collect();

    if s.flow_sort == FlowSort::Cpu {
        row_indices.sort_by(|&a, &b| {
            let ca = s.strip_cpu_pct(&s.strips[a]);
            let cb = s.strip_cpu_pct(&s.strips[b]);
            cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let row_count = row_indices.len();
    let sort_ver = match s.flow_sort {
        FlowSort::Routing => 1u64,
        FlowSort::Cpu => 2u64,
    };

    let dest_w = if compact { 104.0 } else { 132.0 };
    let cpu_w = if compact { 96.0 } else { 126.0 };
    let state_w = if compact { 82.0 } else { 96.0 };
    let actions_w = if compact { 146.0 } else { 164.0 };

    let col_hdr = row()
        .size(w, col_hdr_h)
        .px(10.0)
        .gap(8.0)
        .items_center()
        .fill(theme::surface())
        .radius(5.0)
        .child(meta_bold("Name", theme::dim()).grow(1.0).min_w(0.0))
        .child(meta_bold("Goes to", theme::dim()).w(dest_w))
        .child(meta_bold("Live CPU", theme::dim()).w(cpu_w))
        .child(meta_bold("State", theme::dim()).w(state_w))
        .child(meta_bold("Controls", theme::dim()).w(actions_w));

    let rows_version = (row_count as u64)
        .wrapping_mul(31)
        .wrapping_add(sort_ver)
        .wrapping_add(s.revision.wrapping_mul(17));

    let list_el = col()
        .key("flow-list-rows")
        .w(w)
        .growth(GrowthSpec::default())
        .virtual_rows_version(rows_version)
        .virtual_rows(
            row_count,
            row_h,
            move |_st: &DeskState, ri| format!("flow-row-{ri}").into(),
            move |st: &DeskState, ri| {
                // Recompute the matching index dynamically against current `st`
                let mut indices: Vec<usize> = st
                    .strips
                    .iter()
                    .enumerate()
                    .filter(|(_, strip)| !(strip.is_bus && strip.id == "master"))
                    .map(|(i, _)| i)
                    .collect();
                if st.flow_sort == FlowSort::Cpu {
                    indices.sort_by(|&a, &b| {
                        let ca = st.strip_cpu_pct(&st.strips[a]);
                        let cb = st.strip_cpu_pct(&st.strips[b]);
                        cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal)
                    });
                }
                let Some(&strip_idx) = indices.get(ri) else {
                    return el().size(w, row_h);
                };
                let strip = &st.strips[strip_idx];
                let selected = st.selected_flow_node == Some(strip.node_id);
                let cpu = st.strip_cpu_pct(strip);
                let cpu_bar_w = ((cpu / 35.0).clamp(0.0, 1.0) * 44.0).round();
                let cpu_col = if cpu > 20.0 {
                    theme::bad()
                } else if cpu > 10.0 {
                    theme::warn()
                } else {
                    theme::ok()
                };
                let freeze_st = if strip.is_bus {
                    FreezeStatus::Live
                } else {
                    st.freeze_status_for(&strip.id)
                };
                let (state_lbl, state_bg, state_fg) = match &freeze_st {
                    FreezeStatus::Live => ("Live".to_owned(), theme::surface(), theme::dim()),
                    FreezeStatus::Queued => ("Queued".to_owned(), theme::accent_fill(), theme::text()),
                    FreezeStatus::Freezing(p) => {
                        (format!("Freezing {p}%"), theme::accent_fill(), theme::text())
                    }
                    FreezeStatus::Frozen => ("Frozen".to_owned(), theme::frozen_fill(), theme::frozen()),
                    FreezeStatus::OutOfDate => {
                        ("Out of date".to_owned(), theme::warn_fill(), theme::warn())
                    }
                    FreezeStatus::Failed(_) => ("Failed".to_owned(), theme::bad_fill(), theme::bad()),
                };

                let nid = strip.node_id;
                let hue = if strip.is_bus {
                    theme::accent()
                } else {
                    theme::track(strip_idx)
                };

                // Sibling controls — NEVER pressable inside pressable!
                let name_btn = row()
                    .key(format!("fl-name-{strip_idx}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .h(row_h - 6.0)
                    .px(6.0)
                    .gap(8.0)
                    .items_center()
                    .radius(5.0)
                    .hover(theme::hover())
                    .press(theme::press())
                    .cursor(Cursor::Default)
                    .help(format!("Inspect {} chain and parameters", strip.id))
                    .on_press(move |state: &mut DeskState| state.open_inspector_for_node(nid))
                    .child(el().size(3.5, 18.0).radius(2.0).fill(hue))
                    .child(
                        body_bold(&strip.id, theme::text())
                            .min_w(0.0)
                            .truncate()
                            .help_when_truncated(&strip.id),
                    )
                    .children(strip.is_bus.then(|| tag("Bus", theme::surface(), theme::accent())));

                let freeze_btn = if strip.is_bus {
                    el().w(78.0)
                } else {
                    let (btn_lbl, tip) = match &freeze_st {
                        FreezeStatus::Frozen => (
                            "Unfreeze",
                            "Return this track to live synthesis",
                        ),
                        FreezeStatus::Freezing(_) | FreezeStatus::Queued => (
                            "Cancel",
                            "Cancel freezing this track",
                        ),
                        FreezeStatus::OutOfDate => (
                            "Refreeze",
                            "Re-render cached stem to match updated source",
                        ),
                        _ => (
                            "Freeze",
                            "Render track to cached audio in background (fader, pan, M/S stay live)",
                        ),
                    };
                    compact_button(format!("fl-freeze-{strip_idx}"), btn_lbl, tip)
                        .w(78.0)
                        .hover_alone()
                        .on_press(move |state: &mut DeskState| state.toggle_freeze_track(strip_idx))
                };

                row()
                    .size(w, row_h)
                    .px(8.0)
                    .gap(8.0)
                    .items_center()
                    .fill(if selected {
                        theme::focus_card()
                    } else if ri % 2 == 0 {
                        theme::bg()
                    } else {
                        theme::well()
                    })
                    .border(1.0, theme::line())
                    .child(name_btn)
                    .child(
                        meta_text(&strip.output_target, theme::dim())
                            .w(dest_w)
                            .truncate()
                            .help_when_truncated(&strip.output_target),
                    )
                    .child(
                        row()
                            .w(cpu_w)
                            .items_center()
                            .gap(6.0)
                            .child(
                                el().size(44.0, 6.0)
                                    .radius(3.0)
                                    .fill(theme::surface())
                                    .child(el().size(cpu_bar_w, 6.0).radius(3.0).fill(cpu_col)),
                            )
                            .child(meta_mono(format!("{cpu:4.1}%"), theme::dim())),
                    )
                    .child(
                        row()
                            .w(state_w)
                            .items_center()
                            .child(tag(state_lbl, state_bg, state_fg)),
                    )
                    .child(
                        row()
                            .w(actions_w)
                            .items_center()
                            .justify_end()
                            .gap(4.0)
                            .child(
                                ms_toggle(format!("fl-M-{strip_idx}"), true, strip.mute, &strip.id)
                                    .on_press(move |state: &mut DeskState| {
                                        state.toggle_mute(strip_idx)
                                    }),
                            )
                            .child(
                                ms_toggle(format!("fl-S-{strip_idx}"), false, strip.solo, &strip.id)
                                    .on_press(move |state: &mut DeskState| {
                                        state.toggle_solo(strip_idx)
                                    }),
                            )
                            .child(freeze_btn),
                    )
            },
        );

    let scroll_list = el()
        .key("flow-list-scroll")
        .size(w, list_h)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.0)
        .child(list_el);

    // Pinned Master row at bottom
    let master_row = if let Some((mi, m)) = s
        .strips
        .iter()
        .enumerate()
        .find(|(_, st)| st.is_bus && st.id == "master")
    {
        let nid = m.node_id;
        let m_cpu = s.strip_cpu_pct(m);
        row()
            .key("flow-master-pinned")
            .size(w, master_h)
            .px(10.0)
            .gap(8.0)
            .items_center()
            .justify_between()
            .radius(5.0)
            .fill(theme::surface())
            .border(1.0, theme::ok())
            .child(
                row()
                    .items_center()
                    .gap(8.0)
                    .px(6.0)
                    .h(28.0)
                    .radius(4.0)
                    .hover(theme::hover())
                    .cursor(Cursor::Default)
                    .help("Inspect Master output chain")
                    .on_press(move |st: &mut DeskState| st.open_inspector_for_node(nid))
                    .child(dot(7.0, theme::ok()))
                    .child(body_bold("Master", theme::text()))
                    .child(meta_text("Pinned output", theme::dim())),
            )
            .child(
                row()
                    .items_center()
                    .gap(10.0)
                    .child(meta_mono(format!("Node {m_cpu:.1}%"), theme::dim()))
                    .child(
                        text("Master -inf dBFS")
                            .font(theme::type_meta_mono())
                            .color(theme::ok())
                            .live_text(&s.live.master_text),
                    )
                    .child(
                        ms_toggle("fl-master-M", true, m.mute, "Master")
                            .on_press(move |st: &mut DeskState| st.toggle_mute(mi)),
                    ),
            )
    } else {
        el().size(w, master_h)
    };

    col()
        .size(w, h)
        .gap(4.0)
        .clip_rounded(0.0)
        .child(col_hdr)
        .child(scroll_list)
        .child(master_row)
}

// ============================================================================
// 3. Signal Flow Hierarchical Graph (`.scroll_xy().clip_rounded(0.0)`)
// ============================================================================

fn flow_graph_view(s: &DeskState, w: f32, h: f32, _compact: bool) -> El {
    let crumb_h = 28.0;
    let canvas_h = (h - crumb_h - 6.0).max(100.0);

    // Breadcrumb navigation + Up button
    let mut crumbs = row().items_center().gap(6.0).child(
        link("fg-crumb-piece", &s.topology.piece_name, "Return to top-level piece bus overview")
            .on_press(|st: &mut DeskState| st.flow_drill = FlowDrill::Piece),
    );
    match &s.flow_drill {
        FlowDrill::Piece => {}
        FlowDrill::Bus(bus_id) => {
            crumbs = crumbs
                .child(meta_text("›", theme::faint()))
                .child(body_bold(theme::humanize_bus_name(bus_id), theme::text()));
        }
        FlowDrill::Track(ti) => {
            if let Some(tr) = s.topology.tracks.get(*ti) {
                let bid = tr.output_bus.clone();
                crumbs = crumbs
                    .child(meta_text("›", theme::faint()))
                    .child(
                        link("fg-crumb-bus", theme::humanize_bus_name(&bid), "Back to bus")
                            .on_press(move |st: &mut DeskState| {
                                st.flow_drill = FlowDrill::Bus(bid.clone());
                            }),
                    )
                    .child(meta_text("›", theme::faint()))
                    .child(body_bold(&tr.track_id, theme::text()));
            }
        }
        FlowDrill::Device(nid) => {
            crumbs = crumbs
                .child(meta_text("›", theme::faint()))
                .child(body_bold(format!("Device #{}", nid.0), theme::text()));
        }
    }

    let crumb_bar = row()
        .size(w, crumb_h)
        .px(8.0)
        .items_center()
        .justify_between()
        .radius(5.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(crumbs)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(meta_text(
                    "Click selects · Open › drills in · Backspace goes up",
                    theme::faint(),
                ))
                .children((s.flow_drill != FlowDrill::Piece).then(|| {
                    compact_button("fg-up-btn", "↑ Up", "Go up one routing level")
                        .help_keys(["Backspace"])
                        .on_press(|st: &mut DeskState| match &st.flow_drill {
                            FlowDrill::Device(_) => {
                                st.flow_drill = FlowDrill::Track(st.selected_track);
                            }
                            FlowDrill::Track(ti) => {
                                if let Some(tr) = st.topology.tracks.get(*ti) {
                                    st.flow_drill = FlowDrill::Bus(tr.output_bus.clone());
                                } else {
                                    st.flow_drill = FlowDrill::Piece;
                                }
                            }
                            FlowDrill::Bus(_) | FlowDrill::Piece => {
                                st.flow_drill = FlowDrill::Piece;
                            }
                        })
                })),
        );

    let card_w = 224.0_f32;
    let card_h = 64.0_f32;
    let card_gap = 10.0_f32;

    // Helper: count sidechain edges targeting ONLY this specific bus/node set (fixes global count bug!)
    let sidechain_count_for = |node_ids: &[NodeId]| -> usize {
        let set: BTreeSet<NodeId> = node_ids.iter().copied().collect();
        s.topology
            .edges
            .iter()
            .filter(|e| e.is_sidechain && set.contains(&e.to))
            .count()
    };

    let graph_content = match &s.flow_drill {
        FlowDrill::Piece => {
            let groups = s.bus_groups();
            let show_grouped = s.topology.tracks.len() > 16 || groups.len() > 4;

            let mut col1 = col().w(card_w).gap(card_gap);
            if show_grouped {
                for grp in &groups {
                    let bid = grp.bus_id.clone();
                    let bid_open = grp.bus_id.clone();
                    let hue = theme::bus_hue(grp.color_idx);
                    let mut grp_cpu = 0.0_f32;
                    let mut frozen_n = 0usize;
                    for &ti in &grp.track_indices {
                        if let Some(st) = s.strips.get(ti) {
                            grp_cpu += s.strip_cpu_pct(st);
                            if s.freeze_status_for(&st.id) == FreezeStatus::Frozen {
                                frozen_n += 1;
                            }
                        }
                    }
                    let sub = if frozen_n > 0 {
                        format!(
                            "{} tracks · {frozen_n} frozen · {grp_cpu:.1}%",
                            grp.track_indices.len()
                        )
                    } else {
                        format!("{} tracks · {grp_cpu:.1}% CPU", grp.track_indices.len())
                    };
                    let target_nid = grp
                        .bus_strip_idx
                        .and_then(|bi| s.strips.get(bi))
                        .map(|st| st.node_id)
                        .or_else(|| {
                            grp.track_indices
                                .first()
                                .and_then(|&ti| s.strips.get(ti))
                                .map(|st| st.node_id)
                        });
                    col1 = col1.child(graph_node_card(
                        format!("fg-grp-{}", grp.bus_id),
                        card_w,
                        card_h,
                        &grp.display_name,
                        &sub,
                        hue,
                        target_nid.is_some_and(|n| s.selected_flow_node == Some(n)),
                        None,
                        target_nid,
                        Some(Box::new(move |st: &mut DeskState| {
                            st.flow_drill = FlowDrill::Bus(bid_open.clone());
                        })),
                        Some(bid),
                    ));
                }
            } else {
                for (i, st) in s.strips.iter().enumerate() {
                    if !st.is_bus {
                        let cpu = s.strip_cpu_pct(st);
                        let sub = format!("→ {} · {cpu:.1}%", st.output_target);
                        col1 = col1.child(graph_node_card(
                            format!("fg-trk-{i}"),
                            card_w,
                            card_h,
                            &st.id,
                            &sub,
                            theme::track(i),
                            s.selected_flow_node == Some(st.node_id),
                            None,
                            Some(st.node_id),
                            Some(Box::new(move |state: &mut DeskState| {
                                state.flow_drill = FlowDrill::Track(i);
                            })),
                            None,
                        ));
                    }
                }
            }

            // Column 2: Sub-buses (excluding master) with ACCURATE per-bus sidechain counts!
            let mut col2 = col().w(card_w).gap(card_gap);
            for (i, st) in s.strips.iter().enumerate() {
                if st.is_bus && st.id != "master" {
                    let sc = sidechain_count_for(&st.chain_nodes);
                    let cpu = s.strip_cpu_pct(st);
                    let sub = format!("→ {} · {cpu:.1}% CPU", st.output_target);
                    let bid_open = st.id.clone();
                    col2 = col2.child(graph_node_card(
                        format!("fg-bus-{i}"),
                        card_w,
                        card_h,
                        &st.id,
                        &sub,
                        theme::accent(),
                        s.selected_flow_node == Some(st.node_id),
                        (sc > 0).then(|| format!("SC {sc}")),
                        Some(st.node_id),
                        Some(Box::new(move |state: &mut DeskState| {
                            state.flow_drill = FlowDrill::Bus(bid_open.clone());
                        })),
                        None,
                    ));
                }
            }

            // Column 3: Master
            let mut col3 = col().w(card_w).gap(card_gap);
            if let Some((mi, m)) = s
                .strips
                .iter()
                .enumerate()
                .find(|(_, st)| st.is_bus && st.id == "master")
            {
                let sc = sidechain_count_for(&m.chain_nodes);
                let sub = format!("Output · {:+.1} dB", m.gain_db);
                col3 = col3.child(graph_node_card(
                    format!("fg-master-{mi}"),
                    card_w,
                    card_h,
                    "Master",
                    &sub,
                    theme::ok(),
                    s.selected_flow_node == Some(m.node_id),
                    (sc > 0).then(|| format!("SC {sc}")),
                    Some(m.node_id),
                    None,
                    None,
                ));
            }

            row()
                .padding(12.0)
                .gap(20.0)
                .items_start()
                .child(
                    col()
                        .gap(6.0)
                        .child(meta_bold(
                            if show_grouped { "Groups" } else { "Tracks" },
                            theme::dim(),
                        ))
                        .child(col1),
                )
                .child(el().pt(34.0).child(control_mono("→", theme::faint())))
                .child(
                    col()
                        .gap(6.0)
                        .child(meta_bold("Buses", theme::dim()))
                        .child(col2),
                )
                .child(el().pt(34.0).child(control_mono("→", theme::faint())))
                .child(
                    col()
                        .gap(6.0)
                        .child(meta_bold("Output", theme::dim()))
                        .child(col3),
                )
        }
        FlowDrill::Bus(bus_id) => {
            let mut tr_col = col().w(card_w).gap(card_gap);
            for (ti, tr) in s.topology.tracks.iter().enumerate() {
                if tr.output_bus == *bus_id
                    && let Some(st) = s.strips.get(ti)
                {
                    let cpu = s.strip_cpu_pct(st);
                    let sub = format!("{} · {cpu:.1}%", st.device_label);
                    tr_col = tr_col.child(graph_node_card(
                        format!("fg-btrk-{ti}"),
                        card_w,
                        card_h,
                        &st.id,
                        &sub,
                        theme::track(ti),
                        s.selected_flow_node == Some(st.node_id),
                        (s.freeze_status_for(&st.id) == FreezeStatus::Frozen)
                            .then(|| "Frozen".into()),
                        Some(st.node_id),
                        Some(Box::new(move |state: &mut DeskState| {
                            state.flow_drill = FlowDrill::Track(ti);
                        })),
                        None,
                    ));
                }
            }
            let bus_card = s
                .strips
                .iter()
                .find(|st| st.is_bus && st.id == *bus_id)
                .map(|st| {
                    let sc = sidechain_count_for(&st.chain_nodes);
                    graph_node_card(
                        format!("fg-bus-self-{}", st.id),
                        card_w,
                        card_h,
                        &st.id,
                        &format!("→ {} · {:+.1} dB", st.output_target, st.gain_db),
                        theme::accent(),
                        s.selected_flow_node == Some(st.node_id),
                        (sc > 0).then(|| format!("SC {sc}")),
                        Some(st.node_id),
                        None,
                        None,
                    )
                })
                .unwrap_or_else(|| el().w(card_w));

            row()
                .padding(12.0)
                .gap(20.0)
                .items_start()
                .child(
                    col()
                        .gap(6.0)
                        .child(meta_bold(
                            format!("Tracks in {}", theme::humanize_bus_name(bus_id)),
                            theme::dim(),
                        ))
                        .child(tr_col),
                )
                .child(el().pt(34.0).child(control_mono("→", theme::faint())))
                .child(
                    col()
                        .gap(6.0)
                        .child(meta_bold("Bus", theme::dim()))
                        .child(bus_card),
                )
        }
        FlowDrill::Track(ti) => {
            let mut chain_row = row().padding(12.0).gap(12.0).items_center();
            if let Some(st) = s.strips.get(*ti) {
                for (di, &nid) in st.chain_nodes.iter().enumerate() {
                    if di > 0 {
                        chain_row = chain_row.child(control_mono("→", theme::faint()));
                    }
                    let dev = s.topology.devices.iter().find(|d| d.node_id == nid);
                    let title = dev
                        .map(|d| d.spec.type_id.as_str())
                        .unwrap_or("device");
                    let cpu = s
                        .node_cpu_pct
                        .get(&nid)
                        .or_else(|| s.measured_cpu_pct.get(&nid))
                        .copied()
                        .unwrap_or(0.0);
                    let role = if di == 0 { "Instrument" } else { "Insert" };
                    chain_row = chain_row.child(graph_node_card(
                        format!("fg-dev-{di}"),
                        200.0,
                        card_h,
                        title,
                        &format!("{role} · {cpu:.1}% CPU"),
                        theme::track(*ti),
                        s.selected_flow_node == Some(nid),
                        None,
                        Some(st.node_id),
                        None,
                        None,
                    ));
                }
            }
            chain_row
        }
        FlowDrill::Device(_) => el().padding(12.0).child(body_text(
            "Select a device parameter in the Inspector rail on the right.",
            theme::dim(),
        )),
    };

    let scrollable_canvas = el()
        .key("flow-graph-scroll")
        .size(w, canvas_h)
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .scroll_xy()
        .clip_rounded(0.0)
        .child(graph_content);

    col()
        .size(w, h)
        .gap(6.0)
        .clip_rounded(0.0)
        .child(crumb_bar)
        .child(scrollable_canvas)
}

#[allow(clippy::too_many_arguments)]
fn graph_node_card(
    key: String,
    w: f32,
    h: f32,
    title: &str,
    sub: &str,
    accent: Color,
    selected: bool,
    badge_opt: Option<String>,
    inspect_nid: Option<NodeId>,
    on_drill: Option<Box<dyn Fn(&mut DeskState) + 'static>>,
    _bus_id: Option<String>,
) -> El {
    let mut main_btn = row()
        .key(format!("{key}-sel"))
        .grow(1.0)
        .min_w(0.0)
        .h(h - 10.0)
        .px(8.0)
        .gap(8.0)
        .items_center()
        .radius(5.0)
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(format!("Select {title} in Inspector"))
        .child(el().size(3.5, 28.0).radius(2.0).fill(accent))
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .gap(2.0)
                .child(
                    body_bold(title, theme::text())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(title),
                )
                .child(
                    meta_text(sub, theme::dim())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(sub),
                ),
        );

    if let Some(nid) = inspect_nid {
        main_btn = main_btn.on_press(move |st: &mut DeskState| st.open_inspector_for_node(nid));
    }

    let drill_btn = on_drill.map(|cb| {
        compact_button(format!("{key}-open"), "Open ›", format!("Drill into {title}"))
            .hover_alone()
            .on_press(move |st: &mut DeskState| cb(st))
    });

    row()
        .key(key)
        .size(w, h)
        .px(6.0)
        .gap(4.0)
        .items_center()
        .justify_between()
        .radius(6.0)
        .fill(if selected {
            theme::focus_card()
        } else {
            theme::panel()
        })
        .border(1.0, if selected { theme::accent() } else { theme::line_strong() })
        .clip_rounded(6.0)
        .child(main_btn)
        .children(badge_opt.map(|b| tag(b, theme::warn_fill(), theme::warn())))
        .children(drill_btn)
}

// ============================================================================
// 4. Right Inspector Rail: Headed Device Groups + Relative Parameter Sliders
// ============================================================================

pub fn device_inspector_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let inner_w = (w - pad * 2.0).max(200.0);

    let selected = s
        .selected_flow_node
        .and_then(|nid| {
            s.strips
                .iter()
                .enumerate()
                .find(|(_, st)| st.node_id == nid || st.chain_nodes.contains(&nid))
        })
        .or_else(|| s.strips.get(s.selected_track).map(|st| (s.selected_track, st)));

    let Some((si, st)) = selected else {
        return col()
            .key("inspector-rail")
            .size(w, h)
            .padding(pad)
            .gap(8.0)
            .radius(8.0)
            .fill(theme::panel())
            .border(1.0, theme::line())
            .clip_rounded(8.0)
            .child(
                row()
                    .w(inner_w)
                    .justify_between()
                    .items_center()
                    .child(heading_text("Inspector"))
                    .child(
                        close_button("insp-close-empty", "Close Inspector")
                            .on_press(|state: &mut DeskState| state.close_rail()),
                    ),
            )
            .child(body_text("Select a track or bus to inspect its chain.", theme::dim()));
    };

    let strip_id = st.id.clone();
    let strip_id_jump = strip_id.clone();
    let cpu = s.strip_cpu_pct(st);

    let header = row()
        .w(inner_w)
        .h(28.0)
        .items_center()
        .justify_between()
        .gap(6.0)
        .child(
            heading_text(&strip_id)
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&strip_id),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(
                    link(
                        "insp-jump-source",
                        "↗ Source",
                        format!("Jump to {strip_id} declaration in Source"),
                    )
                    .on_press(move |state: &mut DeskState| {
                        state.jump_to_source_for_id(&strip_id_jump)
                    }),
                )
                .child(
                    close_button("insp-close-btn", "Close Inspector")
                        .on_press(|state: &mut DeskState| state.close_rail()),
                ),
        );

    let summary = row()
        .w(inner_w)
        .px(8.0)
        .py(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .justify_between()
        .items_center()
        .child(
            meta_text(
                format!("→ {} · {:+.1} dB · {}", st.output_target, st.gain_db, format_pan_short(st.pan)),
                theme::dim(),
            )
            .truncate(),
        )
        .child(meta_mono(format!("{cpu:.1}% CPU"), theme::faint()));

    // Group parameters by headed device group (`Instrument: ...`, `Insert 1: ...`)
    let mut groups_order: Vec<(NodeId, String)> = Vec::new();
    for p in &st.params {
        if !groups_order.iter().any(|(nid, _)| *nid == p.node_id) {
            groups_order.push((p.node_id, p.device_group.clone()));
        }
    }

    let slider_w = (inner_w - 20.0).max(120.0);
    let mut groups_col = col().w(inner_w).gap(10.0);

    if groups_order.is_empty() {
        groups_col = groups_col.child(body_text(
            "No adjustable parameters on this strip.",
            theme::faint(),
        ));
    } else {
        for (dev_nid, group_title) in groups_order {
            let group_params: Vec<(usize, &_)> = st
                .params
                .iter()
                .enumerate()
                .filter(|(_, p)| p.node_id == dev_nid)
                .collect();
            let set_params: Vec<(usize, &_)> = group_params
                .iter()
                .copied()
                .filter(|(_, p)| p.explicitly_set)
                .collect();
            let other_params: Vec<(usize, &_)> = group_params
                .iter()
                .copied()
                .filter(|(_, p)| !p.explicitly_set)
                .collect();

            let expanded = s.inspector_expanded_all.contains(&dev_nid) || set_params.is_empty();
            let mut card = col()
                .key(format!("insp-grp-{}", dev_nid.0))
                .w(inner_w)
                .padding(10.0)
                .gap(8.0)
                .radius(6.0)
                .fill(theme::bg())
                .border(1.0, theme::line())
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(
                            body_bold(&group_title, theme::text())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&group_title),
                        )
                        .child(meta_mono(format!("{} params", group_params.len()), theme::faint())),
                );

            for &(pi, p) in &set_params {
                card = card.child(inspector_param_slider(si, pi, p, slider_w));
            }

            if !other_params.is_empty() {
                if !set_params.is_empty() {
                    let toggle_lbl = if expanded {
                        format!("▾ Hide all parameters ({})", other_params.len())
                    } else {
                        format!("▸ All parameters ({})", other_params.len())
                    };
                    card = card.child(
                        link(
                            format!("insp-exp-{}", dev_nid.0),
                            toggle_lbl,
                            "Expand or collapse additional device parameters",
                        )
                        .on_press(move |state: &mut DeskState| {
                            if state.inspector_expanded_all.contains(&dev_nid) {
                                state.inspector_expanded_all.remove(&dev_nid);
                            } else {
                                state.inspector_expanded_all.insert(dev_nid);
                            }
                        }),
                    );
                }
                if expanded {
                    for &(pi, p) in &other_params {
                        card = card.child(inspector_param_slider(si, pi, p, slider_w));
                    }
                }
            }

            groups_col = groups_col.child(card);
        }
    }

    col()
        .key("inspector-rail")
        .size(w, h)
        .padding(pad)
        .gap(8.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(header)
        .child(summary)
        .child(
            el().key("inspector-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .clip_rounded(4.0)
                .child(groups_col),
        )
        .child(meta_text(
            "Drag slider · Shift fine · Double-click resets",
            theme::faint(),
        ))
}

fn inspector_param_slider(
    si: usize,
    pi: usize,
    p: &crate::state::StripParamReadout,
    bar_w: f32,
) -> El {
    let init_n = p.normalized;
    let def_n = param_to_norm(p.default_value, p.scale);
    let dirty = (p.value - p.default_value).abs() > 1e-3;
    let def_fmt = crate::mix::format_param_value(p.default_value, p.scale);

    col()
        .key(format!("flow-p-{si}-{pi}"))
        .w(bar_w)
        .gap(4.0)
        .cursor(Cursor::ResizeColumn)
        .help(format!(
            "{}: {} (source {}) · drag left/right, Shift for fine, double-click to reset",
            p.label, p.formatted, def_fmt
        ))
        .on_double_press(move |state: &mut DeskState| {
            state.set_strip_param_norm(si, pi, def_n, true);
        })
        // RELATIVE DRAG — clicking NEVER jumps the parameter value!
        .on_drag(move |state: &mut DeskState, d: &mut Drag, tx: &mut Tx| match d.phase {
            Phase::Down => {
                d.data = init_n;
            }
            Phase::Move => {
                let mult = if tx.mods().shift { 0.2 } else { 1.0 };
                let next = (d.data + (d.dx / bar_w.max(80.0)) * mult).clamp(0.0, 1.0);
                state.set_strip_param_norm(si, pi, next, false);
            }
            Phase::Up => {
                if d.cancelled() {
                    state.set_strip_param_norm(si, pi, d.data, false);
                } else if d.dx.abs() > 1.5 {
                    let mult = if tx.mods().shift { 0.2 } else { 1.0 };
                    let next = (d.data + (d.dx / bar_w.max(80.0)) * mult).clamp(0.0, 1.0);
                    state.set_strip_param_norm(si, pi, next, true);
                }
            }
        })
        .child(
            row()
                .w(bar_w)
                .justify_between()
                .items_center()
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .min_w(0.0)
                        .children(dirty.then(|| dot(5.0, theme::accent())))
                        .child(
                            meta_text(&p.label, theme::dim())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&p.label),
                        ),
                )
                .child(meta_mono(&p.formatted, theme::text())),
        )
        .child(
            el().size(bar_w, 6.0)
                .radius(3.0)
                .fill(theme::surface())
                .child(
                    el().size((bar_w * p.normalized).max(4.0), 6.0)
                        .radius(3.0)
                        .fill(if dirty {
                            theme::accent()
                        } else {
                            theme::accent_fill()
                        }),
                ),
        )
}
