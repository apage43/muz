//! Calm Listen-first Arrangement stage: Song Map, adaptive Now/Next harmony bar,
//! bus-grouped collapsible track lanes, separate Selection vs. Loop, real `PartScore`
//! clip previews, `26×24px` M/S controls with hover isolation, and zero-rebuild 60fps
//! `Live` playhead & stereo meters.

use crate::state::{DeskLayout, DeskState, Dock, FreezeStatus};
use crate::theme;
use crate::widgets::{
    body_bold, compact_button, control_text, heading_text, link, meta_bold, meta_text,
    ms_toggle, tag,
};
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
use rune::{
    Color, Cursor, Drag, El, MagnifyEvent, Phase, ScrollSpec, Tx, WheelEvent, col, el, row,
};

/// Compact 60px Song Map strip used both when the dock is maximized AND at the top of `Source` stage.
pub fn compact_song_map_bar(s: &DeskState, w: f32, h: f32) -> El {
    let pad = 8.0;
    let inner_w = (w - pad * 2.0).max(200.0);
    let map_h = (h - pad * 2.0).clamp(28.0, 44.0);
    let total_ticks = s.total_ticks().0.max(1) as f32;
    let cam = s.camera;

    let mut sec_strip = el()
        .key("compact-song-map-strip")
        .size(inner_w, map_h)
        .fill(theme::well())
        .radius(6.0)
        .border(1.0, theme::line())
        .clip_rounded(6.0)
        .cursor(Cursor::Default);

    for (idx, sec) in s.topology.spine.sections.iter().enumerate() {
        let x0 = cam.tick_to_x(sec.span.start, total_ticks, inner_w);
        let x1 = cam.tick_to_x(sec.span.end, total_ticks, inner_w);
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
            .live_offset(&s.live.arr_playhead),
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

pub fn arrangement_panel(s: &DeskState, l: &DeskLayout) -> El {
    let w = l.center_w;
    let h = l.stage_h;

    // When a maximized dock shrinks stage to ~68px, render the calm Song Map strip only
    if h <= 84.0 {
        return compact_song_map_bar(s, w, h);
    }

    let compact = l.compact;
    let listen_mode = s.is_listen_mode();
    let inner_pad = l.arr_inner_pad;
    let content_w = (w - inner_pad * 2.0).max(260.0);

    let header_h = if listen_mode { 32.0 } else { 28.0 };
    let sec_h = if listen_mode { 40.0 } else { 32.0 };
    let harmony_h = if listen_mode { 30.0 } else { 26.0 };
    let hint_h = if listen_mode && s.show_key_hints {
        24.0
    } else {
        0.0
    };
    let row_gap = 6.0;
    let v_gaps = if hint_h > 0.0 {
        row_gap * 4.0
    } else {
        row_gap * 3.0
    };

    let lane_hdr_w = l.lane_hdr_w;
    let timeline_w = l.timeline_w;
    let total_ticks = s.total_ticks().0.max(1) as f32;
    let cam = s.camera;

    let zoom_label = if (cam.zoom - 1.0).abs() < 0.05 {
        "Fit".into()
    } else {
        format!("{:.0}%", cam.zoom * 100.0)
    };
    let first_sound = s.first_sound_tick();
    let bar1_silent = first_sound.0 > 0 && s.playhead_tick().0 == 0;

    // ---- 1. Clean Arrangement Header (Sentence case, NO ALL-CAPS) ----
    let mut header_left = row()
        .items_center()
        .gap(10.0)
        .child(heading_text("Arrangement"))
        .child(meta_text(
            format!(
                "{} bars · {} · {} tracks",
                s.total_bars(),
                s.total_duration_label(),
                s.topology.tracks.len()
            ),
            theme::dim(),
        ));

    if bar1_silent {
        header_left = header_left.child(
            link(
                "arr-skip-first-sound",
                "Skip to first sound",
                "Jump playhead to the first sounding bar of the piece",
            )
            .on_press(|st: &mut DeskState| st.skip_to_first_sound()),
        );
    }

    if let Some(sel_span) = s.selection.bars {
        header_left = header_left
            .child(tag(
                format!("Selected bars {}", s.format_span_bars(sel_span)),
                theme::accent_fill(),
                theme::text(),
            ))
            .child(
                link(
                    "arr-sketch-selection",
                    "Sketch these bars",
                    "Open Sketch workbench on the selected bar range",
                )
                .on_press(|st: &mut DeskState| st.open_sketch_on_selection()),
            )
            .child(
                compact_button(
                    "arr-clear-sel",
                    "Clear",
                    "Clear bar selection",
                )
                .on_press(|st: &mut DeskState| st.clear_selection()),
            );
    }

    let mut header_right = row().items_center().gap(6.0);
    if let Some(loop_sp) = s.loop_span
        && s.looping
    {
        header_right = header_right.child(
            compact_button(
                "clear-loop-pill",
                format!("Loop {} ×", s.format_span_bars(loop_sp)),
                "Clear loop range and turn loop off",
            )
            .on_press(|st: &mut DeskState| {
                st.looping = false;
                st.set_loop_span(None);
                st.set_status("Loop cleared");
            }),
        );
    }

    let groups = s.bus_groups();
    if groups.len() > 1 {
        let all_collapsed = groups
            .iter()
            .all(|g| s.collapsed_buses.contains(&g.bus_id));
        header_right = header_right.child(
            compact_button(
                "arr-toggle-groups",
                if all_collapsed {
                    "Expand all"
                } else {
                    "Collapse all"
                },
                if all_collapsed {
                    "Expand all bus groups to show individual tracks"
                } else {
                    "Collapse tracks into bus group rows"
                },
            )
            .on_press(move |st: &mut DeskState| {
                if all_collapsed {
                    st.collapsed_buses.clear();
                } else {
                    for tr in &st.topology.tracks {
                        st.collapsed_buses.insert(tr.output_bus.clone());
                    }
                }
                st.bus_collapse_memory.insert(
                    st.topology.piece_name.clone(),
                    st.collapsed_buses.clone(),
                );
            }),
        );
    }

    header_right = header_right.child(
        compact_button(
            "arr-zoom-reset",
            zoom_label,
            "Reset timeline zoom to fit entire piece",
        )
        .help_keys(["0"])
        .on_press(|st: &mut DeskState| st.reset_arrangement_zoom()),
    );

    let panel_header = row()
        .size(content_w, header_h)
        .items_center()
        .justify_between()
        .child(header_left)
        .child(header_right);

    // ---- 2. 40px Song Map ----
    let mut sec_strip = el()
        .key("arr-sec-strip")
        .size(timeline_w, sec_h)
        .fill(theme::well())
        .radius(6.0)
        .border(1.0, theme::line())
        .clip_rounded(6.0)
        .cursor(Cursor::Default)
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let total = st.total_ticks().0.max(1) as f32;
            let snap = !tx.mods().alt;
            let bar = st.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
            let snap_tick = |t: ScoreTick| -> ScoreTick {
                if snap {
                    ScoreTick(((t.0 + bar / 2) / bar) * bar)
                } else {
                    t
                }
            };
            match d.phase {
                Phase::Down => {
                    let t = st.camera.x_to_tick(d.x, total, timeline_w);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    if (d.x - d.start_x).abs() > 8.0 {
                        let t0 = snap_tick(st.camera.x_to_tick(d.start_x, total, timeline_w));
                        let t1 = snap_tick(st.camera.x_to_tick(d.x, total, timeline_w));
                        let (lo, hi) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
                        if hi.0 - lo.0 >= CANONICAL_PPQ {
                            st.set_bar_selection(Some(TickSpan { start: lo, end: hi }));
                        }
                    }
                }
                Phase::Up => {}
            }
        });

    for (idx, sec) in s.topology.spine.sections.iter().enumerate() {
        let x0 = cam.tick_to_x(sec.span.start, total_ticks, timeline_w);
        let x1 = cam.tick_to_x(sec.span.end, total_ticks, timeline_w);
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
                .on_press(move |st: &mut DeskState| st.seek_to_section(idx))
                .on_double_press(move |st: &mut DeskState| st.loop_section(idx))
                .absolute(x0 + 1.0, 2.0)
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

    // Loop range overlay + left/right resize handles when loop is active
    if let Some(span) = s.loop_span
        && s.looping
    {
        let lx0 = cam
            .tick_to_x(span.start, total_ticks, timeline_w)
            .clamp(0.0, timeline_w);
        let lx1 = cam
            .tick_to_x(span.end, total_ticks, timeline_w)
            .clamp(0.0, timeline_w);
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
                    .help("Drag to adjust loop start")
                    .absolute((lx0 - 3.0).max(0.0), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.loop_span {
                            let total = st.total_ticks().0.max(1) as f32;
                            let dx_ticks =
                                ((d.dx / (st.camera.zoom * timeline_w.max(1.0))) * total) as i64;
                            if d.phase == Phase::Down {
                                d.data = cur.start.0 as f32;
                            } else if !d.cancelled() {
                                let raw =
                                    (d.data as i64 + dx_ticks).clamp(0, cur.end.0 - CANONICAL_PPQ);
                                let snapped = if tx.mods().alt {
                                    ScoreTick(raw)
                                } else {
                                    let bar = st.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
                                    ScoreTick(((raw + bar / 2) / bar) * bar)
                                };
                                if snapped < cur.end {
                                    st.set_loop_span(Some(TickSpan {
                                        start: snapped,
                                        end: cur.end,
                                    }));
                                }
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
                    .help("Drag to adjust loop end")
                    .absolute((lx1 - 4.0).clamp(0.0, timeline_w - 8.0), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.loop_span {
                            let total = st.total_ticks().0.max(1) as f32;
                            let dx_ticks =
                                ((d.dx / (st.camera.zoom * timeline_w.max(1.0))) * total) as i64;
                            if d.phase == Phase::Down {
                                d.data = cur.end.0 as f32;
                            } else if !d.cancelled() {
                                let raw = (d.data as i64 + dx_ticks)
                                    .clamp(cur.start.0 + CANONICAL_PPQ, st.total_ticks().0);
                                let snapped = if tx.mods().alt {
                                    ScoreTick(raw)
                                } else {
                                    let bar = st.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
                                    ScoreTick(((raw + bar / 2) / bar) * bar)
                                };
                                if snapped > cur.start {
                                    st.set_loop_span(Some(TickSpan {
                                        start: cur.start,
                                        end: snapped,
                                    }));
                                }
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
            .live_offset(&s.live.arr_playhead),
    );

    let sec_row = row()
        .size(content_w, sec_h)
        .child(
            row()
                .size(lane_hdr_w, sec_h)
                .px(8.0)
                .items_center()
                .child(meta_bold("Song map", theme::dim())),
        )
        .child(sec_strip);

    // ---- 3. Adaptive Harmony Row: Big "Now · Next" when zoomed out; clean >=32px cells when zoomed in ----
    let mut all_chords: Vec<(ScoreTick, ScoreTick, &str)> = Vec::new();
    for sec in &s.topology.spine.sections {
        for (i, (tick, ch)) in sec.harmony.iter().enumerate() {
            let end = sec
                .harmony
                .get(i + 1)
                .map(|(t, _)| *t)
                .unwrap_or(sec.span.end);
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

    // Check minimum chord cell width on screen — NEVER render cramped `< 32px` or `...` cells!
    let mut visible_cells = 0usize;
    let mut cramped_cells = 0usize;
    for (t0, t1, _) in &all_chords {
        let x0 = cam.tick_to_x(*t0, total_ticks, timeline_w);
        let x1 = cam.tick_to_x(*t1, total_ticks, timeline_w);
        if x1 < 0.0 || x0 > timeline_w {
            continue;
        }
        visible_cells += 1;
        if (x1 - x0) < 36.0 {
            cramped_cells += 1;
        }
    }
    let show_chord_ruler = visible_cells > 0 && cramped_cells == 0;

    let harmony_body = if show_chord_ruler {
        let mut chord_strip = el()
            .key("arr-chord-strip")
            .size(timeline_w, harmony_h)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .radius(5.0)
            .clip_rounded(5.0);
        for (ci, (t0, t1, sym)) in all_chords.iter().enumerate() {
            let x0 = cam.tick_to_x(*t0, total_ticks, timeline_w);
            let x1 = cam.tick_to_x(*t1, total_ticks, timeline_w);
            if x1 < 0.0 || x0 > timeline_w {
                continue;
            }
            let cw = (x1 - x0).max(32.0);
            let bar_span = s.format_span_bars(TickSpan { start: *t0, end: *t1 });
            chord_strip = chord_strip.child(
                row()
                    .key(format!("ch-{ci}"))
                    .size(cw, harmony_h)
                    .px(6.0)
                    .items_center()
                    .border(1.0, theme::line())
                    .cursor(Cursor::Default)
                    .help(format!("{sym} · bars {bar_span}"))
                    .absolute(x0, 0.0)
                    .child(
                        control_text(*sym, theme::dim())
                            .min_w(0.0)
                            .truncate()
                            .help_when_truncated(*sym),
                    ),
            );
        }
        chord_strip.child(
            el().key("arr-chord-playhead")
                .size(2.0, harmony_h)
                .fill(theme::playhead())
                .absolute(0.0, 0.0)
                .live_offset(&s.live.arr_playhead),
        )
    } else {
        // Big readable "Now · Next" chord readout when zoomed out!
        let cur_sec_name = s
            .active_section()
            .map(|sec| s.humanized_section_name(&sec.id))
            .unwrap_or_else(|| "Section".into());
        let now_chord = s.active_chord_label();
        let next_chord = s.next_chord_label();
        let key_lbl = s.keyboard.guide.key_label();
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
            .child(
                row()
                    .items_center()
                    .gap(10.0)
                    .child(heading_text(&cur_sec_name))
                    .child(meta_text("Now", theme::faint()))
                    .child(heading_text(&now_chord))
                    .children(next_chord.map(|nx| {
                        row()
                            .items_center()
                            .gap(6.0)
                            .child(meta_text("→ Next", theme::faint()))
                            .child(body_bold(nx, theme::dim()))
                    })),
            )
            .child(meta_text(
                format!("{key_lbl} · zoom in (+) for chord grid"),
                theme::faint(),
            ))
    };

    let harmony_row = row()
        .size(content_w, harmony_h)
        .child(
            row()
                .size(lane_hdr_w, harmony_h)
                .px(8.0)
                .items_center()
                .child(meta_bold("Harmony", theme::dim())),
        )
        .child(harmony_body);

    // ---- 4. Bus-Grouped Scrollable Track Lanes ----
    let lanes_area_h = (h - header_h - sec_h - harmony_h - hint_h - inner_pad * 2.0 - v_gaps).max(80.0);
    let lane_meter_w = l.lane_meter_w;
    let group_h = if listen_mode { 46.0 } else { 38.0 };
    let track_h = if listen_mode { 44.0 } else { 36.0 };

    let mut lanes_col = col()
        .key("arr-lanes-col")
        .w(content_w)
        .gap(2.0)
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            if e.mods.ctrl || e.mods.cmd {
                let factor = if e.dy < 0.0 { 1.15 } else { 0.87 };
                let anchor = ((e.x - lane_hdr_w) / timeline_w.max(1.0)).clamp(0.0, 1.0);
                st.zoom_arrangement(factor, anchor);
                true
            } else if e.mods.shift || e.dx.abs() > 0.5 {
                let delta = if e.dx.abs() > 0.5 { -e.dx } else { e.dy };
                st.pan_arrangement(delta, timeline_w);
                true
            } else {
                false
            }
        })
        .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
            let anchor = ((e.x - lane_hdr_w) / timeline_w.max(1.0)).clamp(0.0, 1.0);
            st.zoom_arrangement((1.0 + e.delta).clamp(0.5, 2.0), anchor);
            true
        });

    let use_groups = groups.len() > 1 || s.topology.tracks.len() > 8;

    for group in &groups {
        let group_color = theme::bus_hue(group.color_idx);
        let group_dim = theme::bus_hue_dim(group.color_idx);
        let collapsed = use_groups && s.collapsed_buses.contains(&group.bus_id);

        if use_groups {
            let bus_id_toggle = group.bus_id.clone();
            let bus_id_mute = group.bus_id.clone();
            let bus_id_solo = group.bus_id.clone();
            let group_label = format!("{} ({})", group.display_name, group.track_indices.len());
            let first_ti = group.track_indices.first().copied().unwrap_or(0);

            // Siblings: [expand/title button] [meter] [M] [S] — NO pressable inside pressable!
            let expand_select_btn = row()
                .key(format!("bus-grp-btn-{}", group.bus_id))
                .grow(1.0)
                .min_w(0.0)
                .h(group_h - 6.0)
                .px(6.0)
                .gap(6.0)
                .items_center()
                .radius(5.0)
                .hover(theme::hover())
                .press(theme::press())
                .cursor(Cursor::Default)
                .help(if collapsed {
                    format!("Expand {} ({} tracks)", group.display_name, group.track_indices.len())
                } else {
                    format!("Collapse {}", group.display_name)
                })
                .on_press(move |st: &mut DeskState| st.toggle_bus_collapsed(&bus_id_toggle))
                .child(
                    el().size(4.0, (group_h - 16.0).max(12.0))
                        .radius(2.0)
                        .fill(if group.mute { group_dim } else { group_color }),
                )
                .child(control_text(
                    if collapsed { "▸" } else { "▾" },
                    theme::dim(),
                ))
                .child(
                    body_bold(&group_label, theme::text())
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

            let grp_header = row()
                .key(format!("bus-grp-hdr-{}", group.bus_id))
                .size(lane_hdr_w, group_h)
                .px(6.0)
                .gap(4.0)
                .items_center()
                .justify_between()
                .fill(theme::surface())
                .border(1.0, theme::line())
                .radius(5.0)
                .child(expand_select_btn)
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
                );

            let grp_body = lane_timeline_body(
                s,
                format!("grp-body-{}", group.bus_id),
                &group.track_indices,
                first_ti,
                timeline_w,
                group_h,
                total_ticks,
                group_color,
                group_dim,
                group.mute,
                false,
                true,
            );

            lanes_col = lanes_col.child(
                row()
                    .size(content_w, group_h)
                    .child(grp_header)
                    .child(grp_body),
            );
        }

        if !collapsed {
            for &ti in &group.track_indices {
                let Some(tr) = s.topology.tracks.get(ti) else {
                    continue;
                };
                let selected = s.selected_track == ti;
                let frozen = s.freeze_status_for(&tr.track_id) == FreezeStatus::Frozen;
                let track_col = if use_groups {
                    group_color
                } else {
                    theme::track(ti)
                };
                let track_dim = if use_groups {
                    group_dim
                } else {
                    theme::track_dim(ti)
                };
                let indent = if use_groups { 12.0 } else { 0.0 };

                // Siblings: [name select button] [meter] [M] [S] — zero nested pressables!
                let name_btn = row()
                    .key(format!("lane-sel-{ti}"))
                    .grow(1.0)
                    .min_w(0.0)
                    .h(track_h - 6.0)
                    .pl(6.0 + indent)
                    .pr(4.0)
                    .gap(6.0)
                    .items_center()
                    .radius(5.0)
                    .hover(theme::hover())
                    .press(theme::press())
                    .cursor(Cursor::Default)
                    .help(format!(
                        "Select {} (double-click to open in Sketch)",
                        tr.track_id
                    ))
                    .on_press(move |st: &mut DeskState| st.select_track(ti))
                    .on_double_press(move |st: &mut DeskState| {
                        st.select_track(ti);
                        st.open_sketch_on_selection();
                    })
                    .child(
                        el().size(3.5, (track_h - 14.0).max(12.0))
                            .radius(2.0)
                            .fill(if tr.mute { track_dim } else { track_col }),
                    )
                    .child(
                        body_bold(
                            &tr.track_id,
                            if selected { theme::text() } else { theme::dim() },
                        )
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&tr.track_id),
                    )
                    .children(frozen.then(|| tag("Frozen", theme::frozen_fill(), theme::frozen())));

                let stereo_meter = if let (Some(bl), Some(br)) =
                    (s.live.lane_l.get(ti), s.live.lane_r.get(ti))
                {
                    col()
                        .size(lane_meter_w, 10.0)
                        .gap(2.0)
                        .child(bl.horizontal_el(lane_meter_w, 4.0, theme::well()))
                        .child(br.horizontal_el(lane_meter_w, 4.0, theme::well()))
                } else {
                    el().size(lane_meter_w, 10.0)
                };

                let lane_header = row()
                    .key(format!("lane-hdr-{ti}"))
                    .size(lane_hdr_w, track_h)
                    .px(6.0)
                    .gap(4.0)
                    .items_center()
                    .justify_between()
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
                    .child(name_btn)
                    .child(
                        row()
                            .items_center()
                            .gap(4.0)
                            .child(stereo_meter)
                            .child(
                                ms_toggle(format!("lane-M-{ti}"), true, tr.mute, &tr.track_id)
                                    .on_press(move |st: &mut DeskState| st.toggle_mute(ti)),
                            )
                            .child(
                                ms_toggle(format!("lane-S-{ti}"), false, tr.solo, &tr.track_id)
                                    .on_press(move |st: &mut DeskState| st.toggle_solo(ti)),
                            ),
                    );

                let lane_body = lane_timeline_body(
                    s,
                    format!("lane-body-{ti}"),
                    &[ti],
                    ti,
                    timeline_w,
                    track_h,
                    total_ticks,
                    track_col,
                    track_dim,
                    tr.mute,
                    selected,
                    false,
                );

                lanes_col = lanes_col.child(
                    row()
                        .size(content_w, track_h)
                        .child(lane_header)
                        .child(lane_body),
                );
            }
        }
    }

    let lanes_viewport = el()
        .key("arr-lanes-scroll")
        .size(content_w, lanes_area_h)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.0)
        .child(lanes_col);

    let mut panel = col()
        .key("arr-panel")
        .size(w, h)
        .padding(inner_pad)
        .gap(row_gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(panel_header)
        .child(sec_row)
        .child(harmony_row)
        .child(lanes_viewport);

    if hint_h > 0.0 {
        let hint_msg = if compact {
            "Space Play · Drag lane to select · L Loop · Double-click lane to Sketch · ? Shortcuts"
        } else {
            "Space Play · Click lane to seek · Drag to select bars · L Loop · Double-click lane to Sketch · ? All shortcuts"
        };
        panel = panel.child(
            row()
                .key("arr-hint-line")
                .size(content_w, hint_h)
                .px(6.0)
                .items_center()
                .justify_between()
                .child(meta_text(hint_msg, theme::faint()).truncate())
                .child(
                    link("arr-dismiss-hint", "Hide hints", "Hide this quick tip bar")
                        .on_press(|st: &mut DeskState| st.show_key_hints = false),
                ),
        );
    }

    panel
}

#[allow(clippy::too_many_arguments)]
fn lane_timeline_body(
    s: &DeskState,
    key: String,
    track_indices: &[usize],
    primary_ti: usize,
    timeline_w: f32,
    lane_h: f32,
    total_ticks: f32,
    color: Color,
    dim_color: Color,
    muted: bool,
    selected: bool,
    is_group: bool,
) -> El {
    let cam = s.camera;
    let mut lane_body = el()
        .key(key)
        .size(timeline_w, lane_h)
        .fill(if is_group {
            theme::bg()
        } else if primary_ti % 2 == 0 {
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
            let total = st.total_ticks().0.max(1) as f32;
            match d.phase {
                Phase::Down => {
                    st.select_track(primary_ti);
                    let t = st.camera.x_to_tick(d.x, total, timeline_w);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    // Drag on lane SELECTS bars (does NOT silently arm Loop!)
                    if (d.x - d.start_x).abs() > 8.0 {
                        let bar = st.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
                        let raw0 = st.camera.x_to_tick(d.start_x, total, timeline_w);
                        let raw1 = st.camera.x_to_tick(d.x, total, timeline_w);
                        let snap = |t: ScoreTick| {
                            if tx.mods().alt {
                                t
                            } else {
                                ScoreTick(((t.0 + bar / 2) / bar) * bar)
                            }
                        };
                        let (a, b) = (snap(raw0), snap(raw1));
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        if hi.0 - lo.0 >= CANONICAL_PPQ {
                            st.set_bar_selection(Some(TickSpan { start: lo, end: hi }));
                        }
                    }
                }
                Phase::Up => {}
            }
        });

    // Selection overlay (blue tint, separate from amber Loop!)
    if let Some(span) = s.selection.bars {
        let sx0 = cam.tick_to_x(span.start, total_ticks, timeline_w);
        let sx1 = cam.tick_to_x(span.end, total_ticks, timeline_w);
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
    if let Some(span) = s.loop_span
        && s.looping
    {
        let lx0 = cam.tick_to_x(span.start, total_ticks, timeline_w);
        let lx1 = cam.tick_to_x(span.end, total_ticks, timeline_w);
        if lx1 > 0.0 && lx0 < timeline_w {
            lane_body = lane_body.child(
                el().size((lx1 - lx0).max(2.0), 3.0)
                    .fill(theme::playhead())
                    .absolute(lx0, 0.0),
            );
        }
    }

    // Sketch bracket on the selected track when Sketch dock is open
    if selected && s.dock == Some(Dock::Sketch) {
        let sx0 = cam.tick_to_x(s.sketch.span.start, total_ticks, timeline_w);
        let sx1 = cam.tick_to_x(s.sketch.span.end, total_ticks, timeline_w);
        if sx1 > 0.0 && sx0 < timeline_w {
            lane_body = lane_body.child(
                el().size((sx1 - sx0).max(4.0), lane_h)
                    .fill(theme::wash(0.06))
                    .border(1.5, theme::accent())
                    .absolute(sx0, 0.0),
            );
        }
    }

    // Section boundary vertical rules
    for sec in &s.topology.spine.sections {
        let x = cam.tick_to_x(sec.span.start, total_ticks, timeline_w);
        if x >= 0.0 && x <= timeline_w {
            lane_body = lane_body.child(
                el().size(1.0, lane_h)
                    .fill(theme::line_strong())
                    .absolute(x, 0.0),
            );
        }
    }

    // Note / clip activity blocks (capped cleanly per lane so 25-track pieces stay super fast)
    let mut rendered = 0usize;
    let max_blocks = if is_group { 140 } else { 180 };
    for clip in s
        .timeline_clips
        .iter()
        .filter(|c| track_indices.contains(&c.track_index))
    {
        if rendered >= max_blocks {
            break;
        }
        let cx0 = cam.tick_to_x(clip.start, total_ticks, timeline_w);
        let cx1 = cam.tick_to_x(
            ScoreTick(clip.start.0 + clip.dur.0),
            total_ticks,
            timeline_w,
        );
        if cx1 < 0.0 || cx0 > timeline_w {
            continue;
        }
        let cw = (cx1 - cx0).max(3.5);
        let note_h = (lane_h * 0.19).clamp(4.0, 8.0);
        let pad_y = 5.0;
        let ny = pad_y + (1.0 - clip.pitch_norm) * (lane_h - note_h - pad_y * 2.0).max(2.0);
        lane_body = lane_body.child(
            el().size(cw, note_h)
                .radius(2.0)
                .fill(if muted { dim_color } else { color })
                .opacity(0.45 + 0.50 * clip.velocity)
                .absolute(cx0, ny),
        );
        rendered += 1;
    }

    // Review note pins on this lane
    for note in &s.notes {
        if let Some(sp) = note.span
            && note.part_id.as_deref().is_some_and(|p| {
                track_indices.iter().any(|&ti| {
                    s.topology
                        .tracks
                        .get(ti)
                        .is_some_and(|t| t.part_id.as_deref() == Some(p) || t.track_id == p)
                })
            })
        {
            let px = cam.tick_to_x(sp.start, total_ticks, timeline_w);
            if px >= 0.0 && px <= timeline_w {
                lane_body = lane_body.child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(theme::cta())
                        .help(format!("Note: {}", note.body))
                        .absolute(px.clamp(0.0, timeline_w - 6.0), 3.0),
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
