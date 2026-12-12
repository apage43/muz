//! Calm Listen-first Arrangement stage: Song Map, adaptive Now/Next harmony bar,
//! bus-grouped collapsible track lanes, separate Selection vs. Loop, real `PartScore`
//! clip previews, `26×24px` M/S controls with hover isolation, and zero-rebuild 60fps
//! `Live` playhead & stereo meters.

use crate::state::{
    AutoInterp, AutoOwner, AutomationLane, DeskLayout, DeskState, Dock, DrumBand, FreezeStatus,
    NoteContourPt, TimelineGeometry, compute_fitted_pitch_range,
};
use crate::theme;
use crate::widgets::{
    body_bold, compact_button, compact_toggle, control_text, dot, heading_text, link, meta_bold,
    meta_mono, meta_text, ms_toggle, tag,
};
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
use rune::{
    Color, Cursor, Drag, El, LineCap, MagnifyEvent, Phase, ScrollSpec, Shape, Tx, WheelEvent,
    canvas, col, el, row,
};

/// Slim height for an expanded multi-track bus folder divider bar.
pub const EXPANDED_FOLDER_H: f32 = 28.0;

/// Compact height for an automation / performance curve sub-lane.
pub const AUTO_SUBLANE_H: f32 = 34.0;

/// Minimum average visible chord width (px) before switching Harmony row to live Chord Grid.
pub const CHORD_GRID_MIN_AVG_PX: f32 = 34.0;

/// Decide whether the Harmony row should render the live pixel-aligned Chord Grid.
/// Returns `true` whenever visible chord spans average `>= 34.0 px` at the current camera zoom.
pub fn should_show_chord_grid(
    all_chords: &[(ScoreTick, ScoreTick, &str)],
    geom: TimelineGeometry,
) -> bool {
    let mut visible_count = 0usize;
    let mut total_px = 0.0_f32;
    for &(t0, t1, _) in all_chords {
        let x0 = geom.tick_to_x(t0);
        let x1 = geom.tick_to_x(t1);
        if x1 <= 0.0 || x0 >= geom.width {
            continue;
        }
        visible_count += 1;
        total_px += (x1 - x0).max(0.0);
    }
    visible_count > 0 && (total_px / visible_count as f32) >= CHORD_GRID_MIN_AVG_PX
}

fn handle_timeline_wheel(
    st: &mut DeskState,
    e: WheelEvent,
    origin_x: f32,
    timeline_w: f32,
) -> bool {
    if e.mods.alt || ((e.mods.ctrl || e.mods.cmd) && e.mods.shift) {
        if e.dy.abs() < 1e-4 {
            return true;
        }
        let step = if e.dy < 0.0 { 1 } else { -1 };
        st.step_lane_zoom(step);
        true
    } else if e.mods.ctrl || e.mods.cmd {
        if e.dy.abs() < 1e-4 {
            return true;
        }
        let factor = if e.precise {
            (-e.dy * 0.0045).clamp(-0.35, 0.35).exp()
        } else if e.dy < 0.0 {
            1.25
        } else {
            0.8
        };
        st.zoom_arrangement_at_x(factor, e.x, origin_x);
        true
    } else if e.mods.shift || (e.dx.abs() > 1.0 && e.dx.abs() > e.dy.abs() * 1.4) {
        let delta = if e.dx.abs() > 1.0 && !e.mods.shift {
            -e.dx
        } else {
            -e.dy
        };
        if delta.abs() > 0.05 {
            st.pan_arrangement(delta, timeline_w);
        }
        true
    } else {
        false
    }
}

fn handle_timeline_magnify(st: &mut DeskState, e: MagnifyEvent, origin_x: f32) -> bool {
    if !e.delta.is_finite() || e.delta.abs() < 1e-4 {
        return true;
    }
    // Symmetric multiplicative zoom (`exp(+d) * exp(-d) == 1.0`): smooth pinch and crisp 1.25x wheel notch
    let factor = (e.delta.clamp(-0.8, 0.8) * 0.372).exp();
    st.zoom_arrangement_at_x(factor, e.x, origin_x);
    true
}

