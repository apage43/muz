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

mod devices;

use crate::mix::param_to_norm;
use crate::state::{
    Control, ControlEdit, DeskState, FlowDrill, FlowMode, FlowSort, FreezeRejectReason,
    FreezeStatus, FreezeTarget, MixFilter, MixerStripMetrics, Rail, StripInfo, format_pan_short,
    freeze_reject_reason_text,
};
use crate::theme;
use crate::view::playback_source_selector;
use crate::widgets::{
    body_bold, body_text, button_disabled, button_ok, close_button, compact_button, compact_toggle,
    control_text, dot, heading_text, link, meta_bold, meta_mono, meta_text, ms_toggle, tag,
};
use muz_types::NodeId;
use rune::{
    Color, Cursor, Drag, El, GrowthSpec, LineCap, Path, Phase, ScrollSpec, Shape, Tx, canvas, col,
    el, row, text,
};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// What clicking a drillable node does to the desk.
type DrillAction = Box<dyn Fn(&mut DeskState)>;

// ============================================================================
// 1. Mix Dock: Horizontal Bus-Grouped Strips + Pinned Master
// ============================================================================

pub fn mixer_dock_panel(
    s: &DeskState,
    w: f32,
    h: f32,
    metrics: MixerStripMetrics,
    compact: bool,
) -> El {
    let pad = metrics.pad;
    let body_w = (w - pad * 2.0).max(160.0);
    let header_h = metrics.header_h;
    let body_h = metrics.body_h;
    let unsaved_count = s.unsaved_mix_change_count();
    let tight = body_w < 640.0;
    let very_tight = body_w < 540.0;

    let filter_btn = |f: MixFilter, lbl: &str, tip: &str| {
        compact_toggle(
            format!("mix-filter-{lbl}"),
            lbl,
            s.shell.mix_filter == f,
            tip,
        )
        .px(if very_tight {
            5.0
        } else if tight {
            6.0
        } else {
            9.0
        })
        .on_press(move |st: &mut DeskState| st.shell.mix_filter = f)
    };

    // Inline compact unsaved-changes actions directly inside the Mix header bar
    // (saves 36px of vertical dock height so channel strips & M/S toggles never clip!).
    let inline_unsaved = (unsaved_count > 0).then(|| {
        let mut pill = row()
            .key("mix-unsaved-bar")
            .h(24.0)
            .px(if tight { 4.0 } else { 6.0 })
            .gap(if tight { 4.0 } else { 6.0 })
            .items_center()
            .radius(5.0)
            .fill(theme::accent_fill())
            .border(1.0, theme::accent());

        if !tight {
            pill = pill.child(meta_bold(format!("{unsaved_count} unsaved"), theme::text()));
        }
        if body_w >= 760.0 {
            pill = pill.child(
                compact_button(
                    "mix-compare-btn",
                    "Compare",
                    "Render A/B comparison between current source and pending mix edits",
                )
                .h(20.0)
                .px(6.0)
                .on_press(|st: &mut DeskState| {
                    st.shell.rail = Some(Rail::Review);
                    st.shell.review_tab = crate::state::ReviewTab::PendingEdits;
                    st.prepare_live_vs_staged_abx();
                }),
            );
        }
        pill.child(
            button_ok(
                "mix-apply-all",
                if tight {
                    format!("Save {unsaved_count}")
                } else {
                    "Apply".to_owned()
                },
                format!("Write {unsaved_count} pending mix edit(s) to the piece source"),
            )
            .h(20.0)
            .px(if tight { 6.0 } else { 8.0 })
            .on_press(|st: &mut DeskState| st.apply_all_mix_changes()),
        )
        .child(
            compact_button(
                "mix-discard-all",
                "Reset",
                format!("Revert {unsaved_count} unsaved mix edit(s) back to source values"),
            )
            .h(20.0)
            .px(if tight { 5.0 } else { 7.0 })
            .on_press(|st: &mut DeskState| st.discard_all_mix_changes()),
        )
    });

    let header = row()
        .size(body_w, header_h)
        .items_center()
        .justify_between()
        .gap(6.0)
        .child(
            row()
                .items_center()
                .gap(if very_tight { 4.0 } else { 6.0 })
                .grow(1.0)
                .min_w(0.0)
                .clip_rounded(0.0)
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
                ))
                .children(inline_unsaved),
        )
        .child(
            row()
                .items_center()
                .gap(if very_tight { 4.0 } else { 6.0 })
                .child(playback_source_selector(s, "mix-src", tight))
                .child(
                    compact_toggle(
                        "mix-max-btn",
                        if s.shell.dock_maximized {
                            "Split"
                        } else {
                            "Full"
                        },
                        s.shell.dock_maximized,
                        "Toggle full-height Mixer view",
                    )
                    .px(if very_tight {
                        5.0
                    } else if tight {
                        6.0
                    } else {
                        9.0
                    })
                    .on_press(|st: &mut DeskState| {
                        st.shell.dock_maximized = !st.shell.dock_maximized;
                        st.sync_live_bindings();
                    }),
                )
                .child(
                    close_button("mixer-close-btn", "Close Mix")
                        .on_press(|st: &mut DeskState| st.toggle_mix()),
                ),
        );

    let strip_w = if compact { 96.0 } else { 112.0 };
    let master_w = if compact { 104.0 } else { 118.0 };
    let master_entry = s
        .strips
        .iter()
        .enumerate()
        .find(|(_, st)| st.is_bus && st.id == "master");

    let scroll_area_w = (body_w - master_w - 8.0).max(100.0);
    let strip_gap = 6.0;
    let grp_hdr_h = metrics.grp_hdr_h;
    let grp_gap = metrics.grp_gap;
    let strip_card_h = metrics.strip_card_h;

    // Build bus-grouped horizontal strip row inside `.scroll_x().scroll_edge_fade(16.0)`
    let mut strips_row = row().h(body_h).gap(10.0).items_end();

    if s.shell.mix_filter != MixFilter::Buses {
        let groups = s.bus_groups();
        for grp in groups {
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
                        s, st, ti, strip_w, metrics, hue, compact,
                    ));
                }
            }
            let grp_col = col()
                .key(format!("mix-grp-{}", grp.bus_id))
                .w(grp_w)
                .h(body_h)
                .gap(grp_gap)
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

    if s.shell.mix_filter != MixFilter::Tracks {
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
                    metrics,
                    theme::accent(),
                    compact,
                ));
            }
            strips_row = strips_row.child(
                col()
                    .key("mix-grp-buses")
                    .w(buses_w)
                    .h(body_h)
                    .gap(grp_gap)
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
            .gap(grp_gap)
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
                metrics,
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
        .child(strips_deck)
}

#[allow(clippy::too_many_arguments)]
fn channel_strip_card(
    s: &DeskState,
    strip: &StripInfo,
    idx: usize,
    w: f32,
    metrics: MixerStripMetrics,
    accent: Color,
    _compact: bool,
) -> El {
    let generation = s.document.source_generation;
    let gain_target = ControlEdit::new(generation, Control::Gain(idx));
    let pan_target = ControlEdit::new(generation, Control::Pan(idx));
    let h = metrics.strip_card_h;
    let card_px = 7.0;
    let card_py = metrics.card_py;
    let row_gap = metrics.row_gap;
    let inner_w = (w - card_px * 2.0).max(74.0);
    let inspected =
        s.selection.device == Some(strip.node_id) && s.shell.rail == Some(Rail::Inspector);
    let strip_nid = strip.node_id;
    let frozen = strip.id != "master" && s.freeze_status_for(&strip.id) == FreezeStatus::Frozen;
    let captured_by = s.frozen_bus_capturing_strip(&strip.id).map(str::to_owned);

    let fader_norm = ((strip.gain_db + 60.0) / 66.0).clamp(0.0, 1.0);
    // Exact single-source-of-truth fader height matching `LiveBindings::sync_from_telemetry`!
    let eff_fader_h = metrics.fader_h;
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
    let fill_h = (eff_fader_h * fader_norm).max(4.0).min(eff_fader_h);
    let fader_bar = el()
        .key(format!("strip-fader-{idx}"))
        .label(format!("{} fader",strip.id)).a11y_value(format!("{:+.1} dB",strip.gain_db))
        .size(20.0, eff_fader_h)
        .radius(4.0)
        .fill(theme::well())
        .border(1.0, theme::line_strong())
        .clip_rounded(4.0)
        .cursor(Cursor::ResizeRow)
        .help(if let Some(bus_id) = &captured_by {
            format!(
                "Fader {:+.1} dB — captured by frozen bus {bus_id} (open Inspector to unfreeze & edit)",
                strip.gain_db
            )
        } else {
            format!(
                "Fader {:+.1} dB (source {:+.1} dB) · drag vertically, Shift for fine, double-click to reset",
                strip.gain_db, default_gain
            )
        })
        .on_double_press(move |st: &mut DeskState| {
            if st.document.source_generation == generation {
                st.set_strip_gain_db(idx, default_gain, true);
            }
        })
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            if !gain_target.accepts(st, d.phase) {
                return;
            }
            match d.phase {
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
                .absolute(
                    0.0,
                    (eff_fader_h - fill_h).clamp(0.0, (eff_fader_h - 5.0).max(0.0)),
                ),
        );

    // RELATIVE DRAG Pan — clicking NEVER jumps! Shift = fine; double-click = reset!
    let pan_str = format_pan_short(strip.pan);
    let init_pan = strip.pan;
    let default_pan = strip.default_pan;
    let pan_ctrl = row()
        .key(format!("strip-pan-{idx}"))
        .w(inner_w)
        .h(metrics.pan_h)
        .px(6.0)
        .items_center()
        .justify_between()
        .radius(4.0)
        .fill(theme::well())
        .border(
            1.0,
            if pan_dirty {
                theme::accent()
            } else {
                theme::line()
            },
        )
        .cursor(Cursor::ResizeColumn)
        .help(if let Some(bus_id) = &captured_by {
            format!(
                "Pan {pan_str} — captured by frozen bus {bus_id} (open Inspector to unfreeze & edit)"
            )
        } else {
            format!(
                "Pan {pan_str} (source {}) · drag left/right, Shift for fine, double-click to reset",
                format_pan_short(default_pan)
            )
        })
        .on_double_press(move |st: &mut DeskState| {
            if st.document.source_generation == generation {
                st.set_strip_pan(idx, default_pan, true);
            }
        })
        .on_drag(
            move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                if !pan_target.accepts(st, d.phase) {
                    return;
                }
                match d.phase {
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
                }
            },
        )
        .child(meta_text("Pan", theme::faint()))
        .child(meta_mono(&pan_str, theme::dim()));

    // Strip name header button -> opens headed Inspector rail (sibling, not wrapping M/S!)
    let mut name_btn =
        crate::widgets::name_button(col(), format!("Inspect {}", strip.id), move |st| {
            st.open_inspector_for_node(strip_nid)
        })
        .key(format!("strip-name-{idx}"))
        .w(inner_w)
        .px(4.0)
        .py(if metrics.show_device_sublabel {
            2.0
        } else {
            1.0
        })
        .gap(1.0)
        .radius(4.0)
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(format!(
            "Inspect {} ({}) devices and parameters",
            strip.id, strip.device_label
        ))
        .child(
            control_text(&strip.short_name, theme::text())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&strip.id),
        );
    if metrics.show_device_sublabel {
        name_btn = name_btn.child(if frozen {
            meta_bold("Frozen", theme::frozen())
        } else if let Some(bus_id) = &captured_by {
            let lbl = format!("In {bus_id}");
            meta_bold(&lbl, theme::frozen())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(format!("Captured by frozen bus {bus_id}"))
        } else {
            meta_text(&strip.device_label, theme::faint())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&strip.device_label)
        });
    }

    let out_target = strip.output_target.clone();
    let bus_link = metrics.show_bus_footer.then(|| {
        if strip.id == "master" {
            meta_text("→ Stereo out", theme::faint())
        } else {
            let out_clone = out_target.clone();
            link(
                format!("strip-out-{idx}"),
                format!("→ {}", s.bus_label(&out_target)),
                format!("Inspect output bus {out_target}"),
            )
            .on_press(move |st: &mut DeskState| {
                if let Some(bus_strip) = st.strips.iter().find(|s| s.is_bus && s.id == out_clone) {
                    let nid = bus_strip.node_id;
                    st.open_inspector_for_node(nid);
                }
            })
        }
    });

    col()
        .key(format!("strip-card-{idx}"))
        .size(w, h)
        .px(card_px)
        .py(card_py)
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
                .gap(2.0)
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
                .child(
                    row()
                        .key(format!("mix-meter-{idx}"))
                        .gap(5.0)
                        .cursor(Cursor::Pointer)
                        .help("Trace the sounding notes or open the strip declaration")
                        .on_press_tx(move |st: &mut DeskState, tx: &mut Tx| {
                            if generation == st.document.source_generation {
                                st.jump_to_meter(idx, tx);
                            }
                        })
                        .child(meter_l_el)
                        .child(meter_r_el),
                ),
        )
        .child(
            col()
                .w(inner_w)
                .gap(row_gap)
                .items_center()
                .child(
                    row()
                        .items_center()
                        .gap(4.0)
                        .children(gain_dirty.then(|| dot(5.0, theme::accent())))
                        .child(meta_mono(
                            format!("{:+.1} dB", strip.gain_db),
                            theme::text(),
                        )),
                )
                .child(pan_ctrl)
                .child(
                    row()
                        .gap(4.0)
                        .items_center()
                        .justify_center()
                        .child(
                            ms_toggle(format!("strip-M-{idx}"), true, strip.mute, &strip.id)
                                .h(metrics.ms_h)
                                .on_press(move |st: &mut DeskState| st.toggle_mute(idx)),
                        )
                        .child(
                            ms_toggle(format!("strip-S-{idx}"), false, strip.solo, &strip.id)
                                .h(metrics.ms_h)
                                .on_press(move |st: &mut DeskState| st.toggle_solo(idx)),
                        ),
                )
                .children(bus_link),
        )
}

