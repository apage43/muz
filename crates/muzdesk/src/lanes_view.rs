//! Calm Listen-first Arrangement stage: Song Map, adaptive Now/Next harmony bar,
//! bus-grouped collapsible track lanes, separate Selection vs. Loop, real `PartScore`
//! clip previews, `26×24px` M/S controls with hover isolation, and zero-rebuild 60fps
//! `Live` playhead & stereo meters.

use crate::state::{DeskLayout, DeskState, Dock, DrumBand, FreezeStatus, TimelineGeometry};
use crate::theme;
use crate::widgets::{
    body_bold, compact_button, control_text, heading_text, link, meta_bold, meta_text,
    ms_toggle, tag,
};
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
use rune::{
    Color, Cursor, Drag, El, LineCap, MagnifyEvent, Phase, ScrollSpec, Shape, Tx, WheelEvent,
    canvas, col, el, row,
};

fn handle_timeline_wheel(st: &mut DeskState, e: WheelEvent, origin_x: f32, timeline_w: f32) -> bool {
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
    } else if e.mods.shift || e.dx.abs() > 0.5 {
        let delta = if e.dx.abs() > 0.5 { -e.dx } else { -e.dy };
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

    for (idx, sec) in s.topology.spine.sections.iter().enumerate() {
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

    let lane_hdr_w = l.lane_hdr_w;
    let timeline_w = l.timeline_w;
    let geom = s.timeline_geometry();
    let show_hscroll = !geom.is_fit();

    let header_h = if listen_mode { 32.0 } else { 28.0 };
    let sec_h = if listen_mode { 40.0 } else { 32.0 };
    let harmony_h = if listen_mode { 30.0 } else { 26.0 };
    let hscroll_h = if show_hscroll { 14.0 } else { 0.0 };
    let hint_h = if listen_mode && s.show_key_hints {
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

    let zoom_label = if geom.is_fit() {
        "Fit".into()
    } else {
        format!("{:.0}%", geom.zoom_ratio() * 100.0)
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

    header_right = header_right
        .child(
            row()
                .items_center()
                .gap(2.0)
                .child(
                    compact_button(
                        "arr-hzoom-out",
                        "H−",
                        "Shorter lane height (Alt+Wheel)",
                    )
                    .px(6.0)
                    .on_press(|st: &mut DeskState| st.step_lane_zoom(-1)),
                )
                .child(
                    compact_button(
                        "arr-hzoom-cycle",
                        s.lane_zoom_label(),
                        "Cycle lane height: Compact (34px), Medium (52px), Tall (80px)",
                    )
                    .px(7.0)
                    .on_press(|st: &mut DeskState| st.cycle_lane_zoom()),
                )
                .child(
                    compact_button(
                        "arr-hzoom-in",
                        "H+",
                        "Taller lane height (Alt+Wheel)",
                    )
                    .px(6.0)
                    .on_press(|st: &mut DeskState| st.step_lane_zoom(1)),
                ),
        )
        .child(
            row()
                .items_center()
                .gap(2.0)
                .child(
                    compact_button("arr-zoom-out", "−", "Zoom timeline out (−)")
                        .px(7.0)
                        .help_keys(["-"])
                        .on_press(|st: &mut DeskState| st.zoom_arrangement_keyboard(0.8)),
                )
                .child(
                    compact_button(
                        "arr-zoom-reset",
                        zoom_label,
                        "Reset timeline zoom to fit entire piece (0)",
                    )
                    .help_keys(["0"])
                    .on_press(|st: &mut DeskState| st.reset_arrangement_zoom()),
                )
                .child(
                    compact_button("arr-zoom-in", "+", "Zoom timeline in (+)")
                        .px(7.0)
                        .help_keys(["+"])
                        .on_press(|st: &mut DeskState| st.zoom_arrangement_keyboard(1.25)),
                ),
        );

    let panel_header = row()
        .size(content_w, header_h)
        .items_center()
        .justify_between()
        .child(header_left)
        .child(header_right);

    // ---- 2. 40px Song Map Overview (with draggable viewport bracket when zoomed in!) ----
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
                    let t = ov.x_to_tick(d.x);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    if (d.x - d.start_x).abs() > 8.0 {
                        let t0 = snap_tick(ov.x_to_tick(d.start_x));
                        let t1 = snap_tick(ov.x_to_tick(d.x));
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
                    .help("Drag to adjust loop start")
                    .absolute((lx0 - 3.0).max(0.0), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.loop_span {
                            let ov = st.overview_geometry_for(timeline_w);
                            let dx_ticks =
                                ((d.dx as f64 / ov.px_per_beat.max(1e-6)) * CANONICAL_PPQ as f64)
                                    .round() as i64;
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
                            let ov = st.overview_geometry_for(timeline_w);
                            let dx_ticks =
                                ((d.dx as f64 / ov.px_per_beat.max(1e-6)) * CANONICAL_PPQ as f64)
                                    .round() as i64;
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

    // Visible draggable Viewport Bracket on Song Map whenever zoomed in (`zoom > 1.0`)!
    if !geom.is_fit() {
        let bx0 = overview_geom
            .beat_to_x(geom.scroll_beat)
            .clamp(0.0, (timeline_w - 18.0).max(0.0));
        let bx1 = overview_geom
            .beat_to_x(geom.scroll_beat + geom.visible_beats())
            .clamp(bx0 + 18.0, timeline_w);
        let bw = (bx1 - bx0).max(18.0);
        let init_scroll = geom.scroll_beat;
        sec_strip = sec_strip.child(
            el().key("arr-songmap-viewport-bracket")
                .size(bw, sec_h - 2.0)
                .radius(5.0)
                .fill(theme::accent_fill().alpha(0.24))
                .border(2.0, theme::accent())
                .cursor(Cursor::Grab)
                .help("Drag to pan zoomed timeline viewport")
                .absolute(bx0, 1.0)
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

    sec_strip = sec_strip.child(
        el().key("arr-sec-playhead")
            .size(2.0, sec_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.overview_playhead),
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

    // Check minimum chord cell width on screen — NEVER render cramped `< 36px` or `...` cells!
    let mut visible_cells = 0usize;
    let mut cramped_cells = 0usize;
    for (t0, t1, _) in &all_chords {
        let x0 = geom.tick_to_x(*t0);
        let x1 = geom.tick_to_x(*t1);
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
            .clip_rounded(5.0)
            .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
                handle_timeline_wheel(st, e, 0.0, timeline_w)
            })
            .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
                handle_timeline_magnify(st, e, 0.0)
            });
        for (ci, (t0, t1, sym)) in all_chords.iter().enumerate() {
            let x0 = geom.tick_to_x(*t0);
            let x1 = geom.tick_to_x(*t1);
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
            .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
                handle_timeline_wheel(st, e, 0.0, timeline_w)
            })
            .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
                handle_timeline_magnify(st, e, 0.0)
            })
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
    let lanes_area_h =
        (h - header_h - sec_h - harmony_h - hscroll_h - hint_h - inner_pad * 2.0 - v_gaps).max(80.0);
    let lane_meter_w = l.lane_meter_w;
    let group_h = if listen_mode {
        s.lane_group_height()
    } else {
        (s.lane_group_height() * 0.82).max(34.0).round()
    };
    let track_h = if listen_mode {
        s.lane_track_height()
    } else {
        (s.lane_track_height() * 0.82).max(32.0).round()
    };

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

            let grp_is_drum = s.is_drum_bus_group(group);
            let grp_body = lane_timeline_body(
                s,
                format!("grp-body-{}", group.bus_id),
                &group.track_indices,
                first_ti,
                geom,
                group_h,
                group_color,
                group_dim,
                group.mute,
                false,
                true,
                grp_is_drum,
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

                let lane_is_drum = s.is_drum_track(ti);
                let lane_body = lane_timeline_body(
                    s,
                    format!("lane-body-{ti}"),
                    &[ti],
                    ti,
                    geom,
                    track_h,
                    track_col,
                    track_dim,
                    tr.mute,
                    selected,
                    false,
                    lane_is_drum,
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

    // Optional horizontal scrollbar when zoomed in (dragging cleanly pauses Follow during playback)
    let hscroll_row = show_hscroll.then(|| {
        let total_b = geom.total_beats.max(1.0);
        let vis_b = geom.visible_beats().min(total_b);
        let thumb_w = ((vis_b / total_b) as f32 * timeline_w).clamp(28.0, timeline_w);
        let max_scroll = geom.max_scroll_beat().max(1e-6);
        let max_thumb_x = (timeline_w - thumb_w).max(0.0);
        let thumb_x = ((geom.scroll_beat / max_scroll) as f32 * max_thumb_x)
            .clamp(0.0, max_thumb_x);
        let ph_overview_x = ((s.playhead_beat() / total_b) as f32 * timeline_w)
            .clamp(0.0, (timeline_w - 2.0).max(0.0));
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
                    .clamp(28.0, timeline_w);
                let avail_px = (timeline_w - tw).max(1.0);
                match d.phase {
                    Phase::Down => {
                        let cur_thumb_x = ((g.scroll_beat / max_sb) as f32) * avail_px;
                        if d.x >= cur_thumb_x && d.x <= cur_thumb_x + tw {
                            // Dragging existing thumb relatively
                            d.data = init_scroll_beat as f32;
                        } else {
                            // Clicked track outside thumb -> center viewport on clicked beat
                            let target_beat = ((d.x / timeline_w.max(1.0)) as f64)
                                * g.total_beats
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
                    .absolute(ph_overview_x, 0.0),
            );

        row()
            .key("arr-hscroll-row")
            .size(content_w, hscroll_h)
            .items_center()
            .child(el().size(lane_hdr_w, hscroll_h))
            .child(track)
    });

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
        .child(lanes_viewport)
        .children(hscroll_row);

    if hint_h > 0.0 {
        let hint_msg = if compact {
            "Space Play · F Follow · L Loop · Drag lane to select · Double-click to Sketch · ? Shortcuts"
        } else {
            "Space Play · F Follow · L Loop · Click lane to seek · Drag to select bars · Double-click to Sketch · ? All shortcuts"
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
            let g = st.timeline_geometry_for(0.0, timeline_w);
            match d.phase {
                Phase::Down => {
                    st.select_track(primary_ti);
                    let t = g.x_to_tick(d.x);
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    // Drag on lane SELECTS bars (does NOT silently arm Loop!)
                    if (d.x - d.start_x).abs() > 8.0 {
                        let bar = st.active_meter().bar_ticks().0.max(CANONICAL_PPQ);
                        let raw0 = g.x_to_tick(d.start_x);
                        let raw1 = g.x_to_tick(d.x);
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
    if let Some(span) = s.loop_span
        && s.looping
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
    if selected && s.dock == Some(Dock::Sketch) {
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

    // Section boundary vertical rules (and subtle bar lines when zoomed in)
    for sec in &s.topology.spine.sections {
        let x = geom.tick_to_x(sec.span.start);
        if x >= 0.0 && x <= timeline_w {
            lane_body = lane_body.child(
                el().size(1.0, lane_h)
                    .fill(theme::line_strong())
                    .absolute(x, 0.0),
            );
        }
        let bar_ticks = sec.meter.bar_ticks().0.max(CANONICAL_PPQ);
        let bar_px = ((bar_ticks as f64 / CANONICAL_PPQ as f64) * geom.px_per_beat) as f32;
        if bar_px >= 24.0 {
            let mut bt = sec.span.start.0 + bar_ticks;
            while bt < sec.span.end.0 {
                let bx = geom.tick_to_x(ScoreTick(bt));
                if bx > timeline_w {
                    break;
                }
                if bx >= 0.0 {
                    lane_body = lane_body.child(
                        el().size(1.0, lane_h)
                            .fill(theme::wash(0.05))
                            .absolute(bx, 0.0),
                    );
                }
                bt += bar_ticks;
            }
        }
    }

    if is_drum {
        // Crisp GPU-vector drum hit markers stratified into High (Hats/Cymbals),
        // Mid (Snare/Clap/Tom), and Low (Kick/Sub) rows with velocity-scaled diamonds
        // and sharp attack transient stems.
        let shape = build_drum_lane_shape(s, track_indices, geom, lane_h, muted);
        lane_body = lane_body.child(
            canvas(shape)
                .size(timeline_w, lane_h)
                .absolute(0.0, 0.0),
        );
    } else {
        // Pitched / melodic lanes: zero-truncation GPU vector bars with crisp proportions
        // (`note_h = (lane_h * 0.10).clamp(2.2, 4.5)`) and pixel-bucket coalescing above 500 notes
        // so 100% of bars across all child tracks ALWAYS render truthfully!
        let shape = build_melodic_lane_shape(
            &s.timeline_clips,
            track_indices,
            geom,
            lane_h,
            color,
            dim_color,
            muted,
        );
        lane_body = lane_body.child(
            canvas(shape)
                .size(timeline_w, lane_h)
                .absolute(0.0, 0.0),
        );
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
            let px = geom.tick_to_x(sp.start);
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

    for clip in s
        .timeline_clips
        .iter()
        .filter(|c| track_indices.contains(&c.track_index))
    {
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
                    vec![
                        [x, cy - cry],
                        [x + crx, cy],
                        [x, cy + cry],
                        [x - crx, cy],
                    ],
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
pub fn collect_melodic_lane_bars(
    clips: &[crate::state::TimelineClip],
    track_indices: &[usize],
    geom: TimelineGeometry,
    lane_h: f32,
) -> Vec<MelodicBar> {
    let timeline_w = geom.width.max(1.0);
    let note_h = (lane_h * 0.10).clamp(2.2, 4.5);
    let pad_y = 4.0_f32;
    let usable_h = (lane_h - note_h - pad_y * 2.0).max(2.0);

    let mut visible: Vec<(f32, f32, f32, f32)> = Vec::new();
    for clip in clips {
        if !track_indices.contains(&clip.track_index) {
            continue;
        }
        let cx0 = geom.tick_to_x(clip.start);
        let cx1 = geom.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0));
        if cx1 < 0.0 || cx0 > timeline_w {
            continue;
        }
        let x0 = cx0.max(0.0);
        let x1 = cx1.max(cx0 + 2.0).min(timeline_w);
        if x1 > x0 {
            visible.push((x0, x1, clip.pitch_norm, clip.velocity));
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
        let row = (((1.0 - pitch_norm) * (num_rows - 1) as f32).round() as usize)
            .min(num_rows - 1);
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

fn build_melodic_lane_shape(
    clips: &[crate::state::TimelineClip],
    track_indices: &[usize],
    geom: TimelineGeometry,
    lane_h: f32,
    color: Color,
    dim_color: Color,
    muted: bool,
) -> Shape {
    let bars = collect_melodic_lane_bars(clips, track_indices, geom, lane_h);
    let base = if muted { dim_color } else { color };
    let mut shape = Shape::new();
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
    shape
}