/// Compact 60px Song Map strip used both when the dock is maximized AND at the top of `Source` stage.
pub fn compact_song_map_bar(s: &DeskState, w: f32, h: f32) -> El {
    let pad = 8.0;
    let inner_w = (w - pad * 2.0).max(200.0);
    let map_h = (h - pad * 2.0).clamp(28.0, 44.0);
    let geom = s.overview_geometry_for(inner_w);

    let mut sec_strip = el()
        .key("compact-song-map-strip")
        .size(inner_w, map_h)
        .fill(theme::well())
        .radius(6.0)
        .border(1.0, theme::line())
        .clip_rounded(6.0)
        .cursor(Cursor::Default);

    for (idx, sec) in s.document.topology.spine.sections.iter().enumerate() {
        let x0 = geom.tick_to_x(sec.span.start);
        let x1 = geom.tick_to_x(sec.span.end);
        if x1 < 0.0 || x0 > inner_w {
            continue;
        }
        let sw = (x1 - x0 - 2.0).max(16.0);
        let is_active = s.active_section().is_some_and(|a| a.id == sec.id);
        let display = s.humanized_section_name(&sec.id);
        let tip = format!(
            "{display} ({}) · click to seek, double-click to loop",
            sec.id
        );
        sec_strip = sec_strip.child(
            row()
                .key(format!("cmap-sec-{idx}"))
                .size(sw, map_h - 2.0)
                .px(8.0)
                .items_center()
                .radius(5.0)
                .fill(if is_active {
                    theme::accent_fill()
                } else {
                    theme::surface()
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
                .on_press(move |st: &mut DeskState| st.seek_to_section(idx))
                .on_double_press(move |st: &mut DeskState| st.loop_section(idx))
                .absolute(x0 + 1.0, 1.0)
                .child(
                    control_text(
                        &display,
                        if is_active {
                            theme::text()
                        } else {
                            theme::dim()
                        },
                    )
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&display),
                ),
        );
    }

    sec_strip = sec_strip.child(
        el().key("compact-map-playhead")
            .size(2.0, map_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.overview_playhead),
    );

    el().key("compact-song-map-panel")
        .size(w, h)
        .padding(pad)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(sec_strip)
}

/// Sizes of the Arrangement panel's rows, shared by its components.
#[derive(Clone, Copy)]
struct ArrangementFrame {
    w: f32,
    h: f32,
    compact: bool,
    inner_pad: f32,
    content_w: f32,
    lane_hdr_w: f32,
    timeline_w: f32,
    geom: crate::state::TimelineGeometry,
    show_hscroll: bool,
    header_h: f32,
    sec_h: f32,
    harmony_h: f32,
    hscroll_h: f32,
    hint_h: f32,
    row_gap: f32,
    v_gaps: f32,
    lane_meter_w: f32,
    group_h: f32,
    track_h: f32,
}

impl ArrangementFrame {
    fn new(s: &DeskState, l: &DeskLayout) -> Self {
        let w = l.center_w;
        let h = l.stage_h;

        let compact = l.compact;
        let listen_mode = s.is_listen_mode();
        let inner_pad = l.arr_inner_pad;
        let content_w = (w - inner_pad * 2.0).max(160.0);

        let lane_hdr_w = l.lane_hdr_w;
        let timeline_w = l.timeline_w;
        let geom = s.timeline_geometry();
        let show_hscroll = !geom.is_fit();

        let header_h = if listen_mode { 32.0 } else { 28.0 };
        let sec_h = if listen_mode { 40.0 } else { 32.0 };
        let harmony_h = if listen_mode { 30.0 } else { 26.0 };
        let hscroll_h = if show_hscroll { 14.0 } else { 0.0 };
        let hint_h = if listen_mode && s.shell.show_key_hints {
            24.0
        } else {
            0.0
        };
        let row_gap = 6.0;
        let mut v_gap_count = 3.0;
        if show_hscroll {
            v_gap_count += 1.0;
        }
        if hint_h > 0.0 {
            v_gap_count += 1.0;
        }
        let v_gaps = row_gap * v_gap_count;
        // Exact single source of truth shared with `DeskLayout` and `LiveBindings` (zero drift).
        let lane_meter_w = l.lane_meter_w;
        let group_h = if listen_mode {
            s.lane_group_height()
        } else if s.collapsed_buses.len() >= 5 && s.lane_zoom_level == 1 {
            34.0
        } else {
            (s.lane_group_height() * 0.82).max(34.0).round()
        };
        let track_h = if listen_mode {
            s.lane_track_height()
        } else {
            (s.lane_track_height() * 0.82).max(34.0).round()
        };
        Self {
            w,
            h,
            compact,
            inner_pad,
            content_w,
            lane_hdr_w,
            timeline_w,
            geom,
            show_hscroll,
            header_h,
            sec_h,
            harmony_h,
            hscroll_h,
            hint_h,
            row_gap,
            v_gaps,
            lane_meter_w,
            group_h,
            track_h,
        }
    }
}

pub fn arrangement_panel(s: &DeskState, l: &DeskLayout) -> El {
    let (w, h) = (l.center_w, l.stage_h);

    // When a maximized dock shrinks stage to ~68px, render the calm Song Map strip only
    if h <= 84.0 {
        return compact_song_map_bar(s, w, h);
    }
    let f = ArrangementFrame::new(s, l);
    let groups = s.bus_groups();
    let mut panel = col()
        .key("arr-panel")
        .size(f.w, f.h)
        .padding(f.inner_pad)
        .gap(f.row_gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(arrangement_header(s, &f, groups))
        .child(song_map_row(s, &f))
        .child(harmony_row(s, &f))
        .child(arrangement_lanes(s, &f, groups))
        .children(arrangement_hscroll(s, &f));
    if f.hint_h > 0.0 {
        panel = panel.child(arrangement_hint_line(&f));
    }
    panel
}

/// Header: title, selection and loop chips, group/automation toggles, lane height and zoom.
fn arrangement_header(
    s: &DeskState,
    f: &ArrangementFrame,
    groups: &[crate::state::BusGroup],
) -> El {
    let ArrangementFrame {
        content_w,
        geom,
        header_h,
        ..
    } = *f;

    let zoom_label = if geom.is_fit() {
        "Fit".into()
    } else {
        format!("{:.0}%", geom.zoom_ratio() * 100.0)
    };
    let first_sound = s.first_sound_tick();
    let bar1_silent = first_sound.0 > 0 && s.playhead_tick().0 == 0;

    let tight = content_w < 760.0;
    let very_tight = content_w < 600.0;
    let has_sel = s.selection.bars.is_some();

    // ---- 1. Clean Arrangement Header (Sentence case, NO ALL-CAPS) ----
    let meta_summary = format!(
        "{} bars · {} · {} tracks",
        s.total_bars(),
        s.total_duration_label(),
        s.document.topology.tracks.len()
    );
    let mut header_left = row()
        .items_center()
        .gap(if tight { 6.0 } else { 10.0 })
        .grow(1.0)
        .min_w(0.0)
        .clip_rounded(0.0)
        .child(heading_text("Arrangement"));

    if (!very_tight && !has_sel) || content_w >= 860.0 {
        header_left = header_left.child(
            meta_text(&meta_summary, theme::dim())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&meta_summary),
        );
    }

    if bar1_silent && content_w >= 620.0 {
        header_left = header_left.child(
            link(
                "arr-skip-first-sound",
                if tight {
                    "First sound"
                } else {
                    "Skip to first sound"
                },
                "Jump playhead to the first sounding bar of the piece",
            )
            .on_press(|st: &mut DeskState| st.skip_to_first_sound()),
        );
    }

    if let Some(sel_span) = s.selection.bars {
        header_left = header_left
            .child(tag(
                if tight {
                    format!("Bars {}", s.format_span_bars(sel_span))
                } else {
                    format!("Selected bars {}", s.format_span_bars(sel_span))
                },
                theme::accent_fill(),
                theme::text(),
            ))
            .child(
                link(
                    "arr-sketch-selection",
                    if tight { "Sketch" } else { "Sketch these bars" },
                    "Open Sketch workbench on the selected bar range",
                )
                .on_press(|st: &mut DeskState| st.open_sketch_on_selection()),
            )
            .child(
                compact_button("arr-clear-sel", "Clear", "Clear bar selection")
                    .px(if tight { 5.0 } else { 8.0 })
                    .on_press(|st: &mut DeskState| st.clear_selection()),
            );
    }

    let mut header_right = row().items_center().gap(if very_tight { 4.0 } else { 6.0 });
    if let Some(loop_sp) = s.transport.loop_span
        && s.transport.looping
        && content_w >= 540.0
    {
        header_right = header_right.child(
            compact_button(
                "clear-loop-pill",
                format!("Loop {} ×", s.format_span_bars(loop_sp)),
                "Clear loop range and turn loop off",
            )
            .px(if tight { 5.0 } else { 8.0 })
            .on_press(|st: &mut DeskState| {
                st.transport.looping = false;
                st.set_loop_span(None);
                st.set_status("Loop cleared");
            }),
        );
    }

    let folder_groups: Vec<&crate::state::BusGroup> = groups
        .iter()
        .filter(|g| g.is_collapsible_folder())
        .collect();
    if !folder_groups.is_empty() {
        let all_collapsed = folder_groups
            .iter()
            .all(|g| s.collapsed_buses.contains(&g.bus_id));
        let folder_ids: Vec<String> = folder_groups.iter().map(|g| g.bus_id.clone()).collect();
        header_right = header_right.child(
            compact_button(
                "arr-toggle-groups",
                if all_collapsed {
                    if tight { "Expand" } else { "Expand all" }
                } else if tight {
                    "Collapse"
                } else {
                    "Collapse all"
                },
                if all_collapsed {
                    "Expand all bus groups to show individual tracks"
                } else {
                    "Collapse multi-track buses into group rows"
                },
            )
            .px(if tight { 6.0 } else { 8.0 })
            .on_press(move |st: &mut DeskState| {
                if all_collapsed {
                    st.collapsed_buses.clear();
                } else {
                    for bid in &folder_ids {
                        st.collapsed_buses.insert(bid.clone());
                    }
                }
                st.bus_collapse_memory.insert(
                    st.document.compile_target_path.clone(),
                    st.collapsed_buses.clone(),
                );
            }),
        );
    }

    if !s.automation_lanes.is_empty() {
        header_right = header_right.child(
            compact_toggle(
                "arr-toggle-auto",
                "Auto",
                s.show_all_automation,
                format!(
                    "Show all {} automation & performance curve(s) (A)",
                    s.automation_lanes.len()
                ),
            )
            .px(if tight { 5.0 } else { 7.0 })
            .help_keys(["A"])
            .on_press(|st: &mut DeskState| st.toggle_all_automation()),
        );
    }

    let has_custom_heights = !s.lane_heights.is_empty();
    let mut hzoom_group = row().items_center().gap(2.0);
    if !very_tight {
        hzoom_group = hzoom_group.child(
            compact_button("arr-hzoom-out", "H−", "Shorter lane height (Alt+Wheel)")
                .px(5.0)
                .on_press(|st: &mut DeskState| st.step_lane_zoom(-1)),
        );
    }
    hzoom_group = hzoom_group.child(
        compact_button(
            "arr-hzoom-cycle",
            s.lane_zoom_label(),
            if has_custom_heights {
                "Reset individual lane heights"
            } else {
                "Cycle lane height: Compact (34px), Medium (52px), Tall (80px)"
            },
        )
        .px(if very_tight { 5.0 } else { 7.0 })
        .on_press(|st: &mut DeskState| st.cycle_lane_zoom()),
    );
    if !very_tight {
        hzoom_group = hzoom_group.child(
            compact_button("arr-hzoom-in", "H+", "Taller lane height (Alt+Wheel)")
                .px(5.0)
                .on_press(|st: &mut DeskState| st.step_lane_zoom(1)),
        );
    }
    header_right = header_right.child(hzoom_group);

    header_right = header_right.child(
        row()
            .items_center()
            .gap(2.0)
            .child(
                compact_button("arr-zoom-out", "−", "Zoom timeline out (−)")
                    .px(if very_tight { 5.0 } else { 7.0 })
                    .help_keys(["-"])
                    .on_press(|st: &mut DeskState| st.zoom_arrangement_keyboard(0.8)),
            )
            .child(
                compact_button(
                    "arr-zoom-reset",
                    zoom_label,
                    "Reset timeline zoom to fit entire piece (0)",
                )
                .px(if very_tight { 5.0 } else { 8.0 })
                .help_keys(["0"])
                .on_press(|st: &mut DeskState| st.reset_arrangement_zoom()),
            )
            .child(
                compact_button("arr-zoom-in", "+", "Zoom timeline in (+)")
                    .px(if very_tight { 5.0 } else { 7.0 })
                    .help_keys(["+"])
                    .on_press(|st: &mut DeskState| st.zoom_arrangement_keyboard(1.25)),
            ),
    );

    row()
        .size(content_w, header_h)
        .gap(6.0)
        .items_center()
        .justify_between()
        .clip_rounded(0.0)
        .child(header_left)
        .child(header_right)
}

/// Clamp a left-edge drag on a tick span so `0 <= lo <= hi` ALWAYS holds, even for
/// sub-beat pickups at tick 0 or spans shorter than `preferred_min_len`.
pub(crate) fn clamp_span_left_drag(
    origin: i64,
    dx_ticks: i64,
    cur_start: i64,
    cur_end: i64,
    preferred_min_len: i64,
) -> i64 {
    let current_len = (cur_end - cur_start).max(1);
    let min_len = preferred_min_len.max(1).min(current_len);
    let max_start = (cur_end - min_len).max(0);
    origin.saturating_add(dx_ticks).clamp(0, max_start)
}

/// Clamp a right-edge drag on a tick span so `0 <= lo <= hi` ALWAYS holds, even for
/// sub-beat tail/coda sections at the end of a piece or spans shorter than `preferred_min_len`.
pub(crate) fn clamp_span_right_drag(
    origin: i64,
    dx_ticks: i64,
    cur_start: i64,
    cur_end: i64,
    total_ticks: i64,
    preferred_min_len: i64,
) -> i64 {
    let max_end = total_ticks.max(0);
    let current_len = (cur_end - cur_start).max(1);
    let min_len = preferred_min_len.max(1).min(current_len);
    let min_end = cur_start.saturating_add(min_len).clamp(0, max_end);
    origin.saturating_add(dx_ticks).clamp(min_end, max_end)
}

/// The song map overview: sections, loop range and the viewport bracket when zoomed in.
fn song_map_row(s: &DeskState, f: &ArrangementFrame) -> El {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        timeline_w,
        geom,
        sec_h,
        ..
    } = *f;

    let overview_geom = s.overview_geometry_for(timeline_w);
    let mut sec_strip = el()
        .key("arr-sec-strip")
        .size(timeline_w, sec_h)
        .fill(theme::well())
        .radius(6.0)
        .border(1.0, theme::line())
        .clip_rounded(6.0)
        .cursor(Cursor::Default)
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            handle_timeline_wheel(st, e, 0.0, timeline_w)
        })
        .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
            handle_timeline_magnify(st, e, 0.0)
        })
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let ov = st.overview_geometry_for(timeline_w);
            let snap = !tx.mods().alt;
            let snap_tick = |t: ScoreTick| -> ScoreTick {
                if snap {
                    st.document.bars.nearest_boundary(t)
                } else {
                    t
                }
            };
            match d.phase {
                Phase::Down => {
                    let t = ov.x_to_tick(d.x);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    if (d.x - d.start_x).abs() > 8.0 {
                        let t0 = snap_tick(ov.x_to_tick(d.start_x));
                        let t1 = snap_tick(ov.x_to_tick(d.x));
                        let (lo, hi) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
                        if hi > lo {
                            st.set_bar_selection(Some(TickSpan { start: lo, end: hi }));
                        }
                    }
                }
                Phase::Up => {}
            }
        });

    for (idx, sec) in s.document.topology.spine.sections.iter().enumerate() {
        let x0 = overview_geom.tick_to_x(sec.span.start);
        let x1 = overview_geom.tick_to_x(sec.span.end);
        if x1 < 0.0 || x0 > timeline_w {
            continue;
        }
        let sw = (x1 - x0 - 2.0).max(16.0);
        let is_active = s.active_section().is_some_and(|a| a.id == sec.id);
        let display = s.humanized_section_name(&sec.id);
        let bars_str = s.format_span_bars(sec.span);
        let tip = format!(
            "{display} · bars {bars_str} ({}) · click seeks, double-click loops",
            sec.id
        );
        let sec_x = x0 + 1.0;
        sec_strip = sec_strip.child(
            row()
                .key(format!("sec-{idx}"))
                .size(sw, sec_h - 4.0)
                .px(8.0)
                .items_center()
                .radius(5.0)
                .fill(if is_active {
                    theme::accent_fill()
                } else {
                    theme::surface()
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
                .on_double_press(move |st: &mut DeskState| st.loop_section(idx))
                .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                    let ov = st.overview_geometry_for(timeline_w);
                    let snap = !tx.mods().alt;
                    let snap_tick = |t: ScoreTick| -> ScoreTick {
                        if snap {
                            st.document.bars.nearest_boundary(t)
                        } else {
                            t
                        }
                    };
                    match d.phase {
                        Phase::Down => {}
                        Phase::Move => {
                            if (d.x - d.start_x).abs() > 4.0 {
                                let t0 = snap_tick(ov.x_to_tick(sec_x + d.start_x));
                                let t1 = snap_tick(ov.x_to_tick(sec_x + d.x));
                                let (lo, hi) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
                                if hi > lo {
                                    st.set_bar_selection(Some(TickSpan { start: lo, end: hi }));
                                }
                            }
                        }
                        Phase::Up if !d.cancelled() => {
                            if (d.x - d.start_x).abs() <= 4.0 {
                                st.seek_to_section(idx);
                            }
                        }
                        Phase::Up => {}
                    }
                })
                .absolute(sec_x, 2.0)
                .child(
                    control_text(
                        &display,
                        if is_active {
                            theme::text()
                        } else {
                            theme::dim()
                        },
                    )
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&display),
                ),
        );
    }

    // Visible Viewport Bracket on Song Map whenever zoomed in (`zoom > 1.0`), painted BELOW
    // loop resize handles so handles stay draggable; only the bottom grip bar captures drag
    // so clicks and drags on section pills underneath are never swallowed.
    if !geom.is_fit() {
        let bx0 = overview_geom
            .beat_to_x(geom.scroll_beat)
            .clamp(0.0, (timeline_w - 18.0).max(0.0));
        let bx1 = overview_geom
            .beat_to_x(geom.scroll_beat + geom.visible_beats())
            .clamp((bx0 + 18.0).min(timeline_w.max(0.0)), timeline_w.max(0.0));
        let bw = (bx1 - bx0).max(18.0).min(timeline_w.max(18.0));
        let init_scroll = geom.scroll_beat;
        sec_strip = sec_strip
            .child(
                el().key("arr-songmap-viewport-bracket")
                    .size(bw, sec_h - 2.0)
                    .radius(5.0)
                    .fill(theme::accent_fill().alpha(0.18))
                    .border(2.0, theme::accent())
                    .absolute(bx0, 1.0),
            )
            .child(
                el().key("arr-songmap-viewport-grab")
                    .size(bw, 8.0)
                    .radius(3.0)
                    .fill(theme::accent().alpha(0.45))
                    .hover(theme::accent().alpha(0.75))
                    .hover_alone()
                    .cursor(Cursor::Grab)
                    .help("Drag bar to pan zoomed timeline viewport")
                    .absolute(bx0, (sec_h - 9.0).max(0.0))
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| {
                        let ov = st.overview_geometry_for(timeline_w);
                        match d.phase {
                            Phase::Down => {
                                d.data = init_scroll as f32;
                            }
                            Phase::Move => {
                                let delta_beats = (d.dx as f64) / ov.px_per_beat.max(1e-6);
                                st.set_arrangement_scroll_beat(d.data as f64 + delta_beats, true);
                            }
                            Phase::Up => {}
                        }
                    }),
            );
    }

    // Loop range overlay + left/right resize handles painted ABOVE the viewport bracket so
    // loop handles stay draggable even inside the zoomed viewport bracket.
    if let Some(span) = s.transport.loop_span
        && s.transport.looping
    {
        let lx0 = overview_geom.tick_to_x(span.start).clamp(0.0, timeline_w);
        let lx1 = overview_geom.tick_to_x(span.end).clamp(0.0, timeline_w);
        let lw = (lx1 - lx0).max(6.0);
        sec_strip = sec_strip
            .child(
                el().key("arr-loop-bar")
                    .size(lw, 4.0)
                    .fill(theme::playhead())
                    .absolute(lx0, 0.0),
            )
            .child(
                el().key("sel-handle-left")
                    .size(8.0, sec_h)
                    .radius(2.0)
                    .fill(theme::playhead())
                    .cursor(Cursor::ResizeColumn)
                    .help("Drag to adjust loop start (Alt for unsnapped)")
                    .absolute((lx0 - 3.0).clamp(0.0, (timeline_w - 8.0).max(0.0)), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.transport.loop_span {
                            let ov = st.overview_geometry_for(timeline_w);
                            let dx_ticks = ((d.dx as f64 / ov.px_per_beat.max(1e-6))
                                * CANONICAL_PPQ as f64)
                                .round() as i64;
                            match d.phase {
                                Phase::Down => {
                                    st.drag_origin_tick = Some(cur.start.0);
                                }
                                Phase::Move | Phase::Up if !d.cancelled() => {
                                    let origin = if d.phase == Phase::Up {
                                        st.drag_origin_tick.take().unwrap_or(cur.start.0)
                                    } else {
                                        st.drag_origin_tick.unwrap_or(cur.start.0)
                                    };
                                    let raw = clamp_span_left_drag(
                                        origin,
                                        dx_ticks,
                                        cur.start.0,
                                        cur.end.0,
                                        CANONICAL_PPQ,
                                    );
                                    let snapped = if tx.mods().alt {
                                        ScoreTick(raw)
                                    } else {
                                        st.document.bars.nearest_boundary(ScoreTick(raw))
                                    };
                                    if snapped < cur.end {
                                        st.set_loop_span(Some(TickSpan {
                                            start: snapped,
                                            end: cur.end,
                                        }));
                                    }
                                }
                                Phase::Up => {
                                    st.drag_origin_tick = None;
                                }
                                Phase::Move => {}
                            }
                        }
                    }),
            )
            .child(
                el().key("sel-handle-right")
                    .size(8.0, sec_h)
                    .radius(2.0)
                    .fill(theme::playhead())
                    .cursor(Cursor::ResizeColumn)
                    .help("Drag to adjust loop end (Alt for unsnapped)")
                    .absolute((lx1 - 4.0).clamp(0.0, (timeline_w - 8.0).max(0.0)), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.transport.loop_span {
                            let ov = st.overview_geometry_for(timeline_w);
                            let dx_ticks = ((d.dx as f64 / ov.px_per_beat.max(1e-6))
                                * CANONICAL_PPQ as f64)
                                .round() as i64;
                            match d.phase {
                                Phase::Down => {
                                    st.drag_origin_tick = Some(cur.end.0);
                                }
                                Phase::Move | Phase::Up if !d.cancelled() => {
                                    let origin = if d.phase == Phase::Up {
                                        st.drag_origin_tick.take().unwrap_or(cur.end.0)
                                    } else {
                                        st.drag_origin_tick.unwrap_or(cur.end.0)
                                    };
                                    let total_t = st.total_ticks().0.max(0);
                                    let raw = clamp_span_right_drag(
                                        origin,
                                        dx_ticks,
                                        cur.start.0,
                                        cur.end.0,
                                        total_t,
                                        CANONICAL_PPQ,
                                    );
                                    let snapped = if tx.mods().alt {
                                        ScoreTick(raw)
                                    } else {
                                        st.document.bars.nearest_boundary(ScoreTick(raw))
                                    };
                                    if snapped > cur.start {
                                        st.set_loop_span(Some(TickSpan {
                                            start: cur.start,
                                            end: snapped,
                                        }));
                                    }
                                }
                                Phase::Up => {
                                    st.drag_origin_tick = None;
                                }
                                Phase::Move => {}
                            }
                        }
                    }),
            );
    }

    sec_strip = sec_strip.child(
        el().key("arr-sec-playhead")
            .size(2.0, sec_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.overview_playhead),
    );

    row()
        .size(content_w, sec_h)
        .child(
            row()
                .size(lane_hdr_w, sec_h)
                .px(8.0)
                .items_center()
                .child(meta_bold("Song map", theme::dim())),
        )
        .child(sec_strip)
}