// ============================================================================
// 2. Signal Flow Dock: List (default, virtualized CPU + Freeze) & Hierarchical Graph
// ============================================================================

pub fn flow_dock_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 8.0;
    let body_w = (w - pad * 2.0).max(160.0);
    let header_h = 30.0;
    let body_h = (h - pad * 2.0 - header_h - 6.0).max(96.0);
    let tight = body_w < 680.0;

    let mode_btn = |mode: FlowMode, lbl: &str, tip: &str| {
        compact_toggle(
            format!("flow-mode-{lbl}"),
            lbl,
            s.shell.flow_mode == mode,
            tip,
        )
        .px(if tight { 6.0 } else { 9.0 })
        .on_press(move |st: &mut DeskState| st.shell.flow_mode = mode)
    };

    let sort_btn = (s.shell.flow_mode == FlowMode::List).then(|| {
        compact_button(
            "flow-sort-btn",
            match s.shell.flow_sort {
                FlowSort::Routing => {
                    if tight {
                        "Routing ▾"
                    } else {
                        "Sort: Routing ▾"
                    }
                }
                FlowSort::Cpu => {
                    if tight {
                        "CPU ▾"
                    } else {
                        "Sort: CPU ▾"
                    }
                }
            },
            "Switch Signal flow list sort order",
        )
        .px(if tight { 6.0 } else { 8.0 })
        .on_press(|st: &mut DeskState| {
            st.shell.flow_sort = match st.shell.flow_sort {
                FlowSort::Routing => FlowSort::Cpu,
                FlowSort::Cpu => FlowSort::Routing,
            };
        })
    });

    let header = row()
        .size(body_w, header_h)
        .items_center()
        .justify_between()
        .gap(6.0)
        .child(
            row()
                .items_center()
                .gap(if tight { 5.0 } else { 8.0 })
                .grow(1.0)
                .min_w(0.0)
                .clip_rounded(0.0)
                .child(heading_text(if tight { "Flow" } else { "Signal flow" }))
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
                .child(mode_btn(
                    FlowMode::Devices,
                    "Devices",
                    "Show the most expensive devices first and find those that need replay",
                ))
                .children(sort_btn),
        )
        .child(
            row()
                .items_center()
                .gap(if tight { 4.0 } else { 6.0 })
                .child(
                    compact_button(
                        "flow-measure-cpu",
                        if tight { "CPU" } else { "Measure CPU" },
                        "Run a quick background offline pass to measure per-track CPU cost",
                    )
                    .px(if tight { 6.0 } else { 8.0 })
                    .on_press(|st: &mut DeskState| st.start_measure_cpu()),
                )
                .child(
                    compact_toggle(
                        "flow-render-play",
                        if s.active_bounce_record_id().is_some() {
                            if tight { "Live" } else { "Back to live" }
                        } else if tight {
                            "Render"
                        } else {
                            "Render & Play"
                        },
                        s.active_bounce_record_id().is_some(),
                        "Render the piece in the background for glitch-free audition playback",
                    )
                    .px(if tight { 6.0 } else { 9.0 })
                    .on_press(|st: &mut DeskState| st.start_render_and_play()),
                )
                .child(
                    compact_toggle(
                        "flow-max-btn",
                        if s.shell.dock_maximized {
                            "Split"
                        } else {
                            "Full"
                        },
                        s.shell.dock_maximized,
                        "Toggle full-height Signal flow view",
                    )
                    .px(if tight { 6.0 } else { 9.0 })
                    .on_press(|st: &mut DeskState| {
                        st.shell.dock_maximized = !st.shell.dock_maximized;
                        st.sync_live_bindings();
                    }),
                )
                .child(
                    close_button("flow-close-btn", "Close Signal flow")
                        .on_press(|st: &mut DeskState| st.toggle_flow()),
                ),
        );

    let body = match s.shell.flow_mode {
        FlowMode::Devices => devices::panel(s, body_w, body_h),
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

fn hash_freeze_reject(reason: &FreezeRejectReason, h: &mut DefaultHasher) {
    match reason {
        FreezeRejectReason::UnknownStrip => 0u8.hash(h),
        FreezeRejectReason::MasterNotFreezable => 1u8.hash(h),
        FreezeRejectReason::EmptyBus => 2u8.hash(h),
        FreezeRejectReason::NoFreezeCut => 3u8.hash(h),
        FreezeRejectReason::ExternalSidechainTap {
            source_track,
            target_strip,
        } => {
            4u8.hash(h);
            source_track.hash(h);
            target_strip.hash(h);
        }
        FreezeRejectReason::ExternalSendTap {
            source_track,
            target_bus,
        } => {
            5u8.hash(h);
            source_track.hash(h);
            target_bus.hash(h);
        }
        FreezeRejectReason::CapturedByBus { bus_id } => {
            6u8.hash(h);
            bus_id.hash(h);
        }
    }
}

fn flow_list_view(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let row_h = 36.0_f32;
    let col_hdr_h = 26.0_f32;
    let master_h = 38.0_f32;
    let list_h = (h - col_hdr_h - master_h - 8.0).max(72.0);

    // Precompute ordered non-master row indices ONCE per build outside `virtual_rows`.
    let mut row_indices: Vec<usize> = s
        .strips
        .iter()
        .enumerate()
        .filter(|(_, st)| !(st.is_bus && st.id == "master"))
        .map(|(i, _)| i)
        .collect();

    if s.shell.flow_sort == FlowSort::Cpu {
        row_indices.sort_by(|&a, &b| {
            let ca = s.strip_cpu_pct(&s.strips[a]);
            let cb = s.strip_cpu_pct(&s.strips[b]);
            cb.partial_cmp(&ca).unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    let row_indices: Arc<[usize]> = Arc::from(row_indices);
    let row_count = row_indices.len();
    let sort_ver = match s.shell.flow_sort {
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

    // Hash all mutable row inputs so M/S toggles, selection, Freeze transitions, CPU updates,
    // source edits, and resizes ALWAYS repaint mounted virtual rows immediately.
    let mut ver_hasher = DefaultHasher::new();
    s.document.source_generation.hash(&mut ver_hasher);
    s.document.revision.hash(&mut ver_hasher);
    row_count.hash(&mut ver_hasher);
    sort_ver.hash(&mut ver_hasher);
    s.selection.device.hash(&mut ver_hasher);
    compact.hash(&mut ver_hasher);
    w.to_bits().hash(&mut ver_hasher);
    for &strip_idx in row_indices.iter() {
        strip_idx.hash(&mut ver_hasher);
        if let Some(strip) = s.strips.get(strip_idx) {
            strip.mute.hash(&mut ver_hasher);
            strip.solo.hash(&mut ver_hasher);
            ((s.strip_cpu_pct(strip) * 10.0).round() as i32).hash(&mut ver_hasher);
            s.frozen_bus_capturing_strip(&strip.id)
                .hash(&mut ver_hasher);
            match s.freeze_status_for(&strip.id) {
                FreezeStatus::Live => 0u8.hash(&mut ver_hasher),
                FreezeStatus::Queued => 1u8.hash(&mut ver_hasher),
                FreezeStatus::Freezing(p) => {
                    2u8.hash(&mut ver_hasher);
                    p.hash(&mut ver_hasher);
                }
                FreezeStatus::Frozen => 3u8.hash(&mut ver_hasher),
                FreezeStatus::OutOfDate => 4u8.hash(&mut ver_hasher),
                FreezeStatus::Failed(msg) => {
                    5u8.hash(&mut ver_hasher);
                    msg.hash(&mut ver_hasher);
                }
            }
            let target = if strip.is_bus {
                FreezeTarget::Bus(strip.id.clone())
            } else {
                FreezeTarget::Track(strip.id.clone())
            };
            match s.freeze_eligibility(target) {
                Ok(inputs) => {
                    0u8.hash(&mut ver_hasher);
                    inputs.hash(&mut ver_hasher);
                }
                Err(reason) => {
                    1u8.hash(&mut ver_hasher);
                    hash_freeze_reject(&reason, &mut ver_hasher);
                }
            }
        }
    }
    let rows_version = ver_hasher.finish();

    let key_indices = Arc::clone(&row_indices);
    let build_indices = Arc::clone(&row_indices);
    let list_el = col()
        .key("flow-list-rows")
        .w(w)
        .growth(GrowthSpec::default())
        .virtual_rows_version(rows_version)
        .virtual_rows(
            row_count,
            row_h,
            move |_st: &DeskState, ri| {
                let id = key_indices.get(ri).copied().unwrap_or(ri);
                format!("flow-row-{id}").into()
            },
            move |st: &DeskState, ri| {
                let Some(&strip_idx) = build_indices.get(ri) else {
                    return el().size(w, row_h);
                };
                let Some(strip) = st.strips.get(strip_idx) else {
                    return el().size(w, row_h);
                };
                let selected = st.selection.device == Some(strip.node_id);
                let cpu = st.strip_cpu_pct(strip);
                let cpu_bar_w = ((cpu / 35.0).clamp(0.0, 1.0) * 44.0).round();
                let cpu_col = if cpu > 20.0 {
                    theme::bad()
                } else if cpu > 10.0 {
                    theme::warn()
                } else {
                    theme::ok()
                };
                let freeze_st = st.freeze_status_for(&strip.id);
                let captured_by = st.frozen_bus_capturing_strip(&strip.id).map(str::to_owned);
                let freeze_target = if strip.is_bus {
                    FreezeTarget::Bus(strip.id.clone())
                } else {
                    FreezeTarget::Track(strip.id.clone())
                };
                let eligibility = st.freeze_eligibility(freeze_target);
                let (state_lbl, state_bg, state_fg, state_tip) = if let Some(bus_id) = &captured_by
                {
                    (
                        "Captured".to_owned(),
                        theme::frozen_fill(),
                        theme::frozen(),
                        Some(format!("Captured by frozen bus {bus_id}")),
                    )
                } else {
                    match &freeze_st {
                        FreezeStatus::Live => {
                            ("Live".to_owned(), theme::surface(), theme::dim(), None)
                        }
                        FreezeStatus::Queued => (
                            "Queued".to_owned(),
                            theme::accent_fill(),
                            theme::text(),
                            None,
                        ),
                        FreezeStatus::Freezing(p) => (
                            format!("Freezing {p}%"),
                            theme::accent_fill(),
                            theme::text(),
                            None,
                        ),
                        FreezeStatus::Frozen => (
                            "Frozen".to_owned(),
                            theme::frozen_fill(),
                            theme::frozen(),
                            None,
                        ),
                        FreezeStatus::OutOfDate => (
                            "Out of date".to_owned(),
                            theme::warn_fill(),
                            theme::warn(),
                            None,
                        ),
                        FreezeStatus::Failed(err) => (
                            "Failed".to_owned(),
                            theme::bad_fill(),
                            theme::bad(),
                            Some(err.clone()),
                        ),
                    }
                };

                let nid = strip.node_id;
                let hue = if strip.is_bus {
                    theme::accent()
                } else {
                    theme::track(strip_idx)
                };

                // Sibling controls — NEVER pressable inside pressable!
                let name_btn = crate::widgets::name_button(
                    row(), format!("Inspect {}", strip.id),
                    move |state| state.open_inspector_for_node(nid),
                )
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

                    .child(el().size(3.5, 18.0).radius(2.0).fill(hue))
                    .child(
                        body_bold(&strip.short_name, theme::text())
                            .min_w(0.0)
                            .truncate()
                            .help_when_truncated(&strip.id),
                    )
                    .children(strip.is_bus.then(|| tag("Bus", theme::surface(), theme::accent())));

                let freeze_btn = match &freeze_st {
                    FreezeStatus::Frozen => compact_button(
                        format!("fl-freeze-{strip_idx}"),
                        "Unfreeze",
                        if strip.is_bus {
                            "Unfreeze bus and return its captured inputs to live synthesis"
                        } else {
                            "Return this track to live synthesis"
                        },
                    )
                    .w(78.0)
                    .hover_alone()
                    .on_press(move |state: &mut DeskState| state.toggle_freeze_track(strip_idx)),
                    FreezeStatus::Freezing(_) | FreezeStatus::Queued => compact_button(
                        format!("fl-freeze-{strip_idx}"),
                        "Cancel",
                        if strip.is_bus {
                            "Cancel freezing this bus"
                        } else {
                            "Cancel freezing this track"
                        },
                    )
                    .w(78.0)
                    .hover_alone()
                    .on_press(move |state: &mut DeskState| state.toggle_freeze_track(strip_idx)),
                    FreezeStatus::OutOfDate => match &eligibility {
                        Ok(_) => compact_button(
                            format!("fl-freeze-{strip_idx}"),
                            "Refreeze",
                            "Re-render cached stem to match updated source",
                        )
                        .w(78.0)
                        .hover_alone()
                        .on_press(move |state: &mut DeskState| state.toggle_freeze_track(strip_idx)),
                        Err(reason) => button_disabled(
                            format!("fl-freeze-{strip_idx}"),
                            "Freeze",
                            freeze_reject_reason_text(reason),
                        )
                        .h(24.0)
                        .w(78.0)
                        .px(6.0)
                        .radius(5.0),
                    },
                    FreezeStatus::Live | FreezeStatus::Failed(_) => match &eligibility {
                        Ok(inputs) => {
                            let tip = if strip.is_bus {
                                if inputs.is_empty() {
                                    "Render bus to cached audio in background (fader, pan, M/S stay live)".to_owned()
                                } else {
                                    format!(
                                        "Freeze bus to cached audio, capturing {} input(s): {}",
                                        inputs.len(),
                                        inputs.join(", ")
                                    )
                                }
                            } else {
                                "Render track to cached audio in background (fader, pan, M/S stay live)".to_owned()
                            };
                            compact_button(format!("fl-freeze-{strip_idx}"), "Freeze", tip)
                                .w(78.0)
                                .hover_alone()
                                .on_press(move |state: &mut DeskState| {
                                    state.toggle_freeze_track(strip_idx)
                                })
                        }
                        Err(reason) => button_disabled(
                            format!("fl-freeze-{strip_idx}"),
                            "Freeze",
                            freeze_reject_reason_text(reason),
                        )
                        .h(24.0)
                        .w(78.0)
                        .px(6.0)
                        .radius(5.0),
                    },
                };

                let mut state_tag = tag(state_lbl, state_bg, state_fg);
                if let Some(tip) = state_tip {
                    state_tag = state_tag.help(tip);
                }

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
                        meta_text(st.bus_label(&strip.output_target), theme::dim())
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
                            .child(state_tag),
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

    let scroll_list = col()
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
// 3. Signal Flow Hierarchical Graph with Real Routed Node-to-Node Arrows
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FlowEdgeKind {
    Main,
    AuxSend,
    Sidechain,
}

#[derive(Clone, Debug)]
pub struct FlowGraphNode {
    pub key: String,
    pub title: String,
    pub subtitle: String,
    pub accent: Color,
    pub rect: [f32; 4],
    pub col_index: usize,
    pub badge: Option<String>,
    pub inspect_nid: Option<NodeId>,
    pub represented_nodes: Vec<NodeId>,
    pub drill: Option<FlowDrill>,
    pub selected: bool,
    pub on_focus_path: bool,
}

#[derive(Clone, Debug)]
pub struct FlowGraphEdge {
    pub from_idx: usize,
    pub to_idx: usize,
    pub kind: FlowEdgeKind,
    pub start: [f32; 2],
    pub end: [f32; 2],
    pub waypoints: Vec<[f32; 2]>,
    pub arrowhead: [[f32; 2]; 3],
    pub highlighted: bool,
    pub dimmed: bool,
}

#[derive(Clone, Debug)]
pub struct FlowGraphLayout {
    pub width: f32,
    pub height: f32,
    pub columns: Vec<(String, f32, f32)>,
    pub nodes: Vec<FlowGraphNode>,
    pub edges: Vec<FlowGraphEdge>,
}

struct DraftNode {
    key: String,
    title: String,
    subtitle: String,
    accent: Color,
    col_index: usize,
    badge: Option<String>,
    inspect_nid: Option<NodeId>,
    represented_nodes: Vec<NodeId>,
    drill: Option<FlowDrill>,
    sort_group: usize,
}

/// Compute deterministic node positions, routed connector curves, and directional arrowheads
/// for the active `Signal flow -> Graph` view (`Piece`, `Bus`, or `Track`).
pub fn compute_flow_graph_layout(s: &DeskState) -> FlowGraphLayout {
    let pad_x = 30.0_f32;
    let pad_y = 14.0_f32;
    let hdr_h = 22.0_f32;
    let card_w = 216.0_f32;
    let card_h = 58.0_f32;
    let card_gap = 10.0_f32;
    let col_gap = 74.0_f32;

    let sidechain_count_for = |node_ids: &[NodeId]| -> usize {
        let set: BTreeSet<NodeId> = node_ids.iter().copied().collect();
        s.document
            .topology
            .edges
            .iter()
            .filter(|e| e.is_sidechain && set.contains(&e.to))
            .count()
    };

    let mut col_titles: Vec<String> = Vec::new();
    let mut draft_nodes: Vec<DraftNode> = Vec::new();
    let mut raw_edges: Vec<(usize, usize, FlowEdgeKind)> = Vec::new();

    match &s.shell.flow_drill {
        FlowDrill::Piece => {
            let groups = s.bus_groups();
            let show_grouped = s.document.topology.tracks.len() > 16 || groups.len() > 4;

            // Compute topological depth from `master` for each non-master bus so multi-hop
            // hierarchies (`kick_bus -> drums_bus -> master`) place cleanly in left-to-right tiers.
            let sub_buses: Vec<(usize, &StripInfo)> = s
                .strips
                .iter()
                .enumerate()
                .filter(|(_, st)| st.is_bus && st.id != "master")
                .collect();
            let bus_target_map: BTreeMap<&str, &str> = sub_buses
                .iter()
                .map(|(_, st)| (st.id.as_str(), st.output_target.as_str()))
                .collect();

            let depth_to_master = |bus_id: &str| -> usize {
                let mut cur = bus_id;
                let mut depth = 1usize;
                for _ in 0..8 {
                    match bus_target_map.get(cur).copied() {
                        Some("master") | Some("out") | None => break,
                        Some(next) if next == cur => break,
                        Some(next) => {
                            if bus_target_map.contains_key(next) {
                                depth += 1;
                                cur = next;
                            } else {
                                break;
                            }
                        }
                    }
                }
                depth
            };

            let mut bus_depths: BTreeMap<String, usize> = BTreeMap::new();
            let mut max_bus_depth = 0usize;
            for (_, st) in &sub_buses {
                let d = depth_to_master(&st.id);
                bus_depths.insert(st.id.clone(), d);
                max_bus_depth = max_bus_depth.max(d);
            }

            col_titles.push(if show_grouped {
                "Groups".into()
            } else {
                "Tracks".into()
            });
            for tier in 0..max_bus_depth {
                let lbl = if max_bus_depth == 1 {
                    "Buses".into()
                } else if tier + 1 == max_bus_depth {
                    "Stem buses".into()
                } else {
                    "Sub-buses".into()
                };
                col_titles.push(lbl);
            }
            let master_col = 1 + max_bus_depth;
            col_titles.push("Output".into());

            // Column 0: Groups or individual Tracks
            let mut group_node_by_bus: BTreeMap<String, usize> = BTreeMap::new();
            let mut track_node_by_idx: BTreeMap<usize, usize> = BTreeMap::new();
            if show_grouped {
                for (gi, grp) in groups.iter().enumerate() {
                    let hue = theme::bus_hue(grp.color_idx);
                    let mut grp_cpu = 0.0_f32;
                    let mut frozen_n = 0usize;
                    let mut rep_nodes = Vec::new();
                    for &ti in &grp.track_indices {
                        if let Some(st) = s.strips.get(ti) {
                            grp_cpu += s.strip_cpu_pct(st);
                            rep_nodes.extend(st.chain_nodes.iter().copied());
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
                    let inspect_nid = grp
                        .track_indices
                        .first()
                        .and_then(|&ti| s.strips.get(ti))
                        .map(|st| st.node_id)
                        .or_else(|| {
                            grp.bus_strip_idx
                                .and_then(|bi| s.strips.get(bi))
                                .map(|st| st.node_id)
                        });
                    let idx = draft_nodes.len();
                    group_node_by_bus.insert(grp.bus_id.clone(), idx);
                    for &ti in &grp.track_indices {
                        track_node_by_idx.insert(ti, idx);
                    }
                    draft_nodes.push(DraftNode {
                        key: format!("fg-grp-{}", grp.bus_id),
                        title: grp.display_name.clone(),
                        subtitle: sub,
                        accent: hue,
                        col_index: 0,
                        badge: None,
                        inspect_nid,
                        represented_nodes: rep_nodes,
                        drill: Some(FlowDrill::Bus(grp.bus_id.clone())),
                        sort_group: gi,
                    });
                }
            } else {
                for (i, st) in s.strips.iter().enumerate() {
                    if !st.is_bus {
                        let cpu = s.strip_cpu_pct(st);
                        let sub = format!("→ {} · {cpu:.1}%", st.output_target);
                        let idx = draft_nodes.len();
                        track_node_by_idx.insert(i, idx);
                        draft_nodes.push(DraftNode {
                            key: format!("fg-trk-{i}"),
                            title: st.short_name.clone(),
                            subtitle: sub,
                            accent: theme::track(i),
                            col_index: 0,
                            badge: None,
                            inspect_nid: Some(st.node_id),
                            represented_nodes: st.chain_nodes.clone(),
                            drill: Some(FlowDrill::Track(i)),
                            sort_group: i,
                        });
                    }
                }
            }

            // Intermediate columns: Sub-buses placed by depth tier
            let mut bus_node_by_id: BTreeMap<String, usize> = BTreeMap::new();
            for (bi, (strip_i, st)) in sub_buses.iter().enumerate() {
                let d = bus_depths.get(&st.id).copied().unwrap_or(1);
                let col_idx = 1 + (max_bus_depth - d);
                let sc = sidechain_count_for(&st.chain_nodes);
                let cpu = s.strip_cpu_pct(st);
                let sub = format!("→ {} · {cpu:.1}% CPU", st.output_target);
                let idx = draft_nodes.len();
                bus_node_by_id.insert(st.id.clone(), idx);
                draft_nodes.push(DraftNode {
                    key: format!("fg-bus-{strip_i}"),
                    title: st.short_name.clone(),
                    subtitle: sub,
                    accent: theme::accent(),
                    col_index: col_idx,
                    badge: (sc > 0).then(|| format!("SC {sc}")),
                    inspect_nid: Some(st.node_id),
                    represented_nodes: st.chain_nodes.clone(),
                    drill: Some(FlowDrill::Bus(st.id.clone())),
                    sort_group: bi,
                });
            }

            // Rightmost column: Master
            if let Some((mi, m)) = s
                .strips
                .iter()
                .enumerate()
                .find(|(_, st)| st.is_bus && st.id == "master")
            {
                let sc = sidechain_count_for(&m.chain_nodes);
                let sub = format!("Output · {:+.1} dB", m.gain_db);
                let idx = draft_nodes.len();
                bus_node_by_id.insert("master".into(), idx);
                draft_nodes.push(DraftNode {
                    key: format!("fg-master-{mi}"),
                    title: "Master".into(),
                    subtitle: sub,
                    accent: theme::ok(),
                    col_index: master_col,
                    badge: (sc > 0).then(|| format!("SC {sc}")),
                    inspect_nid: Some(m.node_id),
                    represented_nodes: m.chain_nodes.clone(),
                    drill: None,
                    sort_group: 0,
                });
            }

            // 1. Main routing edges: Groups/Tracks -> Target Bus
            if show_grouped {
                for (bus_id, &from_idx) in &group_node_by_bus {
                    if let Some(&to_idx) = bus_node_by_id.get(bus_id)
                        && from_idx != to_idx
                    {
                        raw_edges.push((from_idx, to_idx, FlowEdgeKind::Main));
                    }
                }
            } else {
                for (ti, &from_idx) in &track_node_by_idx {
                    if let Some(st) = s.strips.get(*ti)
                        && let Some(&to_idx) = bus_node_by_id.get(&st.output_target)
                        && from_idx != to_idx
                    {
                        raw_edges.push((from_idx, to_idx, FlowEdgeKind::Main));
                    }
                }
            }

            // 2. Main routing edges: Sub-buses -> Parent Bus / Master
            for (_, st) in &sub_buses {
                if let Some(&from_idx) = bus_node_by_id.get(&st.id)
                    && let Some(&to_idx) = bus_node_by_id.get(&st.output_target)
                    && from_idx != to_idx
                {
                    raw_edges.push((from_idx, to_idx, FlowEdgeKind::Main));
                }
            }

            // 3. Explicit track aux sends (`TrackBinding::extra_sends`)
            for (ti, tr) in s.document.topology.tracks.iter().enumerate() {
                if let Some(&from_idx) = track_node_by_idx.get(&ti) {
                    for send in &tr.extra_sends {
                        if let Some(&to_idx) = bus_node_by_id.get(&send.bus_id)
                            && from_idx != to_idx
                        {
                            raw_edges.push((from_idx, to_idx, FlowEdgeKind::AuxSend));
                        }
                    }
                }
            }

            // 4. Topology AudioEdges for sidechains & bus-to-bus aux sends
            add_topology_aux_and_sidechain_edges(s, &draft_nodes, &mut raw_edges);
        }
        FlowDrill::Bus(bus_id) => {
            col_titles.push(format!("Into {}", theme::humanize_bus_name(bus_id)));
            col_titles.push("Bus".into());

            let mut track_node_by_idx: BTreeMap<usize, usize> = BTreeMap::new();
            let mut bus_node_by_id: BTreeMap<String, usize> = BTreeMap::new();

            // Column 0: tracks & child sub-buses feeding `bus_id`
            for (ti, tr) in s.document.topology.tracks.iter().enumerate() {
                if tr.output_bus == *bus_id
                    && let Some(st) = s.strips.get(ti)
                {
                    let cpu = s.strip_cpu_pct(st);
                    let sub = format!("{} · {cpu:.1}%", st.device_label);
                    let idx = draft_nodes.len();
                    track_node_by_idx.insert(ti, idx);
                    draft_nodes.push(DraftNode {
                        key: format!("fg-btrk-{ti}"),
                        title: st.short_name.clone(),
                        subtitle: sub,
                        accent: theme::track(ti),
                        col_index: 0,
                        badge: (s.freeze_status_for(&st.id) == FreezeStatus::Frozen)
                            .then(|| "Frozen".into()),
                        inspect_nid: Some(st.node_id),
                        represented_nodes: st.chain_nodes.clone(),
                        drill: Some(FlowDrill::Track(ti)),
                        sort_group: ti,
                    });
                }
            }
            for (si, st) in s.strips.iter().enumerate() {
                if st.is_bus && st.id != *bus_id && st.output_target == *bus_id {
                    let sc = sidechain_count_for(&st.chain_nodes);
                    let cpu = s.strip_cpu_pct(st);
                    let idx = draft_nodes.len();
                    bus_node_by_id.insert(st.id.clone(), idx);
                    draft_nodes.push(DraftNode {
                        key: format!("fg-bsub-{si}"),
                        title: st.short_name.clone(),
                        subtitle: format!("Sub-bus · {cpu:.1}% CPU"),
                        accent: theme::accent(),
                        col_index: 0,
                        badge: (sc > 0).then(|| format!("SC {sc}")),
                        inspect_nid: Some(st.node_id),
                        represented_nodes: st.chain_nodes.clone(),
                        drill: Some(FlowDrill::Bus(st.id.clone())),
                        sort_group: 1000 + si,
                    });
                }
            }

            // Column 1: the drilled-in Bus card itself
            let self_bus_strip = s.strips.iter().find(|st| st.is_bus && st.id == *bus_id);
            let self_bus_idx = self_bus_strip.map(|st| {
                let sc = sidechain_count_for(&st.chain_nodes);
                let idx = draft_nodes.len();
                bus_node_by_id.insert(st.id.clone(), idx);
                draft_nodes.push(DraftNode {
                    key: format!("fg-bus-self-{}", st.id),
                    title: st.short_name.clone(),
                    subtitle: format!("→ {} · {:+.1} dB", st.output_target, st.gain_db),
                    accent: if st.id == "master" {
                        theme::ok()
                    } else {
                        theme::accent()
                    },
                    col_index: 1,
                    badge: (sc > 0).then(|| format!("SC {sc}")),
                    inspect_nid: Some(st.node_id),
                    represented_nodes: st.chain_nodes.clone(),
                    drill: None,
                    sort_group: 0,
                });
                idx
            });

            // Include external sidechain source cards in Col 0 if a sidechain keys this bus
            if let Some(self_st) = self_bus_strip {
                let self_nodes: BTreeSet<NodeId> = self_st.chain_nodes.iter().copied().collect();
                let mut added_sc_strips: BTreeSet<usize> = BTreeSet::new();
                for edge in &s.document.topology.edges {
                    if edge.is_sidechain
                        && self_nodes.contains(&edge.to)
                        && let Some((si, src_st)) = s
                            .strips
                            .iter()
                            .enumerate()
                            .find(|(_, st)| st.chain_nodes.contains(&edge.from))
                    {
                        let already_present = draft_nodes
                            .iter()
                            .any(|n| n.represented_nodes.contains(&edge.from));
                        if !already_present && added_sc_strips.insert(si) {
                            draft_nodes.push(DraftNode {
                                key: format!("fg-sc-src-{si}"),
                                title: src_st.short_name.clone(),
                                subtitle: "Sidechain key source".into(),
                                accent: theme::flow_sidechain(),
                                col_index: 0,
                                badge: Some("SC key".into()),
                                inspect_nid: Some(src_st.node_id),
                                represented_nodes: src_st.chain_nodes.clone(),
                                drill: if src_st.is_bus {
                                    Some(FlowDrill::Bus(src_st.id.clone()))
                                } else {
                                    Some(FlowDrill::Track(si))
                                },
                                sort_group: 2000 + si,
                            });
                        }
                    }
                }
            }

            // Include any Aux send target buses referenced by tracks in this bus (in Col 1 below Bus)
            let mut aux_targets: Vec<String> = Vec::new();
            for &ti in track_node_by_idx.keys() {
                if let Some(tr) = s.document.topology.tracks.get(ti) {
                    for send in &tr.extra_sends {
                        if send.bus_id != *bus_id && !aux_targets.contains(&send.bus_id) {
                            aux_targets.push(send.bus_id.clone());
                        }
                    }
                }
            }
            for (ai, aux_id) in aux_targets.iter().enumerate() {
                if let Some(aux_st) = s.strips.iter().find(|st| st.is_bus && st.id == *aux_id) {
                    let idx = draft_nodes.len();
                    bus_node_by_id.insert(aux_st.id.clone(), idx);
                    draft_nodes.push(DraftNode {
                        key: format!("fg-aux-{}", aux_st.id),
                        title: aux_st.short_name.clone(),
                        subtitle: format!("Aux send · {:+.1} dB", aux_st.gain_db),
                        accent: theme::flow_aux(),
                        col_index: 1,
                        badge: Some("Aux".into()),
                        inspect_nid: Some(aux_st.node_id),
                        represented_nodes: aux_st.chain_nodes.clone(),
                        drill: Some(FlowDrill::Bus(aux_st.id.clone())),
                        sort_group: 100 + ai,
                    });
                }
            }

            // Column 2: Downstream target Bus / Master of `bus_id` (if not master itself)
            let downstream_idx = if let Some(self_st) = self_bus_strip
                && self_st.id != "master"
                && let Some(dst_st) = s
                    .strips
                    .iter()
                    .find(|st| st.is_bus && st.id == self_st.output_target)
            {
                col_titles.push(if dst_st.id == "master" {
                    "Output".into()
                } else {
                    "Next bus".into()
                });
                let idx = draft_nodes.len();
                bus_node_by_id.insert(dst_st.id.clone(), idx);
                draft_nodes.push(DraftNode {
                    key: format!("fg-bus-dst-{}", dst_st.id),
                    title: if dst_st.id == "master" {
                        "Master".into()
                    } else {
                        dst_st.id.clone()
                    },
                    subtitle: format!("→ {} · {:+.1} dB", dst_st.output_target, dst_st.gain_db),
                    accent: if dst_st.id == "master" {
                        theme::ok()
                    } else {
                        theme::accent()
                    },
                    col_index: 2,
                    badge: None,
                    inspect_nid: Some(dst_st.node_id),
                    represented_nodes: dst_st.chain_nodes.clone(),
                    drill: (dst_st.id != "master").then(|| FlowDrill::Bus(dst_st.id.clone())),
                    sort_group: 0,
                });
                Some(idx)
            } else {
                None
            };

            // Connect Col 0 -> self Bus
            if let Some(bus_idx) = self_bus_idx {
                for (&ti, &from_idx) in &track_node_by_idx {
                    raw_edges.push((from_idx, bus_idx, FlowEdgeKind::Main));
                    if let Some(tr) = s.document.topology.tracks.get(ti) {
                        for send in &tr.extra_sends {
                            if let Some(&to_idx) = bus_node_by_id.get(&send.bus_id)
                                && from_idx != to_idx
                            {
                                raw_edges.push((from_idx, to_idx, FlowEdgeKind::AuxSend));
                            }
                        }
                    }
                }
                for (id, &from_idx) in &bus_node_by_id {
                    if from_idx != bus_idx
                        && s.strips
                            .iter()
                            .any(|st| st.is_bus && st.id == *id && st.output_target == *bus_id)
                    {
                        raw_edges.push((from_idx, bus_idx, FlowEdgeKind::Main));
                    }
                }
                if let Some(dst_idx) = downstream_idx {
                    raw_edges.push((bus_idx, dst_idx, FlowEdgeKind::Main));
                }
            }
            add_topology_aux_and_sidechain_edges(s, &draft_nodes, &mut raw_edges);
        }
        FlowDrill::Track(ti) => {
            if let Some(st) = s.strips.get(*ti) {
                let mut prev_idx: Option<usize> = None;
                for (di, &nid) in st.chain_nodes.iter().enumerate() {
                    let dev = s
                        .document
                        .topology
                        .devices
                        .iter()
                        .find(|d| d.node_id == nid);
                    let title = dev
                        .map(|d| d.spec.type_id.clone())
                        .unwrap_or_else(|| "device".into());
                    let cpu = s
                        .node_cpu_pct
                        .get(&nid)
                        .or_else(|| s.measured_cpu_pct.get(&nid))
                        .copied()
                        .unwrap_or(0.0);
                    let role = if di == 0 {
                        "Instrument".to_owned()
                    } else {
                        format!("Insert {di}")
                    };
                    col_titles.push(role.clone());
                    let idx = draft_nodes.len();
                    draft_nodes.push(DraftNode {
                        key: format!("fg-dev-{di}"),
                        title,
                        subtitle: format!("{role} · {cpu:.1}% CPU"),
                        accent: theme::track(*ti),
                        col_index: di,
                        badge: None,
                        inspect_nid: Some(nid),
                        represented_nodes: vec![nid],
                        drill: None,
                        sort_group: 0,
                    });
                    if let Some(p) = prev_idx {
                        raw_edges.push((p, idx, FlowEdgeKind::Main));
                    }
                    prev_idx = Some(idx);
                }

                // Final column: track's output bus (+ any extra aux sends)
                let out_col = st.chain_nodes.len();
                col_titles.push("Output bus".into());
                if let Some(out_bus) = s
                    .strips
                    .iter()
                    .find(|b| b.is_bus && b.id == st.output_target)
                {
                    let out_idx = draft_nodes.len();
                    draft_nodes.push(DraftNode {
                        key: format!("fg-trk-out-{}", out_bus.id),
                        title: out_bus.id.clone(),
                        subtitle: format!(
                            "→ {} · {:+.1} dB",
                            out_bus.output_target, out_bus.gain_db
                        ),
                        accent: if out_bus.id == "master" {
                            theme::ok()
                        } else {
                            theme::accent()
                        },
                        col_index: out_col,
                        badge: None,
                        inspect_nid: Some(out_bus.node_id),
                        represented_nodes: out_bus.chain_nodes.clone(),
                        drill: (out_bus.id != "master").then(|| FlowDrill::Bus(out_bus.id.clone())),
                        sort_group: 0,
                    });
                    if let Some(p) = prev_idx {
                        raw_edges.push((p, out_idx, FlowEdgeKind::Main));
                    }
                }
                if let Some(tr) = s.document.topology.tracks.get(*ti) {
                    for (ai, send) in tr.extra_sends.iter().enumerate() {
                        if let Some(aux_bus) =
                            s.strips.iter().find(|b| b.is_bus && b.id == send.bus_id)
                        {
                            let aux_idx = draft_nodes.len();
                            draft_nodes.push(DraftNode {
                                key: format!("fg-trk-aux-{}", aux_bus.id),
                                title: aux_bus.id.clone(),
                                subtitle: format!("Aux {:+.1} dB", send.gain_db),
                                accent: theme::flow_aux(),
                                col_index: out_col,
                                badge: Some("Aux".into()),
                                inspect_nid: Some(aux_bus.node_id),
                                represented_nodes: aux_bus.chain_nodes.clone(),
                                drill: Some(FlowDrill::Bus(aux_bus.id.clone())),
                                sort_group: 10 + ai,
                            });
                            if let Some(p) = prev_idx {
                                raw_edges.push((p, aux_idx, FlowEdgeKind::AuxSend));
                            }
                        }
                    }
                }
            }
        }
        FlowDrill::Device(_) => {}
    }

    // Deduplicate edges cleanly (keeping Main > Sidechain > AuxSend if duplicate pairs exist)
    let mut edge_set: BTreeSet<(usize, usize, FlowEdgeKind)> = BTreeSet::new();
    let mut main_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(u, v, k) in &raw_edges {
        if k == FlowEdgeKind::Main {
            main_pairs.insert((u, v));
        }
    }
    for (u, v, k) in raw_edges {
        if u == v || u >= draft_nodes.len() || v >= draft_nodes.len() {
            continue;
        }
        if k == FlowEdgeKind::AuxSend && main_pairs.contains(&(u, v)) {
            continue;
        }
        edge_set.insert((u, v, k));
    }
    let unique_edges: Vec<(usize, usize, FlowEdgeKind)> = edge_set.into_iter().collect();

    // Group node indices per column and apply barycenter ordering left-to-right to minimize crossings
    let num_cols = col_titles.len().max(1);
    let mut col_nodes: Vec<Vec<usize>> = vec![Vec::new(); num_cols];
    for (idx, dn) in draft_nodes.iter().enumerate() {
        let c = dn.col_index.min(num_cols - 1);
        col_nodes[c].push(idx);
    }
    for nodes in &mut col_nodes {
        nodes.sort_by_key(|&idx| draft_nodes[idx].sort_group);
    }
    // Barycenter sort columns 1..num_cols using connected predecessor row positions
    let mut row_pos: Vec<f32> = vec![0.0; draft_nodes.len()];
    for (r, &idx) in col_nodes[0].iter().enumerate() {
        row_pos[idx] = r as f32;
    }
    // Each column's order is read from `col_nodes[c]` and written back to it.
    #[allow(clippy::needless_range_loop)]
    for c in 1..num_cols {
        let mut keys: Vec<(usize, f32, usize)> = col_nodes[c]
            .iter()
            .map(|&idx| {
                let mut sum = 0.0_f32;
                let mut cnt = 0usize;
                for &(u, v, k) in &unique_edges {
                    if v == idx && draft_nodes[u].col_index < c {
                        let w = if k == FlowEdgeKind::Main { 2.0 } else { 0.5 };
                        sum += row_pos[u] * w;
                        cnt += if k == FlowEdgeKind::Main { 2 } else { 1 };
                    }
                }
                let bary = if cnt > 0 {
                    sum / cnt as f32
                } else {
                    10_000.0 + draft_nodes[idx].sort_group as f32
                };
                (idx, bary, draft_nodes[idx].sort_group)
            })
            .collect();
        keys.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.2.cmp(&b.2))
        });
        col_nodes[c] = keys.into_iter().map(|(idx, _, _)| idx).collect();
        for (r, &idx) in col_nodes[c].iter().enumerate() {
            row_pos[idx] = r as f32;
        }
    }

    // Compute layout coordinates (vertically centering sparser columns relative to tallest column)
    let max_rows = col_nodes.iter().map(|c| c.len()).max().unwrap_or(1).max(1);
    let max_col_h = max_rows as f32 * card_h + (max_rows.saturating_sub(1)) as f32 * card_gap;
    let top_corridor = 16.0_f32;
    let cards_top = pad_y + hdr_h + top_corridor;

    let mut columns = Vec::with_capacity(num_cols);
    let mut rects: Vec<[f32; 4]> = vec![[0.0; 4]; draft_nodes.len()];
    for (c, title) in col_titles.into_iter().enumerate() {
        let col_x = pad_x + c as f32 * (card_w + col_gap);
        columns.push((title, col_x, card_w));
        let n = col_nodes[c].len();
        let this_h = n as f32 * card_h + (n.saturating_sub(1)) as f32 * card_gap;
        let offset_y = ((max_col_h - this_h) * 0.5).max(0.0);
        for (r, &idx) in col_nodes[c].iter().enumerate() {
            let cy = cards_top + offset_y + r as f32 * (card_h + card_gap);
            rects[idx] = [col_x, cy, card_w, card_h];
        }
    }

    // Determine focus highlight set (hovered node previews; else selected_flow_node)
    let focus_nid = s.hovered_flow_node.or(s.selection.device);
    let mut seed_indices: Vec<usize> = Vec::new();
    if let Some(fnid) = focus_nid {
        for (idx, dn) in draft_nodes.iter().enumerate() {
            if dn.inspect_nid == Some(fnid) || dn.represented_nodes.contains(&fnid) {
                seed_indices.push(idx);
            }
        }
    }
    let has_focus = !seed_indices.is_empty();
    let mut focus_nodes: BTreeSet<usize> = BTreeSet::new();
    let mut focus_edges: BTreeSet<(usize, usize, FlowEdgeKind)> = BTreeSet::new();
    if has_focus {
        // Walk upstream (backwards)
        let mut q: VecDeque<usize> = VecDeque::new();
        let mut seen_up: BTreeSet<usize> = BTreeSet::new();
        for &si in &seed_indices {
            focus_nodes.insert(si);
            seen_up.insert(si);
            q.push_back(si);
        }
        while let Some(cur) = q.pop_front() {
            for &(u, v, k) in &unique_edges {
                if v == cur {
                    focus_edges.insert((u, v, k));
                    focus_nodes.insert(u);
                    if seen_up.insert(u) {
                        q.push_back(u);
                    }
                }
            }
        }
        // Walk downstream (forwards)
        let mut seen_dn: BTreeSet<usize> = BTreeSet::new();
        for &si in &seed_indices {
            seen_dn.insert(si);
            q.push_back(si);
        }
        while let Some(cur) = q.pop_front() {
            for &(u, v, k) in &unique_edges {
                if u == cur {
                    focus_edges.insert((u, v, k));
                    focus_nodes.insert(v);
                    if seen_dn.insert(v) {
                        q.push_back(v);
                    }
                }
            }
        }
    }

    let nodes: Vec<FlowGraphNode> = draft_nodes
        .into_iter()
        .enumerate()
        .map(|(idx, dn)| {
            let selected = s
                .selection
                .device
                .is_some_and(|sn| dn.inspect_nid == Some(sn) || dn.represented_nodes.contains(&sn));
            FlowGraphNode {
                key: dn.key,
                title: dn.title,
                subtitle: dn.subtitle,
                accent: dn.accent,
                rect: rects[idx],
                col_index: dn.col_index,
                badge: dn.badge,
                inspect_nid: dn.inspect_nid,
                represented_nodes: dn.represented_nodes,
                drill: dn.drill,
                selected,
                on_focus_path: focus_nodes.contains(&idx),
            }
        })
        .collect();

    // Distribute outgoing & incoming port Y coordinates evenly along card edges, sorted by peer Y
    let mut out_slots: BTreeMap<usize, Vec<(usize, usize, FlowEdgeKind)>> = BTreeMap::new();
    let mut in_slots: BTreeMap<usize, Vec<(usize, usize, FlowEdgeKind)>> = BTreeMap::new();
    for (ei, &(u, v, k)) in unique_edges.iter().enumerate() {
        out_slots.entry(u).or_default().push((ei, v, k));
        in_slots.entry(v).or_default().push((ei, u, k));
    }
    let mut out_y_for_edge = vec![0.0_f32; unique_edges.len()];
    let mut in_y_for_edge = vec![0.0_f32; unique_edges.len()];

    for (&u, list) in &mut out_slots {
        list.sort_by(|a, b| {
            let ya = nodes[a.1].rect[1] + nodes[a.1].rect[3] * 0.5;
            let yb = nodes[b.1].rect[1] + nodes[b.1].rect[3] * 0.5;
            ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let r = nodes[u].rect;
        let pad_port = 11.0_f32;
        let usable = (r[3] - pad_port * 2.0).max(4.0);
        let n = list.len();
        for (slot_i, &(ei, _, _)) in list.iter().enumerate() {
            let t = if n == 1 {
                0.5
            } else {
                slot_i as f32 / (n - 1) as f32
            };
            out_y_for_edge[ei] = r[1] + pad_port + t * usable;
        }
    }
    for (&v, list) in &mut in_slots {
        list.sort_by(|a, b| {
            let ya = nodes[a.1].rect[1] + nodes[a.1].rect[3] * 0.5;
            let yb = nodes[b.1].rect[1] + nodes[b.1].rect[3] * 0.5;
            ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let r = nodes[v].rect;
        let pad_port = 11.0_f32;
        let usable = (r[3] - pad_port * 2.0).max(4.0);
        let n = list.len();
        for (slot_i, &(ei, _, _)) in list.iter().enumerate() {
            let t = if n == 1 {
                0.5
            } else {
                slot_i as f32 / (n - 1) as f32
            };
            in_y_for_edge[ei] = r[1] + pad_port + t * usable;
        }
    }

    // Route edges & compute crisp arrowheads (skip-column edges route around cards, never over text!)
    let mut skip_lane_top_count = 0usize;
    let mut skip_lane_bot_count = 0usize;
    let bot_corridor_base = cards_top + max_col_h + 16.0;
    let mut max_canvas_y = cards_top + max_col_h + pad_y + 12.0;
    let mut max_canvas_x =
        pad_x + num_cols as f32 * card_w + (num_cols.saturating_sub(1)) as f32 * col_gap + pad_x;

    let mut edges = Vec::with_capacity(unique_edges.len());
    for (ei, &(u, v, kind)) in unique_edges.iter().enumerate() {
        let nr_u = nodes[u].rect;
        let nr_v = nodes[v].rect;
        let start = [nr_u[0] + nr_u[2], out_y_for_edge[ei]];
        let end = [nr_v[0], in_y_for_edge[ei]];
        let highlighted = focus_edges.contains(&(u, v, kind));
        let dimmed = has_focus && !highlighted;
        let arrow_len = if highlighted { 9.0 } else { 7.8 };
        let arrow_half_h = if highlighted { 4.6 } else { 3.9 };
        let tip_base = [end[0] - arrow_len, end[1]];

        let col_u = nodes[u].col_index;
        let col_v = nodes[v].col_index;

        let waypoints = if col_v == col_u + 1 {
            // Adjacent column: smooth horizontal-tangent Bezier path right into the port
            let dx = (tip_base[0] - start[0]).max(12.0);
            vec![
                start,
                [start[0] + dx * 0.46, start[1]],
                [tip_base[0] - dx * 0.46, tip_base[1]],
                tip_base,
            ]
        } else if col_v > col_u + 1 {
            // Skip-column edge: check if straight corridor is obstructed by any intermediate card
            let y_lo = start[1].min(end[1]) - 6.0;
            let y_hi = start[1].max(end[1]) + 6.0;
            let obstructed = nodes.iter().any(|n| {
                n.col_index > col_u
                    && n.col_index < col_v
                    && (n.rect[1] + n.rect[3]) > y_lo
                    && n.rect[1] < y_hi
            });
            if !obstructed {
                let dx = (tip_base[0] - start[0]).max(16.0);
                vec![
                    start,
                    [start[0] + dx * 0.35, start[1]],
                    [tip_base[0] - dx * 0.35, tip_base[1]],
                    tip_base,
                ]
            } else {
                // Route cleanly around the intermediate column via top or bottom corridor
                let mid_y = (start[1] + end[1]) * 0.5;
                let center_y = cards_top + max_col_h * 0.5;
                let lane_y = if mid_y < center_y {
                    let y = (cards_top - 10.0 - skip_lane_top_count as f32 * 6.0)
                        .max(pad_y + hdr_h + 2.0);
                    skip_lane_top_count += 1;
                    y
                } else {
                    let y = bot_corridor_base + skip_lane_bot_count as f32 * 7.0;
                    skip_lane_bot_count += 1;
                    max_canvas_y = max_canvas_y.max(y + 14.0);
                    y
                };
                let stub_out = start[0] + 20.0 + (ei % 3) as f32 * 5.0;
                let stub_in = (tip_base[0] - 20.0 - (ei % 3) as f32 * 5.0).max(stub_out + 10.0);
                vec![
                    start,
                    [stub_out, start[1]],
                    [stub_out, lane_y],
                    [stub_in, lane_y],
                    [stub_in, tip_base[1]],
                    tip_base,
                ]
            }
        } else if col_v == col_u {
            // Same-column edge (e.g. sidechain between two sibling groups): route cleanly through
            // the horizontal gap immediately between source and target cards rather than detouring
            // across the entire canvas!
            let stub_out = start[0] + 16.0 + (ei % 3) as f32 * 4.0;
            let stub_in = (tip_base[0] - 14.0 - (ei % 3) as f32 * 4.0).max(8.0);
            max_canvas_x = max_canvas_x.max(stub_out + 14.0);
            let gap_y = if nr_u[1] > nr_v[1] {
                // Source is below target -> slip through gap right above source card
                nr_u[1] - card_gap * 0.5
            } else {
                // Source is above target -> slip through gap right below source card
                nr_u[1] + nr_u[3] + card_gap * 0.5
            };
            vec![
                start,
                [stub_out, start[1]],
                [stub_out, gap_y],
                [stub_in, gap_y],
                [stub_in, tip_base[1]],
                tip_base,
            ]
        } else {
            // Reverse-column (aux/sidechain): cleanly route around via bottom corridor
            let lane_y = bot_corridor_base + skip_lane_bot_count as f32 * 7.0;
            skip_lane_bot_count += 1;
            max_canvas_y = max_canvas_y.max(lane_y + 14.0);
            let stub_out = start[0] + 18.0;
            let stub_in = (tip_base[0] - 18.0).max(8.0);
            max_canvas_x = max_canvas_x.max(stub_out + 16.0);
            vec![
                start,
                [stub_out, start[1]],
                [stub_out, lane_y],
                [stub_in, lane_y],
                [stub_in, tip_base[1]],
                tip_base,
            ]
        };

        let arrowhead = [
            end,
            [end[0] - arrow_len, end[1] - arrow_half_h],
            [end[0] - arrow_len, end[1] + arrow_half_h],
        ];

        edges.push(FlowGraphEdge {
            from_idx: u,
            to_idx: v,
            kind,
            start,
            end,
            waypoints,
            arrowhead,
            highlighted,
            dimmed,
        });
    }

    FlowGraphLayout {
        width: max_canvas_x.max(480.0),
        height: max_canvas_y.max(180.0),
        columns,
        nodes,
        edges,
    }
}

fn add_topology_aux_and_sidechain_edges(
    s: &DeskState,
    draft_nodes: &[DraftNode],
    raw_edges: &mut Vec<(usize, usize, FlowEdgeKind)>,
) {
    let mut node_owner: BTreeMap<NodeId, usize> = BTreeMap::new();
    for (idx, dn) in draft_nodes.iter().enumerate() {
        for &nid in &dn.represented_nodes {
            node_owner.entry(nid).or_insert(idx);
        }
    }
    for edge in &s.document.topology.edges {
        let Some(&u) = node_owner.get(&edge.from) else {
            continue;
        };
        let Some(&v) = node_owner.get(&edge.to) else {
            continue;
        };
        if u == v {
            continue;
        }
        if edge.is_sidechain {
            raw_edges.push((u, v, FlowEdgeKind::Sidechain));
        } else {
            raw_edges.push((u, v, FlowEdgeKind::AuxSend));
        }
    }
}

/// Build a single GPU vector `Shape` drawing all routed node-to-node edges, directional
/// arrowheads, and port markers (dimmed edges underneath, highlighted path on top).
fn build_flow_connectors_shape(layout: &FlowGraphLayout) -> Shape {
    let mut shape = Shape::new();

    // Paint order: dimmed -> normal -> highlighted so the active path always reads crisply on top
    for pass in 0..3u8 {
        for edge in &layout.edges {
            let belongs = match pass {
                0 => edge.dimmed,
                1 => !edge.dimmed && !edge.highlighted,
                _ => edge.highlighted,
            };
            if !belongs {
                continue;
            }

            let base_col = match edge.kind {
                FlowEdgeKind::Main => {
                    if edge.highlighted {
                        theme::accent()
                    } else {
                        theme::flow_main()
                    }
                }
                FlowEdgeKind::AuxSend => theme::flow_aux(),
                FlowEdgeKind::Sidechain => theme::flow_sidechain(),
            };
            let alpha = if edge.highlighted {
                0.98
            } else if edge.dimmed {
                0.20
            } else {
                match edge.kind {
                    FlowEdgeKind::Main => 0.72,
                    FlowEdgeKind::AuxSend => 0.62,
                    FlowEdgeKind::Sidechain => 0.85,
                }
            };
            let stroke_w = if edge.highlighted {
                2.5
            } else if edge.dimmed {
                1.2
            } else {
                match edge.kind {
                    FlowEdgeKind::Main => 1.7,
                    FlowEdgeKind::AuxSend => 1.4,
                    FlowEdgeKind::Sidechain => 1.8,
                }
            };
            let col = base_col.alpha(alpha);

            if edge.waypoints.len() == 4 {
                // Smooth cubic Bezier path
                let path = Path::new().move_to(edge.waypoints[0]).cubic_to(
                    edge.waypoints[1],
                    edge.waypoints[2],
                    edge.waypoints[3],
                );
                shape = shape.stroke_path(&path, stroke_w, LineCap::Round, col);
            } else if edge.waypoints.len() >= 2 {
                // Rounded-corner orthogonal elbow path
                let path = build_rounded_polyline(&edge.waypoints, 8.0);
                shape = shape.stroke_path(&path, stroke_w, LineCap::Round, col);
            }

            // Crisp filled directional arrowhead triangle at target input port
            shape = shape.fill(edge.arrowhead.to_vec(), col);

            // Subtle port diamonds at source output & target input ports
            let pr = if edge.highlighted { 2.8 } else { 2.1 };
            let [sx, sy] = edge.start;
            shape = shape.fill(
                vec![[sx, sy - pr], [sx + pr, sy], [sx, sy + pr], [sx - pr, sy]],
                col,
            );
        }
    }

    shape
}

fn build_rounded_polyline(pts: &[[f32; 2]], radius: f32) -> Path {
    let mut path = Path::new().move_to(pts[0]);
    if pts.len() == 2 {
        return path.line_to(pts[1]);
    }
    for i in 1..pts.len() - 1 {
        let prev = pts[i - 1];
        let curr = pts[i];
        let next = pts[i + 1];
        let v1 = [prev[0] - curr[0], prev[1] - curr[1]];
        let v2 = [next[0] - curr[0], next[1] - curr[1]];
        let l1 = (v1[0] * v1[0] + v1[1] * v1[1]).sqrt();
        let l2 = (v2[0] * v2[0] + v2[1] * v2[1]).sqrt();
        if l1 < 1e-3 || l2 < 1e-3 {
            path = path.line_to(curr);
            continue;
        }
        let r = radius.min(l1 * 0.45).min(l2 * 0.45);
        let p_in = [curr[0] + (v1[0] / l1) * r, curr[1] + (v1[1] / l1) * r];
        let p_out = [curr[0] + (v2[0] / l2) * r, curr[1] + (v2[1] / l2) * r];
        path = path.line_to(p_in).quad_to(curr, p_out);
    }
    path.line_to(*pts.last().unwrap())
}

fn flow_graph_view(s: &DeskState, w: f32, h: f32, _compact: bool) -> El {
    let crumb_h = 28.0;
    let canvas_h = (h - crumb_h - 6.0).max(100.0);

    // Breadcrumb navigation + Up button + Connector Legend
    let mut crumbs = row().items_center().gap(6.0).child(
        link(
            "fg-crumb-piece",
            &s.document.topology.piece_name,
            "Return to top-level piece bus overview",
        )
        .on_press(|st: &mut DeskState| st.shell.flow_drill = FlowDrill::Piece),
    );
    match &s.shell.flow_drill {
        FlowDrill::Piece => {}
        FlowDrill::Bus(bus_id) => {
            crumbs = crumbs
                .child(meta_text("›", theme::faint()))
                .child(body_bold(theme::humanize_bus_name(bus_id), theme::text()));
        }
        FlowDrill::Track(ti) => {
            if let Some(tr) = s.document.topology.tracks.get(*ti) {
                let bid = tr.output_bus.clone();
                crumbs = crumbs
                    .child(meta_text("›", theme::faint()))
                    .child(
                        link(
                            "fg-crumb-bus",
                            theme::humanize_bus_name(&bid),
                            "Back to bus",
                        )
                        .on_press(move |st: &mut DeskState| {
                            st.shell.flow_drill = FlowDrill::Bus(bid.clone());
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

    let legend_swatch = |col: Color, lbl: &str| {
        row()
            .items_center()
            .gap(4.0)
            .child(el().size(12.0, 2.5).radius(1.0).fill(col))
            .child(meta_text(lbl, theme::dim()))
    };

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
                .gap(10.0)
                .child(legend_swatch(theme::flow_main(), "Main"))
                .child(legend_swatch(theme::flow_aux(), "Aux"))
                .child(legend_swatch(theme::flow_sidechain(), "SC"))
                .child(meta_text("·", theme::faint()))
                .child(meta_text(
                    "Click/hover highlights path · Open › drills in",
                    theme::faint(),
                ))
                .children((s.shell.flow_drill != FlowDrill::Piece).then(|| {
                    compact_button("fg-up-btn", "↑ Up", "Go up one routing level")
                        .help_keys(["Backspace"])
                        .on_press(|st: &mut DeskState| match &st.shell.flow_drill {
                            FlowDrill::Device(_) => {
                                st.shell.flow_drill = FlowDrill::Track(st.selection.track);
                            }
                            FlowDrill::Track(ti) => {
                                if let Some(tr) = st.document.topology.tracks.get(*ti) {
                                    st.shell.flow_drill = FlowDrill::Bus(tr.output_bus.clone());
                                } else {
                                    st.shell.flow_drill = FlowDrill::Piece;
                                }
                            }
                            FlowDrill::Bus(_) | FlowDrill::Piece => {
                                st.shell.flow_drill = FlowDrill::Piece;
                            }
                        })
                })),
        );

    let graph_content = if matches!(s.shell.flow_drill, FlowDrill::Device(_)) {
        el().padding(12.0).child(body_text(
            "Select a device parameter in the Inspector rail on the right.",
            theme::dim(),
        ))
    } else {
        let layout = compute_flow_graph_layout(s);
        let connectors_shape = build_flow_connectors_shape(&layout);

        let mut canvas_el = el()
            .key("flow-graph-canvas")
            .size(layout.width, layout.height)
            .child(
                canvas(connectors_shape)
                    .size(layout.width, layout.height)
                    .absolute(0.0, 0.0),
            );

        // Column headers
        for (ci, (title, col_x, col_w)) in layout.columns.iter().enumerate() {
            canvas_el = canvas_el.child(
                row()
                    .key(format!("fg-col-hdr-{ci}"))
                    .size(*col_w, 20.0)
                    .items_center()
                    .absolute(*col_x, 10.0)
                    .child(meta_bold(title, theme::dim())),
            );
        }

        // Positioned interactive node cards (rendered cleanly above connector canvas)
        for node in layout.nodes {
            let drill_cb: Option<DrillAction> = node.drill.map(|target_drill| {
                Box::new(move |st: &mut DeskState| {
                    st.drill_into(target_drill.clone());
                }) as DrillAction
            });
            let [nx, ny, nw, nh] = node.rect;
            canvas_el = canvas_el.child(
                graph_node_card(
                    node.key,
                    nw,
                    nh,
                    &node.title,
                    &node.subtitle,
                    node.accent,
                    node.selected,
                    node.on_focus_path,
                    node.badge,
                    node.inspect_nid,
                    drill_cb,
                )
                .absolute(nx, ny),
            );
        }

        canvas_el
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
    on_focus_path: bool,
    badge_opt: Option<String>,
    inspect_nid: Option<NodeId>,
    on_drill: Option<DrillAction>,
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
        .help(format!(
            "Select {title} in Inspector and highlight routing path"
        ))
        .child(el().size(3.5, 26.0).radius(2.0).fill(accent))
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
        compact_button(
            format!("{key}-open"),
            "Open ›",
            format!("Drill into {title}"),
        )
        .hover_alone()
        .on_press(move |st: &mut DeskState| cb(st))
    });

    let mut card = row()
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
        .border(
            if selected { 1.5 } else { 1.0 },
            if selected {
                theme::accent()
            } else if on_focus_path {
                accent.alpha(0.75)
            } else {
                theme::line_strong()
            },
        )
        .clip_rounded(6.0)
        .child(main_btn)
        .children(badge_opt.map(|b| tag(b, theme::warn_fill(), theme::warn())))
        .children(drill_btn);

    if let Some(nid) = inspect_nid {
        card = card.on_hover_change(move |st: &mut DeskState, inside: bool, _tx: &mut Tx| {
            if inside {
                st.hovered_flow_node = Some(nid);
            } else if st.hovered_flow_node == Some(nid) {
                st.hovered_flow_node = None;
            }
        });
    }

    card
}

// ============================================================================
// 4. Right Inspector Rail: Headed Device Groups + Relative Parameter Sliders
// ============================================================================

pub fn device_inspector_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let inner_w = (w - pad * 2.0).max(200.0);

    let selected = s
        .selection
        .device
        .and_then(|nid| {
            s.strips
                .iter()
                .enumerate()
                .find(|(_, st)| st.node_id == nid || st.chain_nodes.contains(&nid))
        })
        .or_else(|| {
            s.strips
                .get(s.selection.track)
                .map(|st| (s.selection.track, st))
        });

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
            .child(body_text(
                "Select a track or bus to inspect its chain.",
                theme::dim(),
            ));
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
            heading_text(&st.short_name)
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
                    .on_press_tx(move |state: &mut DeskState, tx: &mut Tx| {
                        state.jump_to_source_for_id(&strip_id_jump, tx)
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
                format!(
                    "Fader {1:+.1} dB · {2} → {0}",
                    s.bus_label(&st.output_target),
                    st.gain_db,
                    format_pan_short(st.pan)
                ),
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
    if st.short_name != st.id {
        groups_col = groups_col.child(
            text(format!("{} → {}", st.id, st.output_target))
                .key("inspector-full-name")
                .font(theme::type_meta())
                .color(theme::text())
                .wrap()
                .w_full()
                .min_w(0.0),
        );
    }

    // Inline banner when this upstream strip is captured by a frozen bus.
    if let Some(bus_id) = s.frozen_bus_capturing_strip(&st.id).map(str::to_owned) {
        let strip_id_unfreeze = st.id.clone();
        let strip_id_status = st.id.clone();
        let bus_id_status = bus_id.clone();
        let bus_id_inspect = bus_id.clone();
        groups_col = groups_col.child(
            col()
                .key(format!("insp-captured-banner-{si}"))
                .w(inner_w)
                .padding(10.0)
                .gap(6.0)
                .radius(6.0)
                .fill(theme::frozen_fill())
                .border(1.0, theme::frozen())
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(dot(6.0, theme::frozen()))
                        .child(
                            body_bold(format!("Captured by frozen bus {bus_id}"), theme::text())
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .child(
                    text("Fader, pan, mute, solo, and device edits are locked while this bus is frozen.")
                        .font(theme::type_meta())
                        .color(theme::dim())
                        .wrap()
                        .w_full()
                        .min_w(0.0),
                )
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(6.0)
                        .child(
                            compact_button(
                                format!("insp-unfreeze-bus-{si}"),
                                "Unfreeze bus & edit",
                                format!(
                                    "Unfreeze {bus_id} so {strip_id_unfreeze} returns to live editing"
                                ),
                            )
                            .on_press(move |state: &mut DeskState| {
                                if let Err(err) = state.unfreeze_and_apply_upstream_edit(
                                    &strip_id_unfreeze,
                                    |st| {
                                        st.set_status(format!(
                                            "Unfroze {bus_id_status} — {strip_id_status} is live for editing"
                                        ));
                                    },
                                ) {
                                    state.set_error(format!(
                                        "Could not unfreeze {bus_id_status}: {err}"
                                    ));
                                }
                            }),
                        )
                        .child(
                            link(
                                format!("insp-goto-bus-{si}"),
                                format!("Inspect {bus_id}"),
                                format!("Open frozen bus {bus_id} in Inspector"),
                            )
                            .on_press(move |state: &mut DeskState| {
                                if let Some(bus_strip) = state
                                    .strips
                                    .iter()
                                    .find(|s| s.is_bus && s.id == bus_id_inspect)
                                {
                                    let nid = bus_strip.node_id;
                                    state.open_inspector_for_node(nid);
                                }
                            }),
                        ),
                ),
        );
    }

    // Track / Bus Freeze control card + Captured Inputs list (for frozen buses).
    if st.id != "master" {
        let freeze_st = s.freeze_status_for(&st.id);
        let freeze_target = if st.is_bus {
            FreezeTarget::Bus(st.id.clone())
        } else {
            FreezeTarget::Track(st.id.clone())
        };
        let eligibility = s.freeze_eligibility(freeze_target);
        let captured_by_other = s.frozen_bus_capturing_strip(&st.id).is_some();

        let (status_lbl, status_bg, status_fg) = if captured_by_other {
            ("Captured".to_owned(), theme::frozen_fill(), theme::frozen())
        } else {
            match &freeze_st {
                FreezeStatus::Live => ("Live".to_owned(), theme::surface(), theme::dim()),
                FreezeStatus::Queued => ("Queued".to_owned(), theme::accent_fill(), theme::text()),
                FreezeStatus::Freezing(p) => (
                    format!("Freezing {p}%"),
                    theme::accent_fill(),
                    theme::text(),
                ),
                FreezeStatus::Frozen => {
                    ("Frozen".to_owned(), theme::frozen_fill(), theme::frozen())
                }
                FreezeStatus::OutOfDate => {
                    ("Out of date".to_owned(), theme::warn_fill(), theme::warn())
                }
                FreezeStatus::Failed(_) => ("Failed".to_owned(), theme::bad_fill(), theme::bad()),
            }
        };

        let freeze_action = match &freeze_st {
            FreezeStatus::Frozen => compact_button(
                format!("insp-freeze-btn-{si}"),
                "Unfreeze",
                if st.is_bus {
                    "Unfreeze bus and return its captured inputs to live synthesis"
                } else {
                    "Return this track to live synthesis"
                },
            )
            .on_press(move |state: &mut DeskState| state.toggle_freeze_track(si)),
            FreezeStatus::Freezing(_) | FreezeStatus::Queued => compact_button(
                format!("insp-freeze-btn-{si}"),
                "Cancel",
                "Cancel freezing this strip",
            )
            .on_press(move |state: &mut DeskState| state.toggle_freeze_track(si)),
            FreezeStatus::OutOfDate => match &eligibility {
                Ok(_) => compact_button(
                    format!("insp-freeze-btn-{si}"),
                    "Refreeze",
                    "Re-render cached stem to match updated source",
                )
                .on_press(move |state: &mut DeskState| state.toggle_freeze_track(si)),
                Err(reason) => button_disabled(
                    format!("insp-freeze-btn-{si}"),
                    "Freeze",
                    freeze_reject_reason_text(reason),
                )
                .h(24.0)
                .px(8.0)
                .radius(5.0),
            },
            FreezeStatus::Live | FreezeStatus::Failed(_) => match &eligibility {
                Ok(_) => compact_button(
                    format!("insp-freeze-btn-{si}"),
                    "Freeze",
                    if st.is_bus {
                        "Freeze this bus and all of its upstream inputs to cached audio"
                    } else {
                        "Freeze this track to cached audio (fader, pan, M/S stay live)"
                    },
                )
                .on_press(move |state: &mut DeskState| state.toggle_freeze_track(si)),
                Err(reason) => button_disabled(
                    format!("insp-freeze-btn-{si}"),
                    "Freeze",
                    freeze_reject_reason_text(reason),
                )
                .h(24.0)
                .px(8.0)
                .radius(5.0),
            },
        };

        let mut freeze_card = col()
            .key(format!("insp-freeze-card-{si}"))
            .w(inner_w)
            .padding(10.0)
            .gap(6.0)
            .radius(6.0)
            .fill(theme::bg())
            .border(
                1.0,
                if freeze_st == FreezeStatus::Frozen {
                    theme::frozen()
                } else {
                    theme::line()
                },
            )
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
                            .child(body_bold(
                                if st.is_bus {
                                    "Bus freeze"
                                } else {
                                    "Track freeze"
                                },
                                theme::text(),
                            ))
                            .child(tag(status_lbl, status_bg, status_fg)),
                    )
                    .child(freeze_action),
            );

        if st.is_bus {
            if let Some(frozen_strip) = s.frozen_strips.get(&st.id) {
                let mut inputs_col = col()
                    .key(format!("insp-captured-inputs-{si}"))
                    .w_full()
                    .gap(4.0)
                    .child(meta_bold(
                        format!("Captured inputs ({})", frozen_strip.captured_inputs.len()),
                        theme::dim(),
                    ));
                for (ci, input_id) in frozen_strip.captured_inputs.iter().enumerate() {
                    let target_id = input_id.clone();
                    inputs_col = inputs_col.child(
                        row()
                            .key(format!("insp-captured-input-{si}-{ci}"))
                            .w_full()
                            .px(6.0)
                            .py(3.0)
                            .gap(6.0)
                            .items_center()
                            .justify_between()
                            .radius(4.0)
                            .fill(theme::well())
                            .border(1.0, theme::line())
                            .hover(theme::hover())
                            .press(theme::press())
                            .cursor(Cursor::Default)
                            .help(format!("Inspect captured input {input_id}"))
                            .on_press(move |state: &mut DeskState| {
                                if let Some(found) =
                                    state.strips.iter().find(|strip| strip.id == target_id)
                                {
                                    let nid = found.node_id;
                                    state.open_inspector_for_node(nid);
                                }
                            })
                            .child(
                                row()
                                    .items_center()
                                    .gap(5.0)
                                    .min_w(0.0)
                                    .child(dot(5.0, theme::frozen()))
                                    .child(meta_bold(input_id, theme::text()).truncate()),
                            )
                            .child(meta_text("Frozen in bus", theme::faint())),
                    );
                }
                freeze_card = freeze_card.child(inputs_col);
            } else if !captured_by_other {
                match &eligibility {
                    Ok(inputs) if !inputs.is_empty() => {
                        freeze_card = freeze_card.child(
                            text(format!("Captures: {}", inputs.join(", ")))
                                .font(theme::type_meta())
                                .color(theme::faint())
                                .wrap()
                                .w_full()
                                .min_w(0.0),
                        );
                    }
                    Err(reason) => {
                        freeze_card = freeze_card.child(
                            text(freeze_reject_reason_text(reason))
                                .font(theme::type_meta())
                                .color(theme::faint())
                                .wrap()
                                .w_full()
                                .min_w(0.0),
                        );
                    }
                    _ => {}
                }
            }
        }

        groups_col = groups_col.child(freeze_card);
    }

    // Vocal & Lyrics section (v1 parity): voice/mode/backend facts, synthesize trigger,
    // and clickable breath-delimited Phrases (N) list that seeks the playhead on click.
    let vocal_tr = (!st.is_bus)
        .then(|| s.vocals.track_by_index(si))
        .flatten()
        .or_else(|| s.vocals.track_by_node(st.node_id));
    if let Some(vt) = vocal_tr {
        let missing = vt.missing_count();
        let status_pill = if let Some(progress) = &s.vocal_progress {
            tag(
                format!("{} / {}", progress.ready, progress.total),
                theme::warn_fill(),
                theme::warn(),
            )
        } else if missing > 0 {
            tag(
                format!("{missing} pending"),
                theme::warn_fill(),
                theme::warn(),
            )
        } else if vt.phrases.is_empty() {
            tag("No lyrics", theme::well(), theme::dim())
        } else {
            tag("Ready", theme::ok_fill(), theme::ok())
        };

        let mut vocal_card = col()
            .key(format!("insp-vocal-card-{si}"))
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
                    .child(body_bold("♪ Vocal & Lyrics", theme::text()))
                    .child(status_pill),
            )
            .child(
                meta_text(
                    format!("{} · {} · {}", vt.voice, vt.mode, vt.backend_label),
                    theme::dim(),
                )
                .truncate(),
            );

        if vt.has_external_backend || missing > 0 {
            let fresh = missing == 0;
            let btn_lbl = if s.vocal_progress.is_some() {
                "Synthesizing…"
            } else if missing > 0 {
                "Synthesize uncached"
            } else {
                "Re-synthesize"
            };
            vocal_card = vocal_card.child(
                row()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(meta_text(
                        s.vocal_progress
                            .as_ref()
                            .map_or_else(|| vt.status_summary(), |p| p.clock()),
                        theme::faint(),
                    ))
                    .child(
                        compact_button(
                            format!("insp-vocal-synth-{si}"),
                            btn_lbl,
                            if fresh {
                                "Force fresh vocal synthesis for this piece"
                            } else {
                                "Synthesize uncached vocal phrases"
                            },
                        )
                        .on_press(move |state: &mut DeskState| state.synthesize_vocals(fresh)),
                    ),
            );
        }

        if !vt.phrases.is_empty() {
            let ph_tick = s.playhead_tick();
            let mut phrases_list = col().w_full().gap(3.0);
            for (pi, ph) in vt.phrases.iter().enumerate() {
                let start_tick = ph.start_tick;
                let is_active = ph_tick >= ph.start_tick && ph_tick < ph.end_tick;
                let bb = s.format_tick_bar_beat_short(ph.start_tick);
                let phrase_display = if ph.sung_text.is_empty() {
                    "(vocalise)".to_owned()
                } else {
                    ph.sung_text.clone()
                };
                let (symbol, tint, source) = if !vt.has_external_backend {
                    ("–", theme::dim(), vt.backend_label.as_str())
                } else if ph.cached {
                    ("●", theme::ok(), "Cached singing")
                } else {
                    ("○", theme::warn(), "Built-in preview")
                };
                let tip = format!(
                    "{source} · {:.2}s · {:.1}s · {} — click to seek",
                    ph.start_s, ph.dur_s, phrase_display
                );
                let mut prow = row()
                    .key(format!("insp-vocal-phrase-{si}-{pi}"))
                    .w_full()
                    .px(6.0)
                    .py(4.0)
                    .gap(6.0)
                    .items_center()
                    .radius(4.0)
                    .fill(if is_active {
                        theme::accent_fill()
                    } else {
                        theme::well()
                    })
                    .border(
                        1.0,
                        if is_active {
                            theme::accent()
                        } else {
                            theme::line()
                        },
                    )
                    .hover(theme::hover())
                    .press(theme::press())
                    .cursor(Cursor::Default)
                    .help(tip)
                    .on_press(move |state: &mut DeskState| state.seek_to_tick(start_tick))
                    .child(meta_mono(bb, theme::faint()).w(36.0))
                    .child(meta_bold(symbol, tint))
                    .child(
                        meta_text(
                            &phrase_display,
                            if is_active {
                                theme::text()
                            } else {
                                theme::dim()
                            },
                        )
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&phrase_display),
                    );
                if ph.has_expr {
                    prow = prow.child(meta_bold("✦ expr", theme::accent()));
                }
                phrases_list = phrases_list.child(prow);
            }

            vocal_card = vocal_card
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(meta_bold(
                            format!("Phrases ({})", vt.phrases.len()),
                            theme::dim(),
                        ))
                        .child(meta_text("Click to seek", theme::faint())),
                )
                .child(phrases_list);
        }

        groups_col = groups_col.child(vocal_card);
    }

    let mut has_plugin = false;
    for dev in s.mix_reference_topology().devices.iter().filter(|dev| {
        dev.is_external_plugin()
            && (st.chain_nodes.contains(&dev.node_id) || st.node_id == dev.node_id)
    }) {
        has_plugin = true;
        let node = dev.node_id;
        let status = &s.recovery.status;
        let state = if status.dirty.contains(&node) {
            "Uncaptured edits"
        } else if status.captured.contains(&node) {
            "Captured for restart"
        } else {
            "Score settings"
        };
        groups_col = groups_col.child(
            col()
                .key(format!("insp-plugin-{}", node.0))
                .w(inner_w)
                .padding(10.0)
                .gap(6.0)
                .radius(6.0)
                .fill(theme::bg())
                .border(1.0, theme::line())
                .child(
                    body_bold(&dev.path, theme::text())
                        .w_full()
                        .truncate()
                        .help_when_truncated(&dev.path),
                )
                .child(meta_text(
                    state,
                    if status.dirty.contains(&node) {
                        theme::warn()
                    } else {
                        theme::dim()
                    },
                ))
                .child(crate::view::recovery::plugin_buttons(s, node, "insp")),
        );
    }

    if groups_order.is_empty() && vocal_tr.is_none() && !has_plugin {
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
                        .child(meta_mono(
                            format!("{} params", group_params.len()),
                            theme::faint(),
                        )),
                );

            for &(pi, p) in &set_params {
                let is_auto = s.is_param_automated(p.node_id, p.param_idx);
                card = card.child(inspector_param_slider(
                    si,
                    pi,
                    p,
                    slider_w,
                    is_auto,
                    s.document.source_generation,
                ));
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
                        let is_auto = s.is_param_automated(p.node_id, p.param_idx);
                        card = card.child(inspector_param_slider(
                            si,
                            pi,
                            p,
                            slider_w,
                            is_auto,
                            s.document.source_generation,
                        ));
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
            col()
                .key("inspector-scroll")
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
    is_automated: bool,
    generation: u64,
) -> El {
    let target = ControlEdit::new(generation, Control::Parameter(si, pi));
    let init_n = p.normalized;
    let def_n = param_to_norm(p.default_value, p.scale);
    let dirty = (p.value - p.default_value).abs() > 1e-3;
    let def_fmt = crate::mix::format_param_value(p.default_value, p.scale, p.domain);

    col()
        .key(format!("flow-p-{si}-{pi}"))
        .label(format!("{} · {}", p.device_group, p.label))
        .a11y_value(&p.formatted)
        .w(bar_w)
        .gap(4.0)
        .cursor(Cursor::ResizeColumn)
        .help(if is_automated {
            format!(
                "{}: {} (automated · source {}) · drag left/right, Shift for fine, double-click to reset",
                p.label, p.formatted, def_fmt
            )
        } else {
            format!(
                "{}: {} (source {}) · drag left/right, Shift for fine, double-click to reset",
                p.label, p.formatted, def_fmt
            )
        })
        .on_double_press(move |state: &mut DeskState| {
            if state.document.source_generation == generation {
                state.set_strip_param_norm(si, pi, def_n, true);
            }
        })
        // RELATIVE DRAG — clicking NEVER jumps the parameter value!
        .on_drag(move |state: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            if !target.accepts(state, d.phase) {
                return;
            }
            match d.phase {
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
            }
        })
        .child(
            row()
                .w(bar_w)
                .justify_between()
                .items_center()
                .gap(4.0)
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .children(dirty.then(|| dot(5.0, theme::accent())))
                        .child(
                            meta_text(&p.label, theme::dim())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&p.label),
                        )
                        .children(is_automated.then(|| {
                            tag("Auto", theme::accent_fill(), theme::accent())
                                .help("Automated on the Arrangement timeline (press A to view curves)")
                        })),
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
