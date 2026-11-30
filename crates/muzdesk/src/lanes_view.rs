//! Interactive `FormSpine` arrangement timeline: spacious Listen-first landing view
//! with clickable/double-clickable section pills, harmony chord bar, click-to-seek &
//! drag-to-loop handles, wheel/pinch zoom & pan, real `PartScore` note previews,
//! quick per-track M/S, and zero-rebuild 60fps `Live` playhead & stereo meters.

use crate::state::{DeskLayout, DeskState};
use crate::theme;
use crate::view::{badge, mono, ui_text};
use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
use rune::{Color, Cursor, Drag, El, MagnifyEvent, Phase, ScrollSpec, Tx, WheelEvent, col, el, row};

pub fn arrangement_panel(s: &DeskState, l: &DeskLayout) -> El {
    let w = l.center_w;
    let h = l.arr_h;
    let compact = l.compact;
    let listen_mode = !s.panels.any_open();
    let inner_pad = l.arr_inner_pad;
    let content_w = (w - inner_pad * 2.0).max(260.0);

    let header_h = if listen_mode {
        if compact { 26.0 } else { 30.0 }
    } else if compact {
        22.0
    } else {
        24.0
    };
    let sec_h = if listen_mode {
        if compact { 24.0 } else { 28.0 }
    } else if compact {
        20.0
    } else {
        22.0
    };
    let chord_h = if listen_mode {
        if compact { 20.0 } else { 22.0 }
    } else if compact {
        17.0
    } else {
        19.0
    };
    let footer_h = if listen_mode {
        if compact { 22.0 } else { 24.0 }
    } else {
        0.0
    };
    let row_gap = if listen_mode { 4.0 } else { 2.0 };
    let v_gaps = if listen_mode { row_gap * 4.0 } else { row_gap * 3.0 };

    let lane_hdr_w = l.lane_hdr_w;
    let timeline_w = l.timeline_w;
    let total_ticks = s.total_ticks().0.max(1) as f32;
    let track_count = s.topology.tracks.len().max(1);
    let vertical_shared = s.panels.mix || s.panels.sketch;
    let lanes_area_h = (h - header_h - sec_h - chord_h - footer_h - inner_pad * 2.0 - v_gaps).max(80.0);
    let lane_h = if !vertical_shared {
        (lanes_area_h / track_count as f32).floor().clamp(36.0, 128.0)
    } else {
        (lanes_area_h / track_count as f32).floor().clamp(24.0, 56.0)
    };
    let cam = s.camera;

    let zoom_label = if (cam.zoom - 1.0).abs() < 0.05 {
        "100%".into()
    } else {
        format!("{:.0}%", cam.zoom * 100.0)
    };
    let key_lbl = s.keyboard.guide.key_label();

    let panel_header = row()
        .size(content_w, header_h)
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(if listen_mode { 8.0 } else { 6.0 })
                .child(mono(
                    if listen_mode { "ARRANGEMENT" } else { "ARRANGEMENT · FORMSPINE" },
                    if listen_mode { 10.0 } else { 9.5 },
                    700.0,
                    theme::faint(),
                ))
                .child(badge(
                    s.active_section().map(|sec| sec.id.as_str()).unwrap_or("intro"),
                    theme::accent_fill(),
                    theme::text(),
                    9.5,
                ))
                .child(badge(
                    &format!("Chord {}", s.active_chord_label()),
                    theme::surface(),
                    theme::warn(),
                    9.5,
                ))
                .children(listen_mode.then(|| badge(&key_lbl, theme::surface(), theme::dim(), 9.0)))
                .children(s.loop_span.map(|_| {
                    el().key("clear-loop-pill")
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::accent_fill())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| {
                            st.set_loop_span(None);
                            st.last_status = "Loop region cleared".into();
                        })
                        .child(mono("Loop ×", 8.5, 650.0, theme::text()))
                })),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(mono(
                    format!("{} bars · {} tracks", s.total_bars(), s.topology.tracks.len()),
                    9.0,
                    500.0,
                    theme::faint(),
                ))
                .child(
                    el().key("arr-zoom-reset")
                        .px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::surface())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.reset_arrangement_zoom())
                        .child(mono(zoom_label, 8.5, 600.0, theme::dim())),
                ),
        );

    // Section ruler (click seeks + updates SketchRoll, double-click loops section)
    let mut sec_strip = el()
        .key("arr-sec-strip")
        .size(timeline_w, sec_h)
        .fill(theme::well())
        .radius(4.0)
        .clip_rounded(4.0)
        .cursor(Cursor::Pointer)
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
                    d.data = t.0 as f32;
                    st.seek_to_tick(t);
                }
                Phase::Move => {
                    if (d.x - d.start_x).abs() > 6.0 {
                        let t0 = snap_tick(st.camera.x_to_tick(d.start_x, total, timeline_w));
                        let t1 = snap_tick(st.camera.x_to_tick(d.x, total, timeline_w));
                        let (lo, hi) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
                        if hi.0 - lo.0 >= CANONICAL_PPQ {
                            st.looping = true;
                            st.set_loop_span(Some(TickSpan { start: lo, end: hi }));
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
        let sw = (x1 - x0 - 2.0).max(8.0);
        let is_active = s.active_section().is_some_and(|a| a.id == sec.id);
        let suffix = if sec.meter.beats != 4 || sec.meter.unit != 4 {
            format!(" {}/{}", sec.meter.beats, sec.meter.unit)
        } else if matches!(sec.tempo, muz_types::TempoCurve::LinearRamp { .. }) {
            " ramp".into()
        } else {
            String::new()
        };
        sec_strip = sec_strip.child(
            row()
                .key(format!("sec-{idx}"))
                .size(sw, sec_h)
                .px(7.0)
                .items_center()
                .radius(4.0)
                .fill(if is_active {
                    theme::accent_fill()
                } else {
                    theme::surface()
                })
                .border(1.0, if is_active { theme::accent() } else { theme::line() })
                .cursor(Cursor::Pointer)
                .hover(theme::hover())
                .on_press(move |st: &mut DeskState| st.seek_to_section(idx))
                .on_double_press(move |st: &mut DeskState| st.loop_section(idx))
                .absolute(x0, 0.0)
                .child(
                    mono(
                        format!("{}{}", sec.id, suffix),
                        if listen_mode && !compact { 10.0 } else if compact { 8.5 } else { 9.5 },
                        650.0,
                        if is_active { theme::text() } else { theme::dim() },
                    )
                    .truncate(),
                ),
        );
    }

    // Draggable loop range overlay + left/right handles on section ruler
    if let Some(span) = s.loop_span {
        let lx0 = cam.tick_to_x(span.start, total_ticks, timeline_w).clamp(0.0, timeline_w);
        let lx1 = cam.tick_to_x(span.end, total_ticks, timeline_w).clamp(0.0, timeline_w);
        let lw = (lx1 - lx0).max(6.0);
        sec_strip = sec_strip
            .child(
                el().key("arr-loop-bar")
                    .size(lw, 3.5)
                    .fill(theme::playhead())
                    .absolute(lx0, 0.0),
            )
            .child(
                el().key("sel-handle-left")
                    .size(7.0, sec_h)
                    .radius(2.0)
                    .fill(theme::playhead())
                    .cursor(Cursor::ResizeColumn)
                    .absolute((lx0 - 3.0).max(0.0), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.loop_span {
                            let total = st.total_ticks().0.max(1) as f32;
                            let dx_ticks = ((d.dx / (st.camera.zoom * timeline_w.max(1.0))) * total) as i64;
                            if d.phase == Phase::Down {
                                d.data = cur.start.0 as f32;
                            } else if !d.cancelled() {
                                let raw = (d.data as i64 + dx_ticks).clamp(0, cur.end.0 - CANONICAL_PPQ);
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
                    .size(7.0, sec_h)
                    .radius(2.0)
                    .fill(theme::playhead())
                    .cursor(Cursor::ResizeColumn)
                    .absolute((lx1 - 4.0).clamp(0.0, timeline_w - 7.0), 0.0)
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        if let Some(cur) = st.loop_span {
                            let total = st.total_ticks().0.max(1) as f32;
                            let dx_ticks = ((d.dx / (st.camera.zoom * timeline_w.max(1.0))) * total) as i64;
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
                .child(mono("SECTIONS", 8.5, 650.0, theme::faint())),
        )
        .child(sec_strip);

    // Harmony chord ruler
    let mut chord_strip = el()
        .key("arr-chord-strip")
        .size(timeline_w, chord_h)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .clip_rounded(3.0);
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
    for (ci, (t0, t1, sym)) in all_chords.iter().enumerate() {
        let x0 = cam.tick_to_x(*t0, total_ticks, timeline_w);
        let x1 = cam.tick_to_x(*t1, total_ticks, timeline_w);
        if x1 < 0.0 || x0 > timeline_w {
            continue;
        }
        let cw = (x1 - x0).max(10.0);
        let chord_px = if cw < 30.0 { 1.5 } else { 4.0 };
        let chord_font = if cw < 24.0 {
            7.0
        } else if cw < 36.0 {
            7.5
        } else if listen_mode && !compact {
            9.5
        } else {
            8.5
        };
        let display_sym = if cw < 26.0 && sym.len() > 3 {
            // Musically accurate compact chord cue when zoomed far out (`Cmaj7` -> `CM7`, `Em7` -> `Em`, `D/F#` -> `D`)
            let bytes = sym.as_bytes();
            let root_len = if bytes.len() >= 2 && (bytes[1] == b'#' || bytes[1] == b'b') {
                2
            } else {
                1
            };
            let root = &sym[..root_len];
            let qual = &sym[root_len..];
            if qual.starts_with("maj7") {
                format!("{root}M7")
            } else if qual.starts_with("maj") {
                root.to_owned()
            } else if qual.starts_with('m') {
                format!("{root}m")
            } else {
                root.to_owned()
            }
        } else {
            (*sym).to_owned()
        };
        chord_strip = chord_strip.child(
            row()
                .key(format!("ch-{ci}"))
                .size(cw, chord_h)
                .px(chord_px)
                .items_center()
                .border(1.0, theme::line())
                .absolute(x0, 0.0)
                .child(mono(display_sym, chord_font, 600.0, theme::warn()).truncate()),
        );
    }
    chord_strip = chord_strip.child(
        el().key("arr-chord-playhead")
            .size(2.0, chord_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.arr_playhead),
    );

    let chord_row = row()
        .size(content_w, chord_h)
        .child(
            row()
                .size(lane_hdr_w, chord_h)
                .px(8.0)
                .items_center()
                .child(mono("HARMONY", 8.5, 650.0, theme::faint())),
        )
        .child(chord_strip);

    // Track lanes (scrollable if piece has many tracks so lanes never crush)
    let lane_meter_w = l.lane_meter_w;
    let total_lanes_h = lane_h * track_count as f32;
    let mut lanes_col = col()
        .key("arr-lanes-col")
        .size(content_w, total_lanes_h)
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

    for (ti, tr) in s.topology.tracks.iter().enumerate() {
        let selected = s.selected_track == ti;
        let col_track = theme::track(ti);
        let dev_sub = s
            .strips
            .get(ti)
            .map(|st| st.device_label.as_str())
            .unwrap_or("");

        let ms_btn = |lbl: &str, active: bool, active_col: Color, is_mute: bool| {
            el().key(format!("lane-{lbl}-{ti}"))
                .size(18.0, 17.0)
                .radius(3.0)
                .center()
                .fill(if active { active_col } else { theme::raised() })
                .cursor(Cursor::Pointer)
                .hover(theme::hover())
                .on_press(move |st: &mut DeskState| {
                    if is_mute {
                        st.toggle_mute(ti);
                    } else {
                        st.toggle_solo(ti);
                    }
                })
                .child(mono(
                    lbl,
                    8.0,
                    700.0,
                    if active { theme::well() } else { theme::dim() },
                ))
        };

        let stereo_meter = if let (Some(bl), Some(br)) = (s.live.lane_l.get(ti), s.live.lane_r.get(ti)) {
            col()
                .size(lane_meter_w, 9.0)
                .gap(1.5)
                .child(bl.horizontal_el(lane_meter_w, 3.5, theme::well()))
                .child(br.horizontal_el(lane_meter_w, 3.5, theme::well()))
        } else {
            el().size(lane_meter_w, 9.0)
        };

        let show_sub = lane_h >= 46.0 && !dev_sub.is_empty();
        let track_title = col()
            .min_w(0.0)
            .grow(1.0)
            .gap(1.0)
            .child(
                ui_text(
                    &tr.track_id,
                    if listen_mode && !compact { 11.5 } else if compact { 9.5 } else { 10.5 },
                    if selected { 650.0 } else { 540.0 },
                    if selected { theme::text() } else { theme::dim() },
                )
                .min_w(0.0)
                .truncate(),
            )
            .children(show_sub.then(|| {
                mono(dev_sub, 8.0, 480.0, theme::faint())
                    .min_w(0.0)
                    .truncate()
            }));

        let lane_header = row()
            .key(format!("lane-hdr-{ti}"))
            .size(lane_hdr_w, lane_h)
            .px(7.0)
            .gap(6.0)
            .items_center()
            .justify_between()
            .fill(if selected { theme::surface() } else { theme::panel() })
            .border(1.0, theme::line())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.select_track(ti))
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        el().size(3.5, (lane_h - 12.0).max(10.0))
                            .radius(2.0)
                            .fill(if tr.mute { theme::track_dim(ti) } else { col_track }),
                    )
                    .child(track_title),
            )
            .child(
                row()
                    .items_center()
                    .gap(4.0)
                    .child(stereo_meter)
                    .child(ms_btn("M", tr.mute, theme::bad(), true))
                    .child(ms_btn("S", tr.solo, theme::warn(), false)),
            );

        // Timeline clips + loop overlay + section rules + live playhead
        let mut lane_body = el()
            .key(format!("lane-body-{ti}"))
            .size(timeline_w, lane_h)
            .fill(if ti % 2 == 0 {
                theme::well()
            } else {
                theme::bg()
            })
            .border(1.0, theme::line())
            .clip_rounded(3.0)
            .cursor(Cursor::Pointer)
            .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                let total = st.total_ticks().0.max(1) as f32;
                match d.phase {
                    Phase::Down => {
                        st.select_track(ti);
                        let t = st.camera.x_to_tick(d.x, total, timeline_w);
                        st.seek_to_tick(t);
                    }
                    Phase::Move => {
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
                                st.looping = true;
                                st.set_loop_span(Some(TickSpan { start: lo, end: hi }));
                            }
                        }
                    }
                    Phase::Up => {}
                }
            });

        // Subtle pitch-register horizontal guides when lanes have generous vertical height
        if lane_h >= 84.0 {
            for frac in [0.25_f32, 0.5, 0.75] {
                lane_body = lane_body.child(
                    el().size(timeline_w, 1.0)
                        .fill(theme::wash(if (frac - 0.5).abs() < 0.01 { 0.045 } else { 0.022 }))
                        .absolute(0.0, (lane_h * frac).round()),
                );
            }
        } else if lane_h >= 46.0 {
            lane_body = lane_body.child(
                el().size(timeline_w, 1.0)
                    .fill(theme::wash(0.035))
                    .absolute(0.0, (lane_h * 0.5).round()),
            );
        }

        // Loop span tint
        if let Some(span) = s.loop_span {
            let lx0 = cam.tick_to_x(span.start, total_ticks, timeline_w);
            let lx1 = cam.tick_to_x(span.end, total_ticks, timeline_w);
            if lx1 > 0.0 && lx0 < timeline_w {
                lane_body = lane_body.child(
                    el().size((lx1 - lx0).max(2.0), lane_h)
                        .fill(theme::wash(0.05))
                        .absolute(lx0, 0.0),
                );
            }
        }

        // Active sketch window highlight ONLY while Sketch Roll is open
        if selected && s.panels.sketch {
            let sx0 = cam.tick_to_x(s.sketch.span.start, total_ticks, timeline_w);
            let sx1 = cam.tick_to_x(s.sketch.span.end, total_ticks, timeline_w);
            if sx1 > 0.0 && sx0 < timeline_w {
                lane_body = lane_body.child(
                    el().size((sx1 - sx0).max(4.0), lane_h)
                        .fill(theme::wash(0.07))
                        .border(1.0, theme::accent())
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

        // Real PartScore clips for this track
        for clip in s.timeline_clips.iter().filter(|c| c.track_index == ti) {
            let cx0 = cam.tick_to_x(clip.start, total_ticks, timeline_w);
            let cx1 = cam.tick_to_x(ScoreTick(clip.start.0 + clip.dur.0), total_ticks, timeline_w);
            if cx1 < 0.0 || cx0 > timeline_w {
                continue;
            }
            let cw = (cx1 - cx0).max(3.5);
            let note_h = (lane_h * 0.20).clamp(4.0, 9.0);
            let pad_y = if lane_h >= 46.0 { 6.0 } else { 3.0 };
            let ny = pad_y + (1.0 - clip.pitch_norm) * (lane_h - note_h - pad_y * 2.0).max(2.0);
            lane_body = lane_body.child(
                el().size(cw, note_h)
                    .radius(2.0)
                    .fill(if tr.mute {
                        theme::track_dim(ti)
                    } else {
                        col_track
                    })
                    .opacity(0.45 + 0.50 * clip.velocity)
                    .absolute(cx0, ny),
            );
        }

        // Live 60fps playhead
        lane_body = lane_body.child(
            el().key(format!("lane-ph-{ti}"))
                .size(2.0, lane_h)
                .fill(theme::playhead())
                .absolute(0.0, 0.0)
                .live_offset(&s.live.arr_playhead),
        );

        lanes_col = lanes_col.child(
            row()
                .size(content_w, lane_h)
                .child(lane_header)
                .child(lane_body),
        );
    }

    let lanes_viewport = el()
        .key("arr-lanes-scroll")
        .size(content_w, lanes_area_h)
        .scroll(ScrollSpec { stick_bottom: false })
        .child(lanes_col);

    let mut panel = col()
        .key("arr-panel")
        .size(w, h)
        .padding(inner_pad)
        .gap(row_gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(panel_header)
        .child(sec_row)
        .child(chord_row)
        .child(lanes_viewport);

    if listen_mode {
        let hints = if compact {
            "Space Play · L Loop · [ ] Section · 2 Mix · 3 Sketch · 4 Keys · 5 Source · 6 Review"
        } else {
            "Space Play/Pause  ·  Click lane to seek  ·  Double-click section to loop  ·  [ / ] Sections  ·  2 Mix  3 Sketch  4 Keys  5 Source  6 Review  ·  Ctrl+K Switch"
        };
        panel = panel.child(
            row()
                .key("arr-listen-footer")
                .size(content_w, footer_h)
                .px(4.0)
                .items_center()
                .justify_between()
                .child(
                    mono(&s.last_status, 8.5, 500.0, theme::dim())
                        .max_w(content_w * 0.38)
                        .truncate(),
                )
                .child(mono(hints, 8.5, 480.0, theme::faint()).truncate()),
        );
    }

    panel
}