/// The harmony row: a chord grid when chords are wide enough, else a compact readout.
fn harmony_row(s: &DeskState, f: &ArrangementFrame) -> El {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        timeline_w,
        geom,
        harmony_h,
        ..
    } = *f;

    let mut all_chords: Vec<(ScoreTick, ScoreTick, &str)> = Vec::new();
    for sec in &s.document.topology.spine.sections {
        for (i, (tick, ch)) in sec.harmony.iter().enumerate() {
            let end = sec
                .harmony
                .get(i + 1)
                .map(|(t, _)| *t)
                .unwrap_or(sec.span.end);
            let Some(ch) = ch else { continue };
            if let Some(prev) = all_chords.last_mut()
                && prev.1 == *tick
                && prev.2 == ch.symbol.as_str()
            {
                prev.1 = end;
            } else {
                all_chords.push((*tick, end, ch.symbol.as_str()));
            }
        }
    }

    let show_chord_ruler = should_show_chord_grid(&all_chords, geom);
    let key_lbl = s.keyboard.guide.key_label();

    let harmony_body = if show_chord_ruler {
        let ph_tick = s.playhead_tick();
        let mut chord_strip = el()
            .key("arr-chord-strip")
            .size(timeline_w, harmony_h)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .radius(5.0)
            .clip_rounded(5.0)
            .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
                handle_timeline_wheel(st, e, 0.0, timeline_w)
            })
            .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
                handle_timeline_magnify(st, e, 0.0)
            });

        // Subtle key/lead-in label when the piece opens with bars before the first chord symbol
        if let Some(&(first_t0, _, _)) = all_chords.first() {
            let first_x0 = geom.tick_to_x(first_t0);
            if first_x0 >= 48.0 {
                let lead_w = first_x0.min(timeline_w);
                chord_strip = chord_strip.child(
                    row()
                        .key("ch-lead-in")
                        .size(lead_w, harmony_h)
                        .px(8.0)
                        .items_center()
                        .absolute(0.0, 0.0)
                        .child(meta_text(&key_lbl, theme::faint()).min_w(0.0).truncate()),
                );
            }
        }

        for (ci, (t0, t1, sym)) in all_chords.iter().enumerate() {
            let x0 = geom.tick_to_x(*t0);
            let x1 = geom.tick_to_x(*t1);
            if x1 <= 0.0 || x0 >= timeline_w {
                continue;
            }
            let vis_x0 = x0.max(0.0);
            let vis_x1 = x1.min(timeline_w);
            let cw = (vis_x1 - vis_x0).max(1.0);
            let is_now = ph_tick >= *t0 && ph_tick < *t1;
            let bar_span = s.format_span_bars(TickSpan {
                start: *t0,
                end: *t1,
            });
            let pad_x = if cw >= 42.0 { 6.0 } else { 3.0 };
            let mut cell = row()
                .key(format!("ch-{ci}"))
                .size(cw, harmony_h)
                .px(pad_x)
                .items_center()
                .fill(if is_now {
                    theme::accent_fill().alpha(0.35)
                } else {
                    theme::shade(0.0)
                })
                .border(1.0, theme::line())
                .cursor(Cursor::Default)
                .help(format!("{sym} · bars {bar_span}"))
                .absolute(vis_x0, 0.0);
            if cw >= 26.0 {
                cell = cell.child(
                    control_text(*sym, if is_now { theme::text() } else { theme::dim() })
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(*sym),
                );
            } else if cw >= 18.0 {
                cell = cell.child(
                    meta_text(*sym, if is_now { theme::text() } else { theme::dim() })
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(*sym),
                );
            }
            chord_strip = chord_strip.child(cell);
        }
        chord_strip.child(
            el().key("arr-chord-playhead")
                .size(2.0, harmony_h)
                .fill(theme::playhead())
                .absolute(0.0, 0.0)
                .live_offset(&s.live.arr_playhead),
        )
    } else {
        // Compact readable readout when too zoomed out (< 34px/chord) for individual cells
        let cur_sec_name = s
            .active_section()
            .map(|sec| s.humanized_section_name(&sec.id))
            .unwrap_or_else(|| "Section".into());
        let now_chord = s.active_chord_label();
        let next_chord_bar = s.next_chord_with_bar();
        let left_readout = if now_chord == "—" {
            let mut r = row()
                .items_center()
                .gap(8.0)
                .child(heading_text(&cur_sec_name));
            if let Some((nx_sym, nx_bar)) = next_chord_bar {
                r = r
                    .child(meta_text("·", theme::faint()))
                    .child(meta_text("Next", theme::faint()))
                    .child(body_bold(format!("{nx_sym} (bar {nx_bar})"), theme::dim()));
            }
            r
        } else {
            row()
                .items_center()
                .gap(10.0)
                .child(heading_text(&cur_sec_name))
                .child(meta_text("Now", theme::faint()))
                .child(heading_text(&now_chord))
                .children(next_chord_bar.map(|(nx, _)| {
                    row()
                        .items_center()
                        .gap(6.0)
                        .child(meta_text("→ Next", theme::faint()))
                        .child(body_bold(nx, theme::dim()))
                }))
        };
        row()
            .key("arr-now-next-bar")
            .size(timeline_w, harmony_h)
            .px(12.0)
            .gap(12.0)
            .items_center()
            .justify_between()
            .radius(5.0)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
                handle_timeline_wheel(st, e, 0.0, timeline_w)
            })
            .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
                handle_timeline_magnify(st, e, 0.0)
            })
            .child(left_readout)
            .child(meta_text(
                format!("{key_lbl} · zoom in (+) for chord grid"),
                theme::faint(),
            ))
    };

    row()
        .size(content_w, harmony_h)
        .child(
            row()
                .size(lane_hdr_w, harmony_h)
                .px(8.0)
                .items_center()
                .child(meta_bold("Harmony", theme::dim())),
        )
        .child(harmony_body)
}

const LYRIC_H: f32 = 16.0;

struct LyricLabel<'a> {
    x: f32,
    y: f32,
    width: f32,
    text: &'a str,
    phrase: bool,
}

/// Pack from the visible onset, never shifting an offscreen label onto its neighbors.
/// When the syllables stop fitting, retain breath boundaries and the complete line on hover.
fn lyric_labels(
    vocal: &crate::vocals::DeskVocalTrack,
    geom: TimelineGeometry,
    height: f32,
) -> Vec<LyricLabel<'_>> {
    let rows = (((height - 4.0) / (LYRIC_H + 2.0)) as usize).clamp(1, 3);
    let mut labels = Vec::new();
    let mut ends = [-2.0; 3];
    let mut overflow = false;
    for syllable in &vocal.syllables {
        let x = geom.tick_to_x(syllable.at_tick);
        if !(0.0..geom.width).contains(&x) {
            continue;
        }
        let Some(row) = ends[..rows].iter().position(|end| x >= end + 2.0) else {
            overflow = true;
            if !vocal.phrases.is_empty() {
                break;
            }
            continue;
        };
        let width = (syllable.text.chars().count() as f32 * 7.0 + 10.0)
            .clamp(18.0, 124.0)
            .min(geom.width - x);
        ends[row] = x + width;
        labels.push(LyricLabel {
            x,
            width,
            y: 1.0 + row as f32 * (LYRIC_H + 2.0),
            text: &syllable.text,
            phrase: false,
        });
    }
    if vocal.phrases.is_empty() || (!overflow && !labels.is_empty()) {
        return labels;
    }
    labels.clear();
    // Stagger phrases in reading order. Each start limits the previous label in
    // its own row, so even a dense chorus can show several opening words.
    let mut previous = [None::<usize>; 3];
    for ph in &vocal.phrases {
        let x = geom.tick_to_x(ph.start_tick).max(0.0);
        if x >= geom.width || geom.tick_to_x(ph.end_tick) <= 0.0 {
            continue;
        }
        let row = labels.len() % rows;
        if let Some(i) = previous[row] {
            let prev = &mut labels[i];
            let space = x - prev.x - 2.0;
            if space < 2.0 {
                continue;
            }
            prev.width = prev.width.min(space);
        }
        previous[row] = Some(labels.len());
        labels.push(LyricLabel {
            x,
            width: (ph.sung_text.chars().count() as f32 * 7.0 + 10.0)
                .clamp(18.0, 240.0)
                .min(geom.width - x),
            y: 1.0 + row as f32 * (LYRIC_H + 2.0),
            text: &ph.sung_text,
            phrase: true,
        });
    }
    labels
}

/// Divide only unused space. A hand-sized track or folder retains its exact height.
fn lane_expansion(
    s: &DeskState,
    f: &ArrangementFrame,
    groups: &[crate::state::BusGroup],
    available: f32,
) -> f32 {
    if s.show_all_automation || !s.expanded_auto_owners.is_empty() {
        return 0.0;
    }
    let mut spare = available + 2.0;
    let mut flexible = 0;
    for group in groups {
        let folder = group.is_collapsible_folder();
        let collapsed = folder && s.collapsed_buses.contains(&group.bus_id);
        if folder {
            spare -= 2.0
                + if collapsed {
                    s.lane_height_for(&format!("bus:{}", group.bus_id), f.group_h)
                } else {
                    EXPANDED_FOLDER_H
                };
        }
        for &ti in &group.track_indices {
            if collapsed && ti != s.selection.track {
                continue;
            }
            let key = &s.document.topology.tracks[ti].track_id;
            spare -= 2.0 + s.lane_height_for(key, f.track_h);
            if !s.lane_heights.contains_key(key) && expands_lane(s, ti) {
                flexible += 1;
            }
        }
    }
    (spare.max(0.0) / flexible.max(1) as f32).floor()
}

fn expands_lane(s: &DeskState, ti: usize) -> bool {
    s.selection.track == ti || s.vocals.track_by_index(ti).is_some()
}

/// The scrollable lanes: bus folder groups, track lanes and their automation sub-lanes.
fn arrangement_lanes(s: &DeskState, f: &ArrangementFrame, groups: &[crate::state::BusGroup]) -> El {
    let ArrangementFrame {
        h,
        inner_pad,
        content_w,
        lane_hdr_w,
        timeline_w,
        header_h,
        sec_h,
        harmony_h,
        hscroll_h,
        hint_h,
        v_gaps,
        ..
    } = *f;

    let lanes_area_h =
        (h - header_h - sec_h - harmony_h - hscroll_h - hint_h - inner_pad * 2.0 - v_gaps)
            .max(80.0);
    let expansion = lane_expansion(s, f, groups, lanes_area_h);
    let mut lanes_col = col()
        .key("arr-lanes-col")
        .w(content_w)
        .gap(2.0)
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            handle_timeline_wheel(st, e, lane_hdr_w, timeline_w)
        })
        .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
            handle_timeline_magnify(st, e, lane_hdr_w)
        });

    let audibilities = s.track_audibilities();
    let any_solo = s.strips.iter().any(|st| st.solo);
    for group in groups {
        // Rules A & B: Only non-`master` buses with 2+ tracks form collapsible folder groups!
        // Single-track buses and direct-to-`master` tracks render directly at top level.
        let is_folder = group.is_collapsible_folder();
        let collapsed = is_folder && s.collapsed_buses.contains(&group.bus_id);
        if is_folder {
            lanes_col =
                folder_group_rows(lanes_col, s, f, group, collapsed, &audibilities, any_solo);
        }
        for &ti in &group.track_indices {
            if collapsed && ti != s.selection.track {
                continue;
            }
            let is_audible = audibilities.get(ti).copied().unwrap_or(true);
            let mut frame = *f;
            if expands_lane(s, ti) {
                frame.track_h += expansion;
            }
            lanes_col = track_lane_rows(lanes_col, s, &frame, group, is_folder, ti, is_audible);
        }
    }
    lanes_col = aux_automation_rows(lanes_col, s, f, groups);

    col()
        .key("arr-lanes-scroll")
        .size(content_w, lanes_area_h)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.0)
        .child(lanes_col)
}

/// A collapsible bus folder group's row (title, meter, mute/solo, automation pill, summary
/// lanes when collapsed) and its bus automation sub-lanes.
fn folder_group_rows(
    mut lanes_col: El,
    s: &DeskState,
    f: &ArrangementFrame,
    group: &crate::state::BusGroup,
    collapsed: bool,
    audibilities: &[bool],
    any_solo: bool,
) -> El {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        geom,
        lane_meter_w,
        group_h,
        ..
    } = *f;

    let group_color = theme::bus_hue(group.color_idx);
    let group_dim = theme::bus_hue_dim(group.color_idx);
    let grp_audible = group
        .track_indices
        .iter()
        .any(|&ti| audibilities.get(ti).copied().unwrap_or(true));
    let grp_dimmed = group.mute || (any_solo && !grp_audible);

    let bus_id_toggle = group.bus_id.clone();
    let bus_id_mute = group.bus_id.clone();
    let bus_id_solo = group.bus_id.clone();
    let group_label = format!("{} ({})", group.display_name, group.track_indices.len());
    let first_ti = group.track_indices.first().copied().unwrap_or(0);
    let bus_h_key = format!("bus:{}", group.bus_id);
    // Rule C: Expanded folder uses slim 28px header bar; collapsed uses full summary height!
    let row_h = if collapsed {
        s.lane_height_for(&bus_h_key, group_h)
    } else {
        EXPANDED_FOLDER_H
    };

    // Siblings: [expand/title button] [meter] [M] [S] — NO pressable inside pressable!
    let expand_select_btn = row()
        .key(format!("bus-grp-btn-{}", group.bus_id))
        .grow(1.0)
        .min_w(0.0)
        .h((row_h - 4.0).max(20.0))
        .px(6.0)
        .gap(6.0)
        .items_center()
        .radius(5.0)
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(if collapsed {
            format!(
                "Expand {} ({} tracks)",
                group.display_name,
                group.track_indices.len()
            )
        } else {
            format!("Collapse {}", group.display_name)
        })
        .on_press(move |st: &mut DeskState| st.toggle_bus_collapsed(&bus_id_toggle))
        .child(
            el().size(4.0, (row_h - 12.0).max(12.0))
                .radius(2.0)
                .fill(if grp_dimmed { group_dim } else { group_color }),
        )
        .child(control_text(
            if collapsed { "▸" } else { "▾" },
            theme::dim(),
        ))
        .child(
            body_bold(
                &group_label,
                if grp_dimmed {
                    theme::faint()
                } else {
                    theme::text()
                },
            )
            .min_w(0.0)
            .truncate()
            .help_when_truncated(&group_label),
        );

    let group_meter = if let Some(bi) = group.bus_strip_idx
        && let Some(tel_i) = s.strips.get(bi).and_then(|st| st.telemetry_index)
        && let (Some(bl), Some(br)) = (s.live.lane_l.get(tel_i), s.live.lane_r.get(tel_i))
    {
        col()
            .size(lane_meter_w, 10.0)
            .gap(2.0)
            .child(bl.horizontal_el(lane_meter_w, 4.0, theme::well()))
            .child(br.horizontal_el(lane_meter_w, 4.0, theme::well()))
    } else {
        el().size(lane_meter_w, 10.0)
    };

    let bus_auto_lanes = s.automation_lanes_for_group(group, collapsed);
    let bus_auto_owner = AutoOwner::Bus(group.bus_id.clone());
    let bus_auto_open = !bus_auto_lanes.is_empty() && s.is_owner_automation_open(&bus_auto_owner);
    let bus_auto_pill = (!bus_auto_lanes.is_empty()).then(|| {
        auto_badge_pill(
            format!("auto-pill-bus-{}", group.bus_id),
            bus_auto_lanes.len(),
            bus_auto_open,
            bus_auto_owner.clone(),
        )
    });

    let mut grp_header = el()
        .key(format!("bus-grp-hdr-{}", group.bus_id))
        .size(lane_hdr_w, row_h)
        .fill(if collapsed {
            theme::surface()
        } else {
            theme::panel()
        })
        .border(1.0, theme::line())
        .radius(5.0)
        .child(
            row()
                .size(lane_hdr_w, row_h)
                .px(6.0)
                .gap(4.0)
                .items_center()
                .justify_between()
                .child(expand_select_btn)
                .children(bus_auto_pill)
                .child(
                    row()
                        .items_center()
                        .gap(4.0)
                        .child(group_meter)
                        .child(
                            ms_toggle(
                                format!("grp-M-{}", group.bus_id),
                                true,
                                group.mute,
                                &group.display_name,
                            )
                            .on_press(move |st: &mut DeskState| {
                                st.toggle_bus_group_mute(&bus_id_mute)
                            }),
                        )
                        .child(
                            ms_toggle(
                                format!("grp-S-{}", group.bus_id),
                                false,
                                group.solo,
                                &group.display_name,
                            )
                            .on_press(move |st: &mut DeskState| {
                                st.toggle_bus_group_solo(&bus_id_solo)
                            }),
                        ),
                ),
        );

    // Invisible hover-only bottom-edge resize handle on collapsed bus group rows
    if collapsed {
        grp_header = grp_header.child(lane_bottom_resize_handle(
            format!("bus-resize-{}", group.bus_id),
            bus_h_key,
            lane_hdr_w,
            row_h,
        ));
    }

    let grp_body = if collapsed {
        let grp_is_drum = s.is_drum_bus_group(group);
        lane_timeline_body(
            s,
            format!("grp-body-{}", group.bus_id),
            &group.track_indices,
            first_ti,
            geom,
            row_h,
            group_color,
            group_dim,
            grp_dimmed,
            false,
            true,
            grp_is_drum,
        )
    } else {
        expanded_folder_divider_body(
            s,
            format!("grp-div-{}", group.bus_id),
            &group.track_indices,
            geom,
            row_h,
            group_color,
            group_dim,
            grp_dimmed,
        )
    };

    lanes_col = lanes_col.child(
        row()
            .key(format!("bus-grp-row-{}", group.bus_id))
            .size(content_w, row_h)
            .child(grp_header)
            .child(grp_body),
    );

    if bus_auto_open {
        for (ai, lane) in bus_auto_lanes.iter().enumerate() {
            let owner_prefix = match &lane.owner {
                AutoOwner::Track(tid) if collapsed => Some(tid.as_str()),
                _ => None,
            };
            lanes_col = lanes_col.child(automation_sublane_row(
                s,
                format!("auto-bus-{}-{ai}", group.bus_id),
                lane,
                owner_prefix,
                content_w,
                lane_hdr_w,
                geom,
                group_color,
                10.0,
            ));
        }
    }
    lanes_col
}

/// One track lane (header, timeline body) and its automation sub-lanes.
fn track_lane_rows(
    mut lanes_col: El,
    s: &DeskState,
    f: &ArrangementFrame,
    group: &crate::state::BusGroup,
    is_folder: bool,
    ti: usize,
    is_audible: bool,
) -> El {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        geom,
        lane_meter_w,
        track_h,
        ..
    } = *f;

    let group_color = theme::bus_hue(group.color_idx);
    let group_dim = theme::bus_hue_dim(group.color_idx);
    let Some(tr) = s.document.topology.tracks.get(ti) else {
        return lanes_col;
    };

    let selected = s.selection.track == ti;
    // Strips list the tracks first, in topology order.
    let strip_muted = s.strips.get(ti).is_some_and(|strip| strip.mute);
    let score_muted = s.is_track_score_muted(ti);
    let dimmed = !is_audible || strip_muted || score_muted;
    let frozen = s.freeze_status_for(&tr.track_id) == FreezeStatus::Frozen;
    let track_col = if is_folder {
        group_color
    } else {
        theme::track(ti)
    };
    let track_dim = if is_folder {
        group_dim
    } else {
        theme::track_dim(ti)
    };
    let indent = if is_folder { 8.0 } else { 0.0 };
    let this_h = s.lane_height_for(&tr.track_id, track_h);
    let two_row = this_h >= 40.0;
    let track_tip = if !is_audible && !strip_muted {
        format!(
            "{} (silenced by bus mute or another track's solo · double-click to open in Sketch)",
            tr.track_id
        )
    } else if !is_folder && tr.output_bus != "master" {
        format!(
            "Select {} (bus: {} · double-click to open in Sketch)",
            tr.track_id, group.display_name
        )
    } else {
        format!("Select {} (double-click to open in Sketch)", tr.track_id)
    };

    // Include single-track bus automation on the track row itself so no bus curves are hidden!
    let mut tr_auto_lanes = s.automation_lanes_for_track(&tr.track_id);
    if !is_folder && tr.output_bus != "master" {
        tr_auto_lanes.extend(s.automation_lanes_for_bus(&tr.output_bus));
    }
    let tr_auto_owner = AutoOwner::Track(tr.track_id.clone());
    let tr_auto_open = !tr_auto_lanes.is_empty() && s.is_owner_automation_open(&tr_auto_owner);
    let tr_auto_pill = (!tr_auto_lanes.is_empty()).then(|| {
        auto_badge_pill(
            format!("auto-pill-trk-{ti}"),
            tr_auto_lanes.len(),
            tr_auto_open,
            tr_auto_owner.clone(),
        )
    });

    // Row 1: [name select button (guaranteed >= 96px at 1280px)] [score mute 24x24] [M] [S]
    // Zero nested pressables!
    let name_btn =
        crate::widgets::name_button(row(), format!("Select {}", tr.track_id), move |st| {
            st.select_track(ti)
        })
        .key(format!("lane-sel-{ti}"))
        .grow(1.0)
        .min_w(0.0)
        .h(24.0)
        .pl(4.0 + indent)
        .pr(2.0)
        .gap(5.0)
        .items_center()
        .radius(5.0)
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(track_tip)
        .on_double_press(move |st: &mut DeskState| {
            st.select_track(ti);
            st.open_sketch_on_selection();
        })
        .child(
            el().key(format!("lane-bar-{ti}"))
                .size(3.5, 16.0)
                .radius(2.0)
                .fill(if dimmed { track_dim } else { track_col }),
        )
        .child(
            body_bold(
                s.strips
                    .get(ti)
                    .map_or(&tr.track_id, |strip| &strip.short_name),
                if dimmed {
                    theme::faint()
                } else if selected {
                    theme::text()
                } else {
                    theme::dim()
                },
            )
            .key(format!("lane-name-{ti}"))
            .min_w(0.0)
            .truncate()
            .help_when_truncated(&tr.track_id),
        );

    let meter_gap = if two_row { 2.0 } else { 1.0 };
    let meter_h = 8.0 + meter_gap;
    let stereo_meter = if let (Some(bl), Some(br)) = (s.live.lane_l.get(ti), s.live.lane_r.get(ti))
    {
        col()
            .size(lane_meter_w, meter_h)
            .gap(meter_gap)
            .child(bl.horizontal_el(lane_meter_w, 4.0, theme::well()))
            .child(br.horizontal_el(lane_meter_w, 4.0, theme::well()))
    } else {
        el().size(lane_meter_w, meter_h)
    };

    let score_mute_btn = el()
        .key(format!("lane-score-mute-{ti}"))
        .size(24.0, 24.0)
        .center()
        .radius(4.0)
        .fill(if score_muted {
            theme::warn_fill()
        } else {
            theme::bg()
        })
        .border(
            1.0,
            if score_muted {
                theme::warn()
            } else {
                theme::line()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .hover_alone()
        .cursor(Cursor::Default)
        .help(if score_muted {
            format!(
                "Written score muted on {} (instrument & FX live for noodling) — click to restore",
                tr.track_id
            )
        } else {
            format!(
                "Mute {}'s written score while keeping its instrument & FX live for noodling",
                tr.track_id
            )
        })
        .on_press(move |st: &mut DeskState| st.toggle_score_mute(ti))
        .child(meta_bold(
            if score_muted { "×" } else { "♪" },
            if score_muted {
                theme::warn()
            } else {
                theme::faint()
            },
        ));

    let vocal_pill = s.vocals.track_by_index(ti).map(|vt| {
        let missing = vt.missing_count();
        let needs_synth = missing > 0 || s.vocal_progress.is_some();
        let badge_fg = if needs_synth {
            theme::warn()
        } else {
            track_col
        };
        let badge_bg = if needs_synth {
            theme::warn_fill()
        } else {
            theme::well()
        };
        let tip = if let Some(progress) = &s.vocal_progress {
            progress.detail()
        } else if missing > 0 {
            format!(
                "Vocal · {} ({}, {}) — {}\nClick to synthesize uncached phrases",
                vt.voice,
                vt.mode,
                vt.backend_label,
                vt.status_summary()
            )
        } else {
            format!(
                "Vocal · {} ({}, {}) — {}\nClick to open vocal phrases in Inspector",
                vt.voice,
                vt.mode,
                vt.backend_label,
                vt.status_summary()
            )
        };
        el().key(format!("lane-vocal-badge-{ti}"))
            .h(18.0)
            .px(5.0)
            .center()
            .radius(4.0)
            .fill(badge_bg)
            .border(
                1.0,
                if needs_synth {
                    theme::warn()
                } else {
                    theme::line()
                },
            )
            .hover(theme::hover())
            .press(theme::press())
            .hover_alone()
            .cursor(Cursor::Default)
            .help(tip)
            .on_press(move |st: &mut DeskState| {
                if missing > 0 {
                    st.synthesize_vocals(false);
                } else {
                    st.select_track(ti);
                    st.shell.rail = Some(crate::state::Rail::Inspector);
                }
            })
            .child(meta_bold(if missing > 0 { "♪!" } else { "♪" }, badge_fg))
    });

    let top_controls = row()
        .items_center()
        .gap(3.0)
        .child(score_mute_btn)
        .child(
            ms_toggle(format!("lane-M-{ti}"), true, strip_muted, &tr.track_id)
                .on_press(move |st: &mut DeskState| st.toggle_mute(ti)),
        )
        .child(
            ms_toggle(format!("lane-S-{ti}"), false, tr.solo, &tr.track_id)
                .on_press(move |st: &mut DeskState| st.toggle_solo(ti)),
        );

    let top_row = row()
        .w((lane_hdr_w - 10.0).max(80.0))
        .h(24.0)
        .gap(4.0)
        .items_center()
        .justify_between()
        .child(name_btn)
        .child(top_controls);

    let sub_strip = if two_row {
        let badges = row()
            .items_center()
            .gap(4.0)
            .min_w(0.0)
            .children(frozen.then(|| tag("Frozen", theme::frozen_fill(), theme::frozen())))
            .children(vocal_pill)
            .children(tr_auto_pill);
        row()
            .w((lane_hdr_w - 10.0).max(80.0))
            .h((this_h - 28.0).clamp(12.0, 20.0))
            .pl(4.0 + indent)
            .gap(4.0)
            .items_center()
            .justify_between()
            .child(badges)
            .child(stereo_meter)
    } else {
        row()
            .w((lane_hdr_w - 10.0).max(80.0))
            .h(meter_h)
            .pl(4.0 + indent)
            .items_center()
            .justify_end()
            .child(stereo_meter)
    };

    let lane_header = el()
        .key(format!("lane-hdr-{ti}"))
        .size(lane_hdr_w, this_h)
        .fill(if selected {
            theme::focus_card()
        } else {
            theme::panel()
        })
        .border(
            1.0,
            if selected {
                theme::accent()
            } else {
                theme::line()
            },
        )
        .radius(5.0)
        .clip_rounded(5.0)
        .child(
            col()
                .size(lane_hdr_w, this_h)
                .px(5.0)
                .py(if two_row { 3.0 } else { 1.0 })
                .justify_between()
                .child(top_row)
                .child(sub_strip),
        )
        .child(lane_bottom_resize_handle(
            format!("lane-resize-{ti}"),
            tr.track_id.clone(),
            lane_hdr_w,
            this_h,
        ));

    let lane_is_drum = s.is_drum_track(ti);
    let lane_body = lane_timeline_body(
        s,
        format!("lane-body-{ti}"),
        &[ti],
        ti,
        geom,
        this_h,
        track_col,
        track_dim,
        dimmed,
        selected,
        false,
        lane_is_drum,
    );

    lanes_col = lanes_col.child(
        row()
            .key(format!("lane-row-{ti}"))
            .size(content_w, this_h)
            .child(lane_header)
            .child(lane_body),
    );

    if tr_auto_open {
        for (ai, lane) in tr_auto_lanes.iter().enumerate() {
            lanes_col = lanes_col.child(automation_sublane_row(
                s,
                format!("auto-trk-{ti}-{ai}"),
                lane,
                None,
                content_w,
                lane_hdr_w,
                geom,
                track_col,
                indent + 10.0,
            ));
        }
    }
    lanes_col
}

/// Automation of aux and master buses that no group shows, when global `Auto` is on.
fn aux_automation_rows(
    mut lanes_col: El,
    s: &DeskState,
    f: &ArrangementFrame,
    groups: &[crate::state::BusGroup],
) -> El {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        geom,
        ..
    } = *f;

    if s.show_all_automation {
        let shown_buses: std::collections::BTreeSet<&str> = groups
            .iter()
            .filter(|g| g.bus_id != "master")
            .map(|g| g.bus_id.as_str())
            .collect();
        for (bi, bus) in s.document.topology.buses.iter().enumerate() {
            if shown_buses.contains(bus.bus_id.as_str()) {
                continue;
            }
            let bus_lanes = s.automation_lanes_for_bus(&bus.bus_id);
            for (ai, lane) in bus_lanes.iter().enumerate() {
                lanes_col = lanes_col.child(automation_sublane_row(
                    s,
                    format!("auto-aux-{bi}-{ai}"),
                    lane,
                    Some(bus.bus_id.as_str()),
                    content_w,
                    lane_hdr_w,
                    geom,
                    theme::accent(),
                    8.0,
                ));
            }
        }
    }
    lanes_col
}

/// Horizontal scrollbar when zoomed in (dragging it pauses Follow during playback).
fn arrangement_hscroll(s: &DeskState, f: &ArrangementFrame) -> Option<El> {
    let ArrangementFrame {
        content_w,
        lane_hdr_w,
        timeline_w,
        geom,
        show_hscroll,
        hscroll_h,
        ..
    } = *f;

    show_hscroll.then(|| {
        let total_b = geom.total_beats.max(1.0);
        let vis_b = geom.visible_beats().min(total_b);
        let thumb_w = ((vis_b / total_b) as f32 * timeline_w)
            .clamp(28.0_f32.min(timeline_w.max(0.0)), timeline_w.max(0.0));
        let max_scroll = geom.max_scroll_beat().max(1e-6);
        let max_thumb_x = (timeline_w - thumb_w).max(0.0);
        let thumb_x =
            ((geom.scroll_beat / max_scroll) as f32 * max_thumb_x).clamp(0.0, max_thumb_x);
        let init_scroll_beat = geom.scroll_beat;

        let track = el()
            .key("arr-hscroll-track")
            .size(timeline_w, hscroll_h)
            .radius(5.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .clip_rounded(5.0)
            .cursor(Cursor::Default)
            .help("Drag to scroll horizontally (pauses Follow during playback)")
            .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| {
                let g = st.timeline_geometry_for(0.0, timeline_w);
                if g.is_fit() {
                    return;
                }
                let max_sb = g.max_scroll_beat().max(1e-6);
                let tw = ((g.visible_beats() / g.total_beats.max(1.0)) as f32 * timeline_w)
                    .clamp(28.0_f32.min(timeline_w.max(0.0)), timeline_w.max(0.0));
                let avail_px = (timeline_w - tw).max(1.0);
                match d.phase {
                    Phase::Down => {
                        let cur_thumb_x = ((g.scroll_beat / max_sb) as f32) * avail_px;
                        if d.x >= cur_thumb_x && d.x <= cur_thumb_x + tw {
                            // Dragging existing thumb relatively
                            d.data = init_scroll_beat as f32;
                        } else {
                            // Clicked track outside thumb -> center viewport on clicked beat
                            let target_beat = ((d.x / timeline_w.max(1.0)) as f64) * g.total_beats
                                - g.visible_beats() * 0.5;
                            let clamped = target_beat.clamp(0.0, max_sb);
                            d.data = clamped as f32;
                            st.set_arrangement_scroll_beat(clamped, true);
                        }
                    }
                    Phase::Move => {
                        let delta_beats = (d.dx / avail_px) as f64 * max_sb;
                        st.set_arrangement_scroll_beat(d.data as f64 + delta_beats, true);
                    }
                    Phase::Up => {}
                }
            })
            .child(
                el().key("arr-hscroll-thumb")
                    .size(thumb_w, hscroll_h - 4.0)
                    .radius(4.0)
                    .fill(theme::raised())
                    .border(1.0, theme::line_strong())
                    .hover(theme::hover())
                    .absolute(thumb_x, 2.0),
            )
            .child(
                el().key("arr-hscroll-ph")
                    .size(2.0, hscroll_h)
                    .fill(theme::playhead())
                    .absolute(0.0, 0.0)
                    .live_offset(&s.live.overview_playhead),
            );

        row()
            .key("arr-hscroll-row")
            .size(content_w, hscroll_h)
            .items_center()
            .child(el().size(lane_hdr_w, hscroll_h))
            .child(track)
    })
}

/// The listen-mode quick tip line.
fn arrangement_hint_line(f: &ArrangementFrame) -> El {
    let ArrangementFrame {
        compact,
        content_w,
        hint_h,
        ..
    } = *f;

    let hint_msg = if compact {
        "Space Play · F Follow · L Loop · Drag lane to select · Double-click to Sketch · ? Shortcuts"
    } else {
        "Space Play · F Follow · L Loop · Click lane to seek · Drag to select bars · Double-click to Sketch · ? All shortcuts"
    };
    row()
        .key("arr-hint-line")
        .size(content_w, hint_h)
        .px(6.0)
        .items_center()
        .justify_between()
        .child(meta_text(hint_msg, theme::faint()).truncate())
        .child(
            link("arr-dismiss-hint", "Hide hints", "Hide this quick tip bar")
                .on_press(|st: &mut DeskState| st.shell.show_key_hints = false),
        )
}

#[allow(clippy::too_many_arguments)]
fn lane_timeline_body(
    s: &DeskState,
    key: String,
    track_indices: &[usize],
    primary_ti: usize,
    geom: TimelineGeometry,
    lane_h: f32,
    color: Color,
    dim_color: Color,
    muted: bool,
    selected: bool,
    is_group: bool,
    is_drum: bool,
) -> El {
    let timeline_w = geom.width;
    let mut lane_body = el()
        .key(key)
        .size(timeline_w, lane_h)
        .fill(if is_group {
            theme::bg()
        } else if primary_ti.is_multiple_of(2) {
            theme::well()
        } else {
            theme::bg()
        })
        .border(1.0, theme::line())
        .radius(4.0)
        .clip_rounded(4.0)
        .cursor(Cursor::Default)
        .on_double_press(move |st: &mut DeskState| {
            st.select_track(primary_ti);
            st.open_sketch_on_selection();
        })
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let g = st.timeline_geometry_for(0.0, timeline_w);
            match d.phase {
                Phase::Down => {
                    let t = g.x_to_tick(d.x);
                    if !is_group && (tx.mods().ctrl || tx.mods().cmd) {
                        st.jump_to_tone(primary_ti, t, false, tx);
                        return;
                    }
                    st.select_track(primary_ti);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    // Drag on lane SELECTS bars (does NOT silently arm Loop!)
                    if (d.x - d.start_x).abs() > 8.0 {
                        let raw0 = g.x_to_tick(d.start_x);
                        let raw1 = g.x_to_tick(d.x);
                        let snap = |t: ScoreTick| {
                            if tx.mods().alt {
                                t
                            } else {
                                st.document.bars.nearest_boundary(t)
                            }
                        };
                        let (a, b) = (snap(raw0), snap(raw1));
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        if hi > lo {
                            st.set_bar_selection(Some(TickSpan { start: lo, end: hi }));
                        }
                    }
                }
                Phase::Up => {}
            }
        });

    // Selection overlay (blue tint, separate from amber Loop!)
    if let Some(span) = s.selection.bars {
        let sx0 = geom.tick_to_x(span.start);
        let sx1 = geom.tick_to_x(span.end);
        if sx1 > 0.0 && sx0 < timeline_w {
            lane_body = lane_body.child(
                el().size((sx1 - sx0).max(2.0), lane_h)
                    .fill(theme::accent_fill())
                    .opacity(0.28)
                    .absolute(sx0, 0.0),
            );
        }
    }

    // Active Loop span tint (amber top rail when looping is ON)
    if let Some(span) = s.transport.loop_span
        && s.transport.looping
    {
        let lx0 = geom.tick_to_x(span.start);
        let lx1 = geom.tick_to_x(span.end);
        if lx1 > 0.0 && lx0 < timeline_w {
            lane_body = lane_body.child(
                el().size((lx1 - lx0).max(2.0), 3.0)
                    .fill(theme::playhead())
                    .absolute(lx0, 0.0),
            );
        }
    }

    // Sketch bracket on the selected track when Sketch dock is open
    if selected && s.shell.dock == Some(Dock::Sketch) {
        let sx0 = geom.tick_to_x(s.sketch.span.start);
        let sx1 = geom.tick_to_x(s.sketch.span.end);
        if sx1 > 0.0 && sx0 < timeline_w {
            lane_body = lane_body.child(
                el().size((sx1 - sx0).max(4.0), lane_h)
                    .fill(theme::wash(0.06))
                    .border(1.5, theme::accent())
                    .absolute(sx0, 0.0),
            );
        }
    }

    for entry in s.document.bars.entries() {
        let x = geom.tick_to_x(entry.bar.start);
        if x > timeline_w {
            break;
        }
        let first = entry.section_bar == 1;
        let width = geom.tick_to_x(entry.bar.end) - x;
        if x >= 0.0 && (first || width >= 24.0) {
            lane_body = lane_body.child(
                el().size(1.0, lane_h)
                    .fill(if first {
                        theme::line_strong()
                    } else {
                        theme::wash(0.05)
                    })
                    .absolute(x, 0.0),
            );
        }
    }

    if is_drum {
        // Crisp GPU-vector drum hit markers stratified into High (Hats/Cymbals),
        // Mid (Snare/Clap/Tom), and Low (Kick/Sub) rows with velocity-scaled diamonds
        // and sharp attack transient stems.
        let shape = build_drum_lane_shape(s, track_indices, geom, lane_h, muted);
        lane_body = lane_body.child(canvas(shape).size(timeline_w, lane_h).absolute(0.0, 0.0));
    } else {
        // Pitched / melodic lanes: zero-truncation GPU vector bars with crisp proportions
        // (`note_h = (lane_h * 0.10).clamp(2.2, 4.5)`) and pixel-bucket coalescing above 500 notes
        // so 100% of bars across all child tracks ALWAYS render truthfully!
        let shape =
            build_melodic_lane_shape(s, track_indices, geom, lane_h, color, dim_color, muted);
        lane_body = lane_body.child(canvas(shape).size(timeline_w, lane_h).absolute(0.0, 0.0));

        // Vocal track overlays (v1 parity):
        // 1) 2px amber bottom-edge warning strip on uncached phrases
        // 2) Syllables at reading zoom, phrase starts in an overview
        if !is_group
            && lane_h >= 24.0
            && let Some(vt) = s.vocals.track_by_index(primary_ti)
        {
            for (pi, ph) in vt.phrases.iter().enumerate() {
                if !vt.has_external_backend || ph.cached {
                    continue;
                }
                let px0 = geom.tick_to_x(ph.start_tick);
                let px1 = geom.tick_to_x(ph.end_tick);
                if px1 <= 0.0 || px0 >= timeline_w {
                    continue;
                }
                let x0 = px0.clamp(0.0, timeline_w);
                let x1 = px1.clamp(x0, timeline_w);
                let bw = (x1 - x0).max(3.0).min((timeline_w - x0).max(0.0));
                if bw > 0.5 {
                    lane_body = lane_body.child(
                        el().key(format!("voc-uncached-{primary_ti}-{pi}"))
                            .size(bw, 2.0)
                            .fill(theme::warn())
                            .help("Not synthesized yet — click ♪ to synthesize")
                            .absolute(x0, (lane_h - 3.0).max(0.0)),
                    );
                }
            }

            for (index, label) in lyric_labels(vt, geom, lane_h).into_iter().enumerate() {
                let kind = if label.phrase { "phrase" } else { "syllable" };
                let mut pill = el()
                    .key(format!("voc-{kind}-{primary_ti}-{index}"))
                    .size(label.width, LYRIC_H)
                    .clip_rounded(3.0)
                    .help(label.text.to_owned())
                    .absolute(label.x, label.y);
                if label.width < 16.0 {
                    pill = pill.w(label.width.min(2.0)).fill(color);
                } else {
                    pill = pill
                        .px(3.0)
                        .center()
                        .fill(theme::shade(0.74))
                        .border(0.5, color.alpha(if muted { 0.20 } else { 0.42 }))
                        .child(
                            meta_bold(label.text, if muted { theme::dim() } else { theme::text() })
                                .min_w(0.0)
                                .truncate(),
                        );
                }
                lane_body = lane_body.child(pill);
            }
        }
    }

    // Review note pins on this lane
    for note in &s.notes {
        if let Some(sp) = note.span
            && note.part_id.as_deref().is_some_and(|p| {
                track_indices.iter().any(|&ti| {
                    s.document
                        .topology
                        .tracks
                        .get(ti)
                        .is_some_and(|t| t.part_id.as_deref() == Some(p) || t.track_id == p)
                })
            })
        {
            let px = geom.tick_to_x(sp.start);
            if px >= 0.0 && px <= timeline_w {
                lane_body = lane_body.child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(theme::cta())
                        .help(format!("Note: {}", note.body))
                        .absolute(px.clamp(0.0, (timeline_w - 6.0).max(0.0)), 3.0),
                );
            }
        }
    }

    // Draggable left & right edge handles on the blue Sketch bracket (stretch/shrink to any arbitrary bars!)
    if selected && s.shell.dock == Some(Dock::Sketch) {
        let sx0 = geom.tick_to_x(s.sketch.span.start);
        let sx1 = geom.tick_to_x(s.sketch.span.end);
        if sx1 > 0.0 && sx0 < timeline_w {
            let init_start = s.sketch.span.start.0;
            let init_end = s.sketch.span.end.0;
            if sx0 >= -4.0 && sx0 <= timeline_w + 4.0 {
                lane_body = lane_body.child(
                    el().key(format!("sketch-bracket-left-{primary_ti}"))
                        .size(8.0, lane_h)
                        .fill(theme::accent().alpha(0.35))
                        .hover(theme::accent().alpha(0.75))
                        .hover_alone()
                        .cursor(Cursor::ResizeColumn)
                        .help("Drag edge to adjust Sketch start bar")
                        .absolute((sx0 - 3.0).clamp(0.0, (timeline_w - 8.0).max(0.0)), 0.0)
                        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                            let g = st.timeline_geometry_for(0.0, timeline_w);
                            match d.phase {
                                Phase::Down => st.drag_origin_tick = Some(init_start),
                                Phase::Move | Phase::Up if !d.cancelled() => {
                                    let dx_ticks = ((d.dx as f64 / g.px_per_beat.max(1e-6))
                                        * CANONICAL_PPQ as f64)
                                        .round()
                                        as i64;
                                    let origin = if d.phase == Phase::Up {
                                        st.drag_origin_tick.take().unwrap_or(init_start)
                                    } else {
                                        st.drag_origin_tick.unwrap_or(init_start)
                                    };
                                    let cur_start = st.sketch.span.start.0;
                                    let cur_end = st.sketch.span.end.0;
                                    let min_len = if tx.mods().alt { CANONICAL_PPQ } else { 1 };
                                    let raw = clamp_span_left_drag(
                                        origin, dx_ticks, cur_start, cur_end, min_len,
                                    );
                                    let snapped = if tx.mods().alt {
                                        ScoreTick(raw)
                                    } else {
                                        st.document.bars.nearest_boundary(ScoreTick(raw))
                                    };
                                    if snapped.0 < cur_end {
                                        st.sketch_set_span_from_bracket(TickSpan {
                                            start: snapped,
                                            end: ScoreTick(cur_end),
                                        });
                                    }
                                }
                                Phase::Up => {
                                    st.drag_origin_tick = None;
                                }
                                _ => {}
                            }
                        }),
                );
            }
            if sx1 >= -4.0 && sx1 <= timeline_w + 4.0 {
                lane_body = lane_body.child(
                    el().key(format!("sketch-bracket-right-{primary_ti}"))
                        .size(8.0, lane_h)
                        .fill(theme::accent().alpha(0.35))
                        .hover(theme::accent().alpha(0.75))
                        .hover_alone()
                        .cursor(Cursor::ResizeColumn)
                        .help("Drag edge to adjust Sketch end bar")
                        .absolute((sx1 - 5.0).clamp(0.0, (timeline_w - 8.0).max(0.0)), 0.0)
                        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                            let g = st.timeline_geometry_for(0.0, timeline_w);
                            match d.phase {
                                Phase::Down => st.drag_origin_tick = Some(init_end),
                                Phase::Move | Phase::Up if !d.cancelled() => {
                                    let dx_ticks = ((d.dx as f64 / g.px_per_beat.max(1e-6))
                                        * CANONICAL_PPQ as f64)
                                        .round()
                                        as i64;
                                    let origin = if d.phase == Phase::Up {
                                        st.drag_origin_tick.take().unwrap_or(init_end)
                                    } else {
                                        st.drag_origin_tick.unwrap_or(init_end)
                                    };
                                    let cur_start = st.sketch.span.start.0;
                                    let cur_end = st.sketch.span.end.0;
                                    let total_t = st.total_ticks().0.max(0);
                                    let min_len = if tx.mods().alt { CANONICAL_PPQ } else { 1 };
                                    let raw = clamp_span_right_drag(
                                        origin, dx_ticks, cur_start, cur_end, total_t, min_len,
                                    );
                                    let snapped = if tx.mods().alt {
                                        ScoreTick(raw)
                                    } else {
                                        st.document.bars.nearest_boundary(ScoreTick(raw))
                                    };
                                    if snapped.0 > cur_start {
                                        st.sketch_set_span_from_bracket(TickSpan {
                                            start: ScoreTick(cur_start),
                                            end: snapped,
                                        });
                                    }
                                }
                                Phase::Up => {
                                    st.drag_origin_tick = None;
                                }
                                _ => {}
                            }
                        }),
                );
            }
        }
    }

    // Live 60fps playhead
    lane_body.child(
        el().size(2.0, lane_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.arr_playhead),
    )
}

/// Invisible hover-only `6px` bottom-edge resize handle on individual track / collapsed-bus headers.
/// Drag vertically (`28..=180px`) to resize just that lane; double-click to reset to global height.
fn lane_bottom_resize_handle(key: String, lane_key: String, w: f32, cur_h: f32) -> El {
    let key_drag = lane_key.clone();
    let key_dbl = lane_key;
    el().key(key)
        .size(w, 6.0)
        .fill(theme::shade(0.0))
        .hover(theme::accent().alpha(0.55))
        .hover_alone()
        .cursor(Cursor::ResizeRow)
        .help("Drag edge to resize this lane · double-click to reset")
        .absolute(0.0, (cur_h - 6.0).max(0.0))
        .on_double_press(move |st: &mut DeskState| st.reset_lane_height(&key_dbl))
        .on_drag(
            move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                Phase::Down => d.data = cur_h,
                Phase::Move => {
                    let next_h = (d.data + d.dy).clamp(28.0, 180.0);
                    st.set_lane_height(key_drag.clone(), next_h);
                }
                Phase::Up if d.cancelled() => {
                    st.set_lane_height(key_drag.clone(), d.data);
                }
                Phase::Up => {}
            },
        )
}

/// Slim `28px` timeline divider bar for an EXPANDED multi-track bus folder:
/// shows a quiet thin activity ribbon across bars rather than duplicating child lanes.
#[allow(clippy::too_many_arguments)]
fn expanded_folder_divider_body(
    s: &DeskState,
    key: String,
    track_indices: &[usize],
    geom: TimelineGeometry,
    row_h: f32,
    color: Color,
    dim_color: Color,
    muted: bool,
) -> El {
    let timeline_w = geom.width;
    let mut div = el()
        .key(key)
        .size(timeline_w, row_h)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .radius(4.0)
        .clip_rounded(4.0);

    // Selection tint
    if let Some(span) = s.selection.bars {
        let sx0 = geom.tick_to_x(span.start);
        let sx1 = geom.tick_to_x(span.end);
        if sx1 > 0.0 && sx0 < timeline_w {
            div = div.child(
                el().size((sx1 - sx0).max(2.0), row_h)
                    .fill(theme::accent_fill())
                    .opacity(0.18)
                    .absolute(sx0, 0.0),
            );
        }
    }

    // Active loop indicator rail
    if let Some(span) = s.transport.loop_span
        && s.transport.looping
    {
        let lx0 = geom.tick_to_x(span.start);
        let lx1 = geom.tick_to_x(span.end);
        if lx1 > 0.0 && lx0 < timeline_w {
            div = div.child(
                el().size((lx1 - lx0).max(2.0), 2.0)
                    .fill(theme::playhead())
                    .absolute(lx0, 0.0),
            );
        }
    }

    // Section rules
    for sec in &s.document.topology.spine.sections {
        let x = geom.tick_to_x(sec.span.start);
        if x >= 0.0 && x <= timeline_w {
            div = div.child(
                el().size(1.0, row_h)
                    .fill(theme::line_strong())
                    .absolute(x, 0.0),
            );
        }
    }

    // Quiet thin activity ribbon coalesced into 4px bins across child tracks
    let shape = build_folder_activity_ribbon_shape(
        s.timeline_clips_for_tracks(track_indices),
        geom,
        row_h,
        if muted { dim_color } else { color },
        muted,
    );
    div = div.child(canvas(shape).size(timeline_w, row_h).absolute(0.0, 0.0));

    // Live 60fps playhead
    div.child(
        el().size(2.0, row_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.arr_playhead),
    )
}

fn build_folder_activity_ribbon_shape<'a>(
    clips: impl Iterator<Item = &'a crate::state::TimelineClip>,
    geom: TimelineGeometry,
    row_h: f32,
    color: Color,
    muted: bool,
) -> Shape {
    let timeline_w = geom.width.max(1.0);
    let bin_px = 4.0_f32;
    let num_bins = ((timeline_w / bin_px).ceil() as usize).clamp(1, 1000);
    let mut active = vec![false; num_bins];
    for clip in clips {
        let cx0 = geom.tick_to_x(clip.start);
        let cx1 = geom.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0));
        if cx1 < 0.0 || cx0 > timeline_w {
            continue;
        }
        let b0 = ((cx0.max(0.0) / bin_px).floor() as usize).min(num_bins - 1);
        let b1 = (((cx1.min(timeline_w) - 0.01).max(cx0.max(0.0)) / bin_px).floor() as usize)
            .min(num_bins - 1);
        for slot in &mut active[b0..=b1] {
            *slot = true;
        }
    }
    let ribbon_h = 3.0_f32;
    let y0 = ((row_h - ribbon_h) * 0.5).round();
    let fill_col = color.alpha(if muted { 0.16 } else { 0.34 });
    let mut shape = Shape::new();
    let mut b = 0usize;
    while b < num_bins {
        if !active[b] {
            b += 1;
            continue;
        }
        let start_b = b;
        while b < num_bins && active[b] {
            b += 1;
        }
        let x0 = start_b as f32 * bin_px;
        let x1 = (b as f32 * bin_px).min(timeline_w).max(x0 + 2.0);
        shape = shape.fill(
            vec![[x0, y0], [x1, y0], [x1, y0 + ribbon_h], [x0, y0 + ribbon_h]],
            fill_col,
        );
    }
    shape
}

/// Build a single GPU-antialiased vector `Shape` representing stratified drum hits
/// (`High` = Hats/Cymbals top row, `Mid` = Snare/Clap/Tom center row, `Low` = Kick/Sub bottom row).
fn build_drum_lane_shape(
    s: &DeskState,
    track_indices: &[usize],
    geom: TimelineGeometry,
    lane_h: f32,
    muted: bool,
) -> Shape {
    let timeline_w = geom.width;
    let y_high = (lane_h * 0.23).round();
    let y_mid = (lane_h * 0.51).round();
    let y_low = (lane_h * 0.79).round();

    let mut shape = Shape::new();
    let guide_col = theme::wash(0.055);
    for &gy in &[y_high, y_mid, y_low] {
        shape = shape.line([0.0, gy], [timeline_w, gy], 1.0, LineCap::Butt, guide_col);
    }

    // Pixel-bucket per percussion band (`2.5px` bins) keeping the strongest hit per bin
    // so dense 1/16th patterns read crisply across the full song without right-half cutoff.
    let bucket_px = 2.5_f32;
    let bucket_count = ((timeline_w / bucket_px).ceil() as usize + 2).min(1200);
    // For each band (0 = High, 1 = Mid, 2 = Low): Option<(x, velocity, decay_px)>
    let mut bins: [Vec<Option<(f32, f32, f32)>>; 3] = [
        vec![None; bucket_count],
        vec![None; bucket_count],
        vec![None; bucket_count],
    ];

    for clip in s.timeline_clips_for_tracks(track_indices) {
        let x0 = geom.tick_to_x(clip.start);
        if x0 < -4.0 || x0 > timeline_w + 4.0 {
            continue;
        }
        let x1 = geom.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0));
        let decay_px = (x1 - x0).max(0.0);
        let band = clip
            .drum_band
            .unwrap_or_else(|| crate::state::classify_drum_midi(clip.midi as f64));
        let bi = match band {
            DrumBand::High => 0,
            DrumBand::Mid => 1,
            DrumBand::Low => 2,
        };
        let b_idx = ((x0.max(0.0) / bucket_px) as usize).min(bucket_count - 1);
        let slot = &mut bins[bi][b_idx];
        if slot.is_none_or(|(_, prev_vel, _)| clip.velocity > prev_vel) {
            *slot = Some((x0, clip.velocity.clamp(0.15, 1.0), decay_px));
        }
    }

    let band_specs: [(usize, f32, Color); 3] = [
        (0, y_high, theme::drum_hat()),
        (1, y_mid, theme::drum_snare()),
        (2, y_low, theme::drum_kick()),
    ];

    for (bi, cy, base_col) in band_specs {
        for &(x, vel, decay_px) in bins[bi].iter().flatten() {
            let alpha = (0.36 + 0.64 * vel) * if muted { 0.36 } else { 1.0 };
            let col = base_col.alpha(alpha);
            let stem_col = base_col.alpha(alpha * 0.68);

            // Subtle short decay tail when zoomed in closely (open hats / crashes)
            if decay_px > 12.0 {
                let tail_end = (x + (decay_px * 0.45).min(24.0)).min(timeline_w);
                shape = shape.line(
                    [x, cy],
                    [tail_end, cy],
                    1.2,
                    LineCap::Butt,
                    base_col.alpha(alpha * 0.24),
                );
            }

            // Sharp vertical attack transient tick
            let stem_half = (3.2 + vel * 4.8).min(lane_h * 0.20);
            shape = shape.line(
                [x, cy - stem_half],
                [x, cy + stem_half],
                1.35,
                LineCap::Butt,
                stem_col,
            );

            // Crisp velocity-scaled diamond marker
            let rx = 2.0 + vel * 2.5;
            let ry = 2.3 + vel * 2.9;
            shape = shape.fill(
                vec![[x, cy - ry], [x + rx, cy], [x, cy + ry], [x - rx, cy]],
                col,
            );

            // Punchy inner specular highlight on accented hits (>= 0.82 velocity)
            if !muted && vel >= 0.82 {
                let crx = (rx * 0.42).max(1.0);
                let cry = (ry * 0.42).max(1.0);
                shape = shape.fill(
                    vec![[x, cy - cry], [x + crx, cy], [x, cy + cry], [x - crx, cy]],
                    theme::text().alpha(0.55),
                );
            }
        }
    }

    shape
}

/// Crisp horizontal note bar produced by zero-truncation melodic lane layout.
#[derive(Clone, Copy, Debug)]
pub struct MelodicBar {
    pub x0: f32,
    pub x1: f32,
    pub y: f32,
    pub h: f32,
    pub velocity: f32,
}

/// Compute horizontal melodic note bars across the FULL visible `[0, geom.width]` window
/// with ZERO chronological truncation:
/// - `<= 500` visible clips: renders every individual note bar directly.
/// - `> 500` visible clips: pixel-buckets by `(2px X column, pitch row)` and coalesces
///   adjacent occupied cells into crisp continuous horizontal spans across 100% of bars!
pub fn collect_melodic_lane_bars<'a>(
    clips: impl Iterator<Item = &'a crate::state::TimelineClip> + Clone,
    track_count: usize,
    geom: TimelineGeometry,
    lane_h: f32,
) -> Vec<MelodicBar> {
    let timeline_w = geom.width.max(1.0);
    let note_h = (lane_h * 0.10).clamp(2.2, 4.5);
    let pad_y = 4.0_f32;
    let usable_h = (lane_h - note_h - pad_y * 2.0).max(2.0);

    // Collapsed multi-track groups normalize against the combined MIDI range of all child tracks
    // so relative registers across grouped tracks stay truthful while filling the lane cleanly.
    let group_pitch_range = if track_count > 1 {
        let mut min_m = f32::INFINITY;
        let mut max_m = f32::NEG_INFINITY;
        for clip in clips.clone() {
            if clip.drum_band.is_none() {
                min_m = min_m.min(clip.midi);
                max_m = max_m.max(clip.midi);
            }
        }
        (min_m <= max_m).then(|| compute_fitted_pitch_range(min_m, max_m))
    } else {
        None
    };

    let mut visible: Vec<(f32, f32, f32, f32)> = Vec::new();
    for clip in clips {
        let cx0 = geom.tick_to_x(clip.start);
        let cx1 = geom.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0));
        if cx1 < 0.0 || cx0 > timeline_w {
            continue;
        }
        let x0 = cx0.max(0.0);
        let x1 = cx1.max(cx0 + 2.0).min(timeline_w);
        if x1 > x0 {
            let p_norm = if let Some((lo, hi)) = group_pitch_range {
                ((clip.midi - lo) / (hi - lo).max(1.0)).clamp(0.04, 0.96)
            } else {
                clip.pitch_norm
            };
            visible.push((x0, x1, p_norm, clip.velocity));
        }
    }

    if visible.len() <= 500 {
        return visible
            .into_iter()
            .map(|(x0, x1, pitch_norm, velocity)| {
                let y = pad_y + (1.0 - pitch_norm) * usable_h;
                MelodicBar {
                    x0,
                    x1: (x1).max(x0 + 2.0).min(timeline_w),
                    y,
                    h: note_h,
                    velocity,
                }
            })
            .collect();
    }

    // Pixel-bucket coalescing across the FULL timeline width (2px X bins × quantized pitch rows)
    let bin_px = 2.0_f32;
    let num_bins = ((timeline_w / bin_px).ceil() as usize).clamp(1, 2000);
    let num_rows = ((usable_h / (note_h + 1.0)).floor() as usize).clamp(6, 24);
    let mut grid = vec![0.0_f32; num_rows * num_bins];

    for (x0, x1, pitch_norm, vel) in visible {
        let row = (((1.0 - pitch_norm) * (num_rows - 1) as f32).round() as usize).min(num_rows - 1);
        let b0 = ((x0 / bin_px).floor() as usize).min(num_bins - 1);
        let b1 = (((x1 - 0.01).max(x0) / bin_px).floor() as usize).min(num_bins - 1);
        let row_off = row * num_bins;
        for b in b0..=b1 {
            let cell = &mut grid[row_off + b];
            if vel > *cell {
                *cell = vel;
            }
        }
    }

    let mut out = Vec::new();
    for r in 0..num_rows {
        let y = pad_y
            + if num_rows > 1 {
                (r as f32 / (num_rows - 1) as f32) * usable_h
            } else {
                usable_h * 0.5
            };
        let row_off = r * num_bins;
        let mut b = 0usize;
        while b < num_bins {
            let v0 = grid[row_off + b];
            if v0 <= 0.0 {
                b += 1;
                continue;
            }
            let start_b = b;
            let mut max_v = v0;
            b += 1;
            while b < num_bins && grid[row_off + b] > 0.0 {
                max_v = max_v.max(grid[row_off + b]);
                b += 1;
            }
            let x0 = start_b as f32 * bin_px;
            let x1 = (b as f32 * bin_px).min(timeline_w);
            out.push(MelodicBar {
                x0,
                x1: x1.max(x0 + 2.0).min(timeline_w),
                y,
                h: note_h,
                velocity: max_v,
            });
        }
    }
    out
}

fn brighten_color(c: Color, brightness: f32) -> Color {
    let factor = (0.65 + 0.70 * brightness.clamp(0.0, 1.0)).clamp(0.45, 1.45);
    Color {
        r: (c.r * factor).clamp(0.0, 1.0),
        g: (c.g * factor).clamp(0.0, 1.0),
        b: (c.b * factor).clamp(0.0, 1.0),
        a: c.a,
    }
}

/// Append a GPU-vector chain of trapezoids representing a performed bent/wobbled/swelling note.
#[allow(clippy::too_many_arguments)]
pub fn push_contoured_note_ribbon(
    mut shape: Shape,
    contour: &[NoteContourPt],
    x0: f32,
    x1: f32,
    base_center_y: f32,
    base_h: f32,
    px_per_st: f32,
    min_y: f32,
    max_y: f32,
    base_col: Color,
    alpha: f32,
) -> Shape {
    if contour.len() < 2 {
        return shape;
    }
    let span_x = (x1 - x0).max(2.0);
    for pair in contour.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let xa = x0 + a.t * span_x;
        let xb = x0 + b.t * span_x;
        if xb <= xa + 0.05 {
            continue;
        }
        let ya = (base_center_y - a.pitch_offset_st * px_per_st).clamp(min_y, max_y);
        let yb = (base_center_y - b.pitch_offset_st * px_per_st).clamp(min_y, max_y);
        let ha = (base_h * a.thickness.clamp(0.32, 1.65) * 0.5).max(0.8);
        let hb = (base_h * b.thickness.clamp(0.32, 1.65) * 0.5).max(0.8);
        let top_a = (ya - ha).clamp(min_y, max_y);
        let bot_a = (ya + ha).clamp(min_y, max_y);
        let top_b = (yb - hb).clamp(min_y, max_y);
        let bot_b = (yb + hb).clamp(min_y, max_y);
        let mid_bright = (a.brightness + b.brightness) * 0.5;
        let seg_col = brighten_color(base_col, mid_bright).alpha(alpha);
        shape = shape.fill(
            vec![[xa, top_a], [xb, top_b], [xb, bot_b], [xa, bot_a]],
            seg_col,
        );
    }
    shape
}

fn build_melodic_lane_shape(
    s: &DeskState,
    track_indices: &[usize],
    geom: TimelineGeometry,
    lane_h: f32,
    color: Color,
    dim_color: Color,
    muted: bool,
) -> Shape {
    let clips = s.timeline_clips_for_tracks(track_indices);
    let base = if muted { dim_color } else { color };
    let mut shape = Shape::new();

    // Check if any visible clip on these tracks carries a performed bent/wobbled/swelling contour
    let timeline_w = geom.width.max(1.0);
    let note_h = (lane_h * 0.11).clamp(2.4, 5.2);
    let pad_y = 4.0_f32;
    let usable_h = (lane_h - note_h - pad_y * 2.0).max(2.0);
    let has_any_contour = clips.clone().any(|c| c.contour_idx.is_some());

    if !has_any_contour {
        let bars = collect_melodic_lane_bars(clips, track_indices.len(), geom, lane_h);
        for bar in bars {
            let alpha = (0.45 + 0.52 * bar.velocity) * if muted { 0.55 } else { 1.0 };
            let col = base.alpha(alpha);
            shape = shape.fill(
                vec![
                    [bar.x0, bar.y],
                    [bar.x1, bar.y],
                    [bar.x1, bar.y + bar.h],
                    [bar.x0, bar.y + bar.h],
                ],
                col,
            );
        }
        return shape;
    }

    // Compute group pitch range when rendering a collapsed multi-track group
    let group_pitch_range = if track_indices.len() > 1 {
        let mut min_m = f32::INFINITY;
        let mut max_m = f32::NEG_INFINITY;
        for clip in clips.clone() {
            if clip.drum_band.is_none() {
                min_m = min_m.min(clip.midi);
                max_m = max_m.max(clip.midi);
            }
        }
        (min_m <= max_m).then(|| compute_fitted_pitch_range(min_m, max_m))
    } else {
        None
    };

    for clip in clips {
        let cx0 = geom.tick_to_x(clip.start);
        let cx1 = geom.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0));
        if cx1 < 0.0 || cx0 > timeline_w {
            continue;
        }
        let alpha = (0.48 + 0.50 * clip.velocity) * if muted { 0.55 } else { 1.0 };
        let (p_norm, range_st) = if let Some((lo, hi)) = group_pitch_range {
            (
                ((clip.midi - lo) / (hi - lo).max(1.0)).clamp(0.04, 0.96),
                (hi - lo).max(12.0),
            )
        } else {
            let (lo, hi) = s
                .track_pitch_ranges
                .get(clip.track_index)
                .copied()
                .unwrap_or((48.0, 72.0));
            (clip.pitch_norm, (hi - lo).max(12.0))
        };
        let center_y = pad_y + (1.0 - p_norm) * usable_h + note_h * 0.5;
        let px_per_st = (usable_h / range_st).max(3.6);

        if let Some(ci) = clip.contour_idx
            && let Some(contour) = s.clip_contours.get(ci as usize)
        {
            shape = push_contoured_note_ribbon(
                shape,
                contour,
                cx0,
                cx1.max(cx0 + 2.0),
                center_y,
                note_h,
                px_per_st,
                2.0,
                (lane_h - 2.0).max(4.0),
                base,
                alpha,
            );
        } else {
            let x0 = cx0.max(0.0);
            let x1 = cx1.max(cx0 + 2.0).min(timeline_w);
            let y = center_y - note_h * 0.5;
            shape = shape.fill(
                vec![[x0, y], [x1, y], [x1, y + note_h], [x0, y + note_h]],
                base.alpha(alpha),
            );
        }
    }
    shape
}

/// Compact `~N` automation badge pill sitting beside track/bus names.
fn auto_badge_pill(key: String, count: usize, open: bool, owner: AutoOwner) -> El {
    el().key(key)
        .h(18.0)
        .px(4.0)
        .center()
        .radius(4.0)
        .fill(if open {
            theme::accent()
        } else {
            theme::accent_fill().alpha(0.55)
        })
        .border(
            1.0,
            if open {
                theme::accent()
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .hover_alone()
        .cursor(Cursor::Default)
        .help(format!(
            "{count} automation curve(s) — click to toggle (A for all)"
        ))
        .on_press(move |st: &mut DeskState| st.toggle_owner_automation(owner.clone()))
        .child(meta_mono(
            format!("~{count}"),
            if open { theme::well() } else { theme::text() },
        ))
}

/// Render a `34px` automation / performance curve sub-lane aligned pixel-for-pixel with `TimelineGeometry`.
#[allow(clippy::too_many_arguments)]
fn automation_sublane_row(
    s: &DeskState,
    key: String,
    lane: &AutomationLane,
    owner_prefix: Option<&str>,
    content_w: f32,
    lane_hdr_w: f32,
    geom: TimelineGeometry,
    color: Color,
    indent: f32,
) -> El {
    let timeline_w = geom.width;
    let h = AUTO_SUBLANE_H;
    let live_val = lane.evaluate(s.playhead_tick());
    let live_fmt = lane.format_value(live_val);
    let display_label = match owner_prefix {
        Some(prefix) => format!("{prefix} · {}", lane.label),
        None => lane.label.clone(),
    };

    let sub_hdr = row()
        .size(lane_hdr_w, h)
        .pl(8.0 + indent)
        .pr(8.0)
        .gap(6.0)
        .items_center()
        .justify_between()
        .fill(theme::well())
        .border(1.0, theme::line())
        .radius(4.0)
        .help(format!("{display_label} · current value {live_fmt}"))
        .child(
            row()
                .items_center()
                .gap(5.0)
                .min_w(0.0)
                .grow(1.0)
                .child(dot(5.0, color))
                .child(
                    meta_text(&display_label, theme::dim())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&display_label),
                ),
        )
        .child(meta_mono(live_fmt, theme::text()));

    let curve_shape = build_automation_curve_shape(lane, geom, h, color);
    let mut sub_body = el()
        .size(timeline_w, h)
        .fill(theme::well())
        .border(1.0, theme::line())
        .radius(4.0)
        .clip_rounded(4.0);

    // Section vertical rules aligned with parent lanes
    for sec in &s.document.topology.spine.sections {
        let x = geom.tick_to_x(sec.span.start);
        if x >= 0.0 && x <= timeline_w {
            sub_body = sub_body.child(el().size(1.0, h).fill(theme::line()).absolute(x, 0.0));
        }
    }

    sub_body = sub_body
        .child(canvas(curve_shape).size(timeline_w, h).absolute(0.0, 0.0))
        .child(
            el().size(2.0, h)
                .fill(theme::playhead())
                .absolute(0.0, 0.0)
                .live_offset(&s.live.arr_playhead),
        );

    row()
        .key(key)
        .size(content_w, h)
        .child(sub_hdr)
        .child(sub_body)
}

/// Build a GPU-vector `Shape` rendering a piecewise automation curve (Step, Linear, or Hermite Smooth)
/// with translucent area fill, crisp colored stroke, optional bipolar midline, and breakpoint dots.
pub fn build_automation_curve_shape(
    lane: &AutomationLane,
    geom: TimelineGeometry,
    lane_h: f32,
    color: Color,
) -> Shape {
    let timeline_w = geom.width.max(1.0);
    let pad_y = 4.0_f32;
    let usable_h = (lane_h - pad_y * 2.0).max(4.0);
    let val_to_y = |v: f32| -> f32 { pad_y + (1.0 - lane.norm_value(v)) * usable_h };
    let anchor_y = if lane.bipolar {
        pad_y + usable_h * 0.5
    } else {
        pad_y + usable_h
    };

    let mut shape = Shape::new();
    if lane.bipolar {
        shape = shape.line(
            [0.0, anchor_y],
            [timeline_w, anchor_y],
            1.0,
            LineCap::Butt,
            theme::wash(0.14),
        );
    }
    if lane.points.is_empty() {
        return shape;
    }

    let fill_col = color.alpha(0.16);
    let stroke_col = color.alpha(0.95);
    let dot_col = theme::text().alpha(0.90);

    // Sample piecewise polyline across the visible `[0, timeline_w]` viewport
    let mut poly: Vec<[f32; 2]> = Vec::new();
    let first = lane.points[0];
    let first_x = geom.tick_to_x(first.tick);
    let first_y = val_to_y(first.value);
    if first_x > 0.0 {
        poly.push([0.0, first_y]);
    }
    poly.push([first_x, first_y]);

    for pair in lane.points.windows(2) {
        let p0 = pair[0];
        let p1 = pair[1];
        let x0 = geom.tick_to_x(p0.tick);
        let x1 = geom.tick_to_x(p1.tick);
        let y0 = val_to_y(p0.value);
        let y1 = val_to_y(p1.value);
        if x1 < -20.0 && x0 < -20.0 {
            poly.clear();
            poly.push([x1, y1]);
            continue;
        }
        if x0 > timeline_w + 20.0 {
            break;
        }
        match p0.interp_to_next {
            AutoInterp::Step => {
                poly.push([x1, y0]);
                poly.push([x1, y1]);
            }
            AutoInterp::Linear => {
                poly.push([x1, y1]);
            }
            AutoInterp::Smooth => {
                let steps = (((x1 - x0).abs() / 6.0).ceil() as usize).clamp(6, 28);
                for s_idx in 1..=steps {
                    let u = s_idx as f32 / steps as f32;
                    let s = u * u * (3.0 - 2.0 * u);
                    let v = p0.value + (p1.value - p0.value) * s;
                    let x = x0 + (x1 - x0) * u;
                    poly.push([x, val_to_y(v)]);
                }
            }
        }
    }

    let last = *lane.points.last().unwrap();
    let last_x = geom.tick_to_x(last.tick);
    let last_y = val_to_y(last.value);
    if last_x < timeline_w {
        poly.push([timeline_w, last_y]);
    }

    // Draw translucent fill quads and crisp curve stroke
    for seg in poly.windows(2) {
        let a = seg[0];
        let b = seg[1];
        if b[0] < -2.0 && a[0] < -2.0 {
            continue;
        }
        if a[0] > timeline_w + 2.0 && b[0] > timeline_w + 2.0 {
            break;
        }
        let xa = a[0].clamp(0.0, timeline_w);
        let xb = b[0].clamp(0.0, timeline_w);
        if (xb - xa).abs() > 0.25 {
            shape = shape.fill(
                vec![[xa, a[1]], [xb, b[1]], [xb, anchor_y], [xa, anchor_y]],
                fill_col,
            );
        }
        shape = shape.line([xa, a[1]], [xb, b[1]], 1.8, LineCap::Round, stroke_col);
    }

    // Crisp waypoint dots when visible waypoint count isn't overly dense
    let visible_pts: Vec<[f32; 2]> = lane
        .points
        .iter()
        .filter_map(|pt| {
            let x = geom.tick_to_x(pt.tick);
            (x >= 0.0 && x <= timeline_w).then_some([x, val_to_y(pt.value)])
        })
        .collect();
    if visible_pts.len() <= 60 {
        for [px, py] in visible_pts {
            let r = 2.2;
            shape = shape.fill(
                vec![[px, py - r], [px + r, py], [px, py + r], [px - r, py]],
                dot_col,
            );
        }
    }
    shape
}

#[cfg(test)]
mod lyric_tests {
    use super::*;

    #[test]
    fn overview_staggers_phrase_starts_and_bounds_every_label() {
        let st = DeskState::demo_session(true);
        let track = st
            .vocals
            .tracks
            .iter()
            .find(|t| !t.phrases.is_empty())
            .unwrap();
        let mut dense = track.clone();
        dense.phrases.clear();
        dense.syllables.clear();
        for i in 0..16 {
            let at = ScoreTick(i * CANONICAL_PPQ);
            let mut phrase = track.phrases[0].clone();
            phrase.start_tick = at;
            phrase.end_tick = ScoreTick(at.0 + CANONICAL_PPQ);
            phrase.sung_text = "another long line".into();
            dense.phrases.push(phrase);
            let mut sy = track.syllables[0].clone();
            sy.at_tick = at;
            sy.text = "another".into();
            dense.syllables.push(sy);
        }
        for h in [28., 52., 180.] {
            let labels = lyric_labels(
                &dense,
                TimelineGeometry {
                    origin_x: 0.,
                    width: 158.,
                    total_beats: 16.,
                    scroll_beat: 0.,
                    px_per_beat: 10.,
                },
                h,
            );
            assert_eq!(labels.len(), 16);
            for (i, label) in labels.iter().enumerate() {
                assert!(label.phrase);
                assert_eq!(label.x, i as f32 * 10.);
                assert!(label.x + label.width <= 158. && label.y + LYRIC_H <= h);
                for next in &labels[i + 1..] {
                    assert!(label.x + label.width <= next.x || (label.y - next.y).abs() >= LYRIC_H);
                }
            }
        }
    }
}
