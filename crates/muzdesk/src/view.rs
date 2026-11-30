//! Responsive native `rune` UI for `mz desk` supporting both desktop (`1680x980`)
//! and compact laptop (`1280x800`) viewports with zero overlapping labels.

use crate::state::{AbxSide, DeskState, DockMode, RailTab, StripInfo};
use crate::theme;
use muz_kb::ui::{StripBindings, StripOptions, view_strip};
use muz_proto::SketchCoordinateSpace;
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, ScoreTick};
use rune::{Color, Cursor, Cx, El, TextStyle, col, el, row, text};

fn ui_text(s: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(s.into())
        .font(TextStyle::new(size, weight))
        .color(color)
}

fn mono(s: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(s.into())
        .font(TextStyle::new(size, weight).mono())
        .color(color)
}

fn pill(fill: Color, border: Color) -> El {
    row()
        .items_center()
        .gap(5.0)
        .px(7.0)
        .h(22.0)
        .radius(5.0)
        .fill(fill)
        .border(1.0, border)
}

fn badge(label: &str, fill: Color, fg: Color, size: f32) -> El {
    el().px(5.0)
        .py(2.0)
        .radius(4.0)
        .fill(fill)
        .child(mono(label, size, 650.0, fg))
}

fn dot(size: f32, color: Color) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

/// Top-level `rune` view for `mz desk`.
pub fn desk_view(s: &DeskState, _cx: &mut Cx<DeskState>) -> El {
    let (vw, vh) = s.viewport;
    let compact = vw < 1420.0 || vh < 860.0;
    let bar_h = if compact { 40.0 } else { 44.0 };
    let pad = if compact { 6.0 } else { 8.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let rail_w = if compact { 318.0 } else { 392.0 };
    let body_h = (vh - bar_h - pad * 2.0).max(320.0);
    let center_w = (vw - rail_w - pad * 2.0 - gap).max(560.0);

    // Compute exact panel heights inside Center Workspace so nothing ever overflows.
    let kb_h = if compact { 92.0 } else { 104.0 };
    let remaining = (body_h - kb_h - gap * 3.0).max(300.0);
    let arr_h = (remaining * 0.33).round();
    let sketch_h = (remaining * 0.36).round();
    let dock_h = (remaining - arr_h - sketch_h).max(160.0);

    let center_col = col()
        .key("center-col")
        .size(center_w, body_h)
        .gap(gap)
        .child(arrangement_panel(s, center_w, arr_h, compact))
        .child(sketch_panel(s, center_w, sketch_h, compact))
        .child(mixer_dock_panel(s, center_w, dock_h, compact))
        .child(keyboard_panel(s, center_w, kb_h, compact));

    let rail_col = collab_rail(s, rail_w, body_h, compact);

    col()
        .key("desk-root")
        .size(vw, vh)
        .fill(theme::bg())
        .child(top_transport_bar(s, vw, bar_h, compact))
        .child(
            row()
                .key("desk-body")
                .size(vw, vh - bar_h)
                .padding(pad)
                .gap(gap)
                .child(center_col)
                .child(rail_col),
        )
}

// ============================================================================
// 1. Top Transport & Revision Bar
// ============================================================================

fn top_transport_bar(s: &DeskState, vw: f32, h: f32, compact: bool) -> El {
    let meter = s.active_meter();
    let key_lbl = s.keyboard.guide.key_label();
    let secs = s.playhead_seconds().0;
    let bar_beat = s.playhead_bar_beat();
    let tempo_lbl = s.active_tempo_label();

    let brand = row()
        .items_center()
        .gap(6.0)
        .child(
            el().px(7.0)
                .py(3.0)
                .radius(5.0)
                .fill(theme::accent_fill())
                .border(1.0, theme::accent())
                .child(mono("mz desk", if compact { 10.5 } else { 11.5 }, 700.0, theme::text())),
        )
        .child(ui_text(
            &s.topology.piece_name,
            if compact { 12.5 } else { 14.0 },
            680.0,
            theme::text(),
        ))
        .child(badge(&key_lbl, theme::surface(), theme::dim(), 9.5));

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
    .on_press(|st: &mut DeskState| {
        st.playing = !st.playing;
    })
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
    .on_press(|st: &mut DeskState| {
        st.looping = !st.looping;
    })
    .child(mono("LOOP", 9.5, 650.0, theme::text()));

    let clock_box = row()
        .items_center()
        .gap(8.0)
        .px(8.0)
        .h(24.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .child(mono(bar_beat, if compact { 11.5 } else { 12.5 }, 700.0, theme::playhead()))
        .child(el().size(1.0, 12.0).fill(theme::line()))
        .child(mono(format!("{secs:.2}s"), if compact { 10.5 } else { 11.5 }, 550.0, theme::dim()));

    let meter_tempo = pill(theme::surface(), theme::line())
        .child(mono(format!("{}/{}", meter.beats, meter.unit), 10.0, 650.0, theme::text()))
        .child(el().size(1.0, 11.0).fill(theme::line()))
        .child(mono(tempo_lbl, 10.0, 560.0, theme::dim()));

    let left_group = row()
        .items_center()
        .gap(if compact { 6.0 } else { 10.0 })
        .child(brand)
        .child(el().size(1.0, 18.0).fill(theme::line()))
        .child(play_btn)
        .child(loop_btn)
        .child(clock_box)
        .child(meter_tempo);

    // Right side: silent indicator, revision/lease badge, and A/B/X blind switcher
    let mut right_group = row()
        .items_center()
        .gap(if compact { 5.0 } else { 8.0 });

    if s.silent {
        right_group = right_group.child(
            pill(theme::silent_pill(), theme::silent_ink())
                .child(dot(5.5, theme::silent_ink()))
                .child(mono("silent (no audio)", if compact { 9.0 } else { 9.5 }, 650.0, theme::silent_ink())),
        );
    }

    right_group = right_group.child(
        pill(theme::surface(), theme::line())
            .child(dot(5.5, theme::ok()))
            .child(mono(
                format!("rev {} · {}", s.revision, s.lease_status),
                if compact { 9.0 } else { 9.5 },
                560.0,
                theme::dim(),
            )),
    );

    let abx_btn = |side: AbxSide| {
        let active = s.abx.active == side;
        el().key(format!("abx-{}", side.label()))
            .size(22.0, 20.0)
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
                9.5,
                700.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let reveal_btn = el()
        .key("abx-reveal")
        .px(6.0)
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
            9.0,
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
        .border(1.0, theme::line())
        .child(mono("ABX", 9.0, 650.0, theme::faint()))
        .child(abx_btn(AbxSide::A))
        .child(abx_btn(AbxSide::B))
        .child(abx_btn(AbxSide::X))
        .child(reveal_btn);

    right_group = right_group.child(abx_group);

    row()
        .key("top-bar")
        .size(vw, h)
        .px(if compact { 8.0 } else { 12.0 })
        .items_center()
        .justify_between()
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(left_group)
        .child(right_group)
}

// ============================================================================
// 2. FormSpine Arrangement Timeline
// ============================================================================

fn arrangement_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let header_h = if compact { 22.0 } else { 24.0 };
    let sec_h = if compact { 19.0 } else { 21.0 };
    let chord_h = if compact { 17.0 } else { 19.0 };
    let inner_pad = 6.0;
    let lane_hdr_w = if compact { 140.0 } else { 154.0 };
    let timeline_w = (w - inner_pad * 2.0 - lane_hdr_w).max(200.0);
    let total_ticks = s.total_ticks().0.max(1) as f32;
    let track_count = s.topology.tracks.len().max(1);
    let lanes_area_h = (h - header_h - sec_h - chord_h - inner_pad * 2.0 - 4.0).max(80.0);
    let lane_h = (lanes_area_h / track_count as f32).floor().max(18.0);
    let playhead_x = ((s.playhead_tick().0 as f32 / total_ticks) * timeline_w).clamp(0.0, timeline_w - 2.0);

    let panel_header = row()
        .size(w - inner_pad * 2.0, header_h)
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(8.0)
                .child(mono("ARRANGEMENT · FORMSPINE", 9.5, 700.0, theme::faint()))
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
                )),
        )
        .child(mono(
            format!("24 bars · {} tracks · 960k PPQ", s.topology.tracks.len()),
            9.5,
            500.0,
            theme::faint(),
        ));

    // Section ruler
    let mut sec_strip = el()
        .size(timeline_w, sec_h)
        .fill(theme::well())
        .radius(3.0);
    for (idx, sec) in s.topology.spine.sections.iter().enumerate() {
        let x0 = (sec.span.start.0 as f32 / total_ticks) * timeline_w;
        let x1 = (sec.span.end.0 as f32 / total_ticks) * timeline_w;
        let sw = (x1 - x0 - 1.5).max(8.0);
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
                .px(5.0)
                .items_center()
                .radius(3.0)
                .fill(if is_active {
                    theme::accent_fill()
                } else {
                    theme::surface()
                })
                .border(1.0, if is_active { theme::accent() } else { theme::line() })
                .absolute(x0, 0.0)
                .child(
                    mono(
                        format!("{}{}", sec.id, suffix),
                        if compact { 8.5 } else { 9.5 },
                        650.0,
                        if is_active { theme::text() } else { theme::dim() },
                    )
                    .truncate(),
                ),
        );
    }
    sec_strip = sec_strip.child(
        el().size(2.0, sec_h)
            .fill(theme::playhead())
            .absolute(playhead_x, 0.0),
    );

    let sec_row = row()
        .size(w - inner_pad * 2.0, sec_h)
        .child(
            row()
                .size(lane_hdr_w, sec_h)
                .px(6.0)
                .items_center()
                .child(mono("SECTIONS", 8.5, 650.0, theme::faint())),
        )
        .child(sec_strip);

    // Chord ruler
    let mut chord_strip = el()
        .size(timeline_w, chord_h)
        .fill(theme::bg())
        .border(1.0, theme::line());
    let mut all_chords: Vec<(ScoreTick, ScoreTick, &str)> = Vec::new();
    for sec in &s.topology.spine.sections {
        for (i, (tick, ch)) in sec.harmony.iter().enumerate() {
            let end = sec
                .harmony
                .get(i + 1)
                .map(|(t, _)| *t)
                .unwrap_or(sec.span.end);
            all_chords.push((*tick, end, ch.symbol.as_str()));
        }
    }
    for (ci, (t0, t1, sym)) in all_chords.iter().enumerate() {
        let x0 = (t0.0 as f32 / total_ticks) * timeline_w;
        let x1 = (t1.0 as f32 / total_ticks) * timeline_w;
        let cw = (x1 - x0).max(10.0);
        chord_strip = chord_strip.child(
            row()
                .key(format!("ch-{ci}"))
                .size(cw, chord_h)
                .px(4.0)
                .items_center()
                .border(1.0, theme::line())
                .absolute(x0, 0.0)
                .child(
                    mono(
                        *sym,
                        if compact { 8.5 } else { 9.0 },
                        600.0,
                        theme::warn(),
                    )
                    .truncate(),
                ),
        );
    }
    chord_strip = chord_strip.child(
        el().size(2.0, chord_h)
            .fill(theme::playhead())
            .absolute(playhead_x, 0.0),
    );

    let chord_row = row()
        .size(w - inner_pad * 2.0, chord_h)
        .child(
            row()
                .size(lane_hdr_w, chord_h)
                .px(6.0)
                .items_center()
                .child(mono("HARMONY", 8.5, 650.0, theme::faint())),
        )
        .child(chord_strip);

    // Track lanes
    let mut lanes_col = col().size(w - inner_pad * 2.0, lane_h * track_count as f32);
    for (ti, tr) in s.topology.tracks.iter().enumerate() {
        let selected = s.selected_track == ti;
        let col_track = theme::track(ti);
        let peak_l = s.telemetry.strip_peak_l.get(ti).copied().unwrap_or(0.0).clamp(0.0, 1.0);
        let peak_r = s.telemetry.strip_peak_r.get(ti).copied().unwrap_or(0.0).clamp(0.0, 1.0);

        let ms_btn = |lbl: &str, active: bool, active_col: Color, is_mute: bool| {
            el().key(format!("lane-{lbl}-{ti}"))
                .size(16.0, 15.0)
                .radius(3.0)
                .center()
                .fill(if active { active_col } else { theme::raised() })
                .cursor(Cursor::Pointer)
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

        let meter_w = if compact { 20.0 } else { 30.0 };
        let stereo_meter = col()
            .size(meter_w, 9.0)
            .gap(1.5)
            .child(
                el().size(meter_w, 3.5)
                    .radius(1.5)
                    .fill(theme::well())
                    .child(
                        el().size((meter_w * peak_l).max(2.0), 3.5)
                            .radius(1.5)
                            .fill(if peak_l > 0.85 { theme::warn() } else { theme::ok() }),
                    ),
            )
            .child(
                el().size(meter_w, 3.5)
                    .radius(1.5)
                    .fill(theme::well())
                    .child(
                        el().size((meter_w * peak_r).max(2.0), 3.5)
                            .radius(1.5)
                            .fill(if peak_r > 0.85 { theme::warn() } else { theme::ok() }),
                    ),
            );

        let lane_header = row()
            .key(format!("lane-hdr-{ti}"))
            .size(lane_hdr_w, lane_h)
            .px(5.0)
            .gap(4.0)
            .items_center()
            .justify_between()
            .fill(if selected { theme::surface() } else { theme::panel() })
            .border(1.0, theme::line())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.selected_track = ti)
            .child(
                row()
                    .items_center()
                    .gap(4.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .child(el().size(3.0, (lane_h - 8.0).max(8.0)).radius(1.5).fill(col_track))
                    .child(
                        ui_text(
                            &tr.track_id,
                            if compact { 9.5 } else { 10.5 },
                            if selected { 650.0 } else { 520.0 },
                            if selected { theme::text() } else { theme::dim() },
                        )
                        .min_w(0.0)
                        .truncate(),
                    ),
            )
            .child(
                row()
                    .items_center()
                    .gap(3.0)
                    .child(stereo_meter)
                    .child(ms_btn("M", tr.mute, theme::bad(), true))
                    .child(ms_btn("S", tr.solo, theme::warn(), false)),
            );

        // Timeline clips + section lines + playhead
        let mut lane_body = el()
            .size(timeline_w, lane_h)
            .fill(if ti % 2 == 0 {
                theme::well()
            } else {
                theme::bg()
            })
            .border(1.0, theme::line());

        // Highlight active sketch window on selected track
        if selected {
            let sx0 = (s.sketch.span.start.0 as f32 / total_ticks) * timeline_w;
            let sx1 = (s.sketch.span.end.0 as f32 / total_ticks) * timeline_w;
            lane_body = lane_body.child(
                el().size((sx1 - sx0).max(4.0), lane_h)
                    .fill(theme::wash(0.07))
                    .border(1.0, theme::accent())
                    .absolute(sx0, 0.0),
            );
        }

        // Section boundary vertical rules
        for sec in &s.topology.spine.sections {
            let x = (sec.span.start.0 as f32 / total_ticks) * timeline_w;
            lane_body = lane_body.child(
                el().size(1.0, lane_h)
                    .fill(theme::line_strong())
                    .absolute(x, 0.0),
            );
        }

        // Clips for this track
        for clip in s.timeline_clips.iter().filter(|c| c.track_index == ti) {
            let cx0 = (clip.start.0 as f32 / total_ticks) * timeline_w;
            let cw = ((clip.dur.0 as f32 / total_ticks) * timeline_w).max(3.0);
            let note_h = (lane_h * 0.24).clamp(4.0, 7.0);
            let ny = 3.0 + (1.0 - clip.pitch_norm) * (lane_h - note_h - 6.0).max(2.0);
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

        // Playhead line
        lane_body = lane_body.child(
            el().size(2.0, lane_h)
                .fill(theme::playhead())
                .absolute(playhead_x, 0.0),
        );

        lanes_col = lanes_col.child(row().size(w - inner_pad * 2.0, lane_h).child(lane_header).child(lane_body));
    }

    col()
        .key("arr-panel")
        .size(w, h)
        .padding(inner_pad)
        .gap(2.0)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(panel_header)
        .child(sec_row)
        .child(chord_row)
        .child(lanes_col)
}

// ============================================================================
// 3. `muz-sketch` Harmonic Roll Panel
// ============================================================================

fn sketch_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 6.0;
    let header_h = if compact { 24.0 } else { 26.0 };
    let gutter_w = if compact { 78.0 } else { 90.0 };
    let grid_w = (w - pad * 2.0 - gutter_w).max(220.0);
    let grid_h = (h - pad * 2.0 - header_h - 4.0).max(90.0);
    let row_count = if compact { 10usize } else { 12usize };
    let row_h = (grid_h / row_count as f32).floor().max(12.0);
    let actual_grid_h = row_h * row_count as f32;

    let space_pill = |space: SketchCoordinateSpace, lbl: &str| {
        let active = s.sketch.space == space;
        el().key(format!("sketch-space-{lbl}"))
            .px(7.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(if active {
                theme::accent()
            } else {
                theme::raised()
            })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.switch_sketch_space(space))
            .child(mono(
                lbl,
                if compact { 8.5 } else { 9.5 },
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let sustain_count = s.sketch.incoming_sustains.len();
    let policy_str = match s.sketch.boundary_policy {
        BoundaryPolicy::ForbidCrossingSustains => "Forbid",
        BoundaryPolicy::ClipIncomingSustainsAtStart => "Clip",
    };

    let header = row()
        .size(w - pad * 2.0, header_h)
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(mono("SKETCH ROLL", 9.5, 700.0, theme::faint()))
                .child(ui_text(
                    format!(
                        "{} · {}",
                        s.sketch.part_id,
                        s.sketch.occurrence.0.join(".")
                    ),
                    if compact { 10.0 } else { 11.0 },
                    620.0,
                    theme::text(),
                ))
                .child(space_pill(SketchCoordinateSpace::Chromatic, "Chromatic"))
                .child(space_pill(SketchCoordinateSpace::ScaleDegree, "ScaleDegree"))
                .child(space_pill(SketchCoordinateSpace::ChordDegree, "ChordDegree")),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(badge(
                    &format!("Snap {}", s.sketch.grid.label()),
                    theme::surface(),
                    theme::dim(),
                    9.0,
                ))
                .child(badge(
                    &format!("{sustain_count} sustain · {policy_str}"),
                    theme::warn_fill(),
                    theme::warn(),
                    9.0,
                ))
                .child(badge("Cmaj7 | D6", theme::surface(), theme::accent(), 9.0)),
        );

    let rows = s.sketch.describe_rows(s.sketch.span.start, row_count);
    let mut gutter = col().size(gutter_w, actual_grid_h);
    let mut canvas = el()
        .size(grid_w, actual_grid_h)
        .fill(theme::well())
        .border(1.0, theme::line());

    for (ri, rd) in rows.iter().enumerate() {
        let ry = ri as f32 * row_h;
        let row_bg = if rd.is_root {
            theme::accent_fill()
        } else if rd.is_chord_tone {
            theme::surface()
        } else if rd.is_black_key {
            theme::well()
        } else {
            theme::bg()
        };

        gutter = gutter.child(
            row()
                .size(gutter_w, row_h)
                .px(5.0)
                .items_center()
                .justify_between()
                .fill(row_bg)
                .border(1.0, theme::line())
                .child(
                    mono(
                        &rd.label,
                        if compact { 8.5 } else { 9.0 },
                        if rd.is_root { 700.0 } else { 520.0 },
                        if rd.is_root {
                            theme::text()
                        } else if rd.is_chord_tone {
                            theme::dim()
                        } else {
                            theme::faint()
                        },
                    )
                    .truncate(),
                )
                .child(if rd.is_root {
                    dot(5.0, theme::warn())
                } else if rd.is_chord_tone {
                    dot(4.0, theme::accent())
                } else {
                    el().size(4.0, 4.0)
                }),
        );

        canvas = canvas.child(
            el().size(grid_w, row_h)
                .fill(if rd.is_root {
                    theme::wash(0.05)
                } else if ri % 2 == 0 {
                    theme::wash(0.015)
                } else {
                    theme::shade(0.0)
                })
                .border(1.0, theme::line())
                .absolute(0.0, ry),
        );
    }

    // Beat and bar vertical grid lines (span = 2 bars of 4/4 = 8 beats)
    let span_ticks = (s.sketch.span.end.0 - s.sketch.span.start.0).max(1) as f32;
    let total_beats = (span_ticks / CANONICAL_PPQ as f32).round() as usize;
    for b in 0..=total_beats {
        let bx = ((b as f32 * CANONICAL_PPQ as f32) / span_ticks) * grid_w;
        let is_bar = b % 4 == 0;
        canvas = canvas.child(
            el().size(if is_bar { 1.5 } else { 1.0 }, actual_grid_h)
                .fill(if is_bar {
                    theme::line_strong()
                } else {
                    theme::line()
                })
                .absolute(bx, 0.0),
        );
    }

    // Chord change divider label at bar 2
    if total_beats >= 8 {
        let bar2_x = grid_w * 0.5;
        canvas = canvas.child(
            badge("Cmaj7", theme::surface(), theme::warn(), 8.5).absolute(6.0, 3.0),
        );
        canvas = canvas.child(
            badge("D6", theme::surface(), theme::warn(), 8.5).absolute(bar2_x + 6.0, 3.0),
        );
    }

    // Incoming sustain left-edge boundary markers
    for sus in &s.sketch.incoming_sustains {
        if let Some((ri, _)) = rows
            .iter()
            .enumerate()
            .min_by_key(|(_, rd)| (rd.midi_hint - sus.pitch_midi).abs().round() as i32)
        {
            let ry = ri as f32 * row_h + 2.0;
            let tail_ticks = (sus.ends_at.0 - s.sketch.span.start.0).max(CANONICAL_PPQ / 4) as f32;
            let tail_w = ((tail_ticks / span_ticks) * grid_w).clamp(18.0, grid_w * 0.25);
            canvas = canvas.child(
                row()
                    .size(tail_w, (row_h - 4.0).max(8.0))
                    .px(4.0)
                    .items_center()
                    .radius(3.0)
                    .fill(theme::warn_fill())
                    .border(1.0, theme::warn())
                    .absolute(1.0, ry)
                    .child(mono(
                        format!("-> {}", sus.label),
                        8.0,
                        650.0,
                        theme::warn(),
                    )),
            );
        }
    }

    // Paint sketch notes mapped to closest displayed row
    for note in &s.sketch.notes {
        let midi = s.sketch.resolve_note_midi(note).unwrap_or(64.0);
        let Some((ri, _)) = rows
            .iter()
            .enumerate()
            .min_by_key(|(_, rd)| (rd.midi_hint - midi).abs().round() as i32)
        else {
            continue;
        };
        let nx = ((note.atom.at.0 - s.sketch.span.start.0) as f32 / span_ticks) * grid_w;
        let nw = ((note.atom.dur.0 as f32 / span_ticks) * grid_w).max(20.0);
        let ny = ri as f32 * row_h + 1.5;
        let nh = (row_h - 3.0).max(9.0);
        let note_col = if note.selected {
            theme::playhead()
        } else {
            theme::track(s.selected_track)
        };
        let label = s.sketch.note_label(note);
        let vel_pct = (note.atom.velocity * 100.0).round() as u32;

        canvas = canvas.child(
            row()
                .key(format!("snote-{}", note.id))
                .size(nw, nh)
                .px(4.0)
                .items_center()
                .justify_between()
                .radius(3.0)
                .fill(note_col)
                .opacity(0.60 + 0.40 * note.atom.velocity)
                .border(1.0, if note.selected { theme::text() } else { theme::shade(0.35) })
                .absolute(nx, ny)
                .child(mono(
                    label,
                    if compact { 8.0 } else { 8.5 },
                    700.0,
                    theme::well(),
                ))
                .child(if nw >= 48.0 {
                    mono(format!("{vel_pct}"), 7.5, 600.0, theme::well())
                } else {
                    el().size(0.0, 0.0)
                }),
        );
    }

    // Playhead inside sketch window if in range
    let ph = s.playhead_tick().0;
    if ph >= s.sketch.span.start.0 && ph <= s.sketch.span.end.0 {
        let px = ((ph - s.sketch.span.start.0) as f32 / span_ticks) * grid_w;
        canvas = canvas.child(
            el().size(2.0, actual_grid_h)
                .fill(theme::playhead())
                .absolute(px, 0.0),
        );
    }

    col()
        .key("sketch-panel")
        .size(w, h)
        .padding(pad)
        .gap(4.0)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(header)
        .child(
            row()
                .size(w - pad * 2.0, actual_grid_h)
                .child(gutter)
                .child(canvas),
        )
}

// ============================================================================
// 4. Signal-Flow DAG / Channel-Strip Mixer Dock
// ============================================================================

fn mixer_dock_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 6.0;
    let header_h = if compact { 24.0 } else { 26.0 };
    let body_w = w - pad * 2.0;
    let body_h = (h - pad * 2.0 - header_h - 4.0).max(110.0);

    let mode_btn = |mode: DockMode, lbl: &str| {
        let active = s.dock_mode == mode;
        el().key(format!("dock-mode-{lbl}"))
            .px(7.0)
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

    let cpu_pct = s.telemetry.cpu_load_permille as f32 / 10.0;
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
                .gap(8.0)
                .child(mono(
                    format!("CPU {cpu_pct:.1}% · {}Hz · 0 xruns", s.telemetry.sample_rate),
                    9.0,
                    520.0,
                    theme::faint(),
                ))
                .child(badge("Master -9.4 LUFS · -1.3 dBTP", theme::ok_fill(), theme::ok(), 9.0)),
        );

    let content = match s.dock_mode {
        DockMode::ChannelStrips => {
            let count = s.strips.len().max(1);
            let gap = if compact { 4.0 } else { 6.0 };
            let strip_w = ((body_w - gap * (count - 1) as f32) / count as f32).floor().max(90.0);
            let mut strips_row = row().size(body_w, body_h).gap(gap);
            for (idx, strip) in s.strips.iter().enumerate() {
                strips_row = strips_row.child(channel_strip_card(s, strip, idx, strip_w, body_h, compact));
            }
            strips_row
        }
        DockMode::SignalFlow => signal_flow_view(s, body_w, body_h, compact),
    };

    col()
        .key("mixer-dock")
        .size(w, h)
        .padding(pad)
        .gap(4.0)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(header)
        .child(content)
}

fn channel_strip_card(
    s: &DeskState,
    strip: &StripInfo,
    idx: usize,
    w: f32,
    h: f32,
    compact: bool,
) -> El {
    let accent = if strip.is_bus {
        theme::accent()
    } else {
        theme::track(idx)
    };
    let (h_bg, h_fg, h_lbl) = theme::horizon_colors(&strip.horizon);
    let (peak_l, peak_r) = match strip.telemetry_index {
        Some(ti) => (
            s.telemetry.strip_peak_l.get(ti).copied().unwrap_or(0.0).clamp(0.0, 1.0),
            s.telemetry.strip_peak_r.get(ti).copied().unwrap_or(0.0).clamp(0.0, 1.0),
        ),
        None => (
            s.telemetry.master_peak_l.clamp(0.0, 1.0),
            s.telemetry.master_peak_r.clamp(0.0, 1.0),
        ),
    };

    let fader_norm = ((strip.gain_db + 24.0) / 30.0).clamp(0.05, 1.0);
    let inner_w = (w - 12.0).max(60.0);
    let fader_h = if compact { 44.0 } else { 66.0 };

    let mut params_col = col().w(inner_w).gap(if compact { 3.0 } else { 4.0 });
    for p in strip.params.iter().take(2) {
        let fill_w = (inner_w * p.normalized.clamp(0.05, 1.0)).max(4.0);
        params_col = params_col.child(
            col()
                .w(inner_w)
                .gap(1.5)
                .child(
                    row()
                        .w(inner_w)
                        .justify_between()
                        .child(mono(&p.label, if compact { 8.0 } else { 8.5 }, 500.0, theme::faint()))
                        .child(mono(&p.formatted, if compact { 8.0 } else { 8.5 }, 620.0, theme::dim())),
                )
                .child(
                    el().size(inner_w, 4.0)
                        .radius(2.0)
                        .fill(theme::well())
                        .child(el().size(fill_w, 4.0).radius(2.0).fill(accent)),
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

    let meter_col = |peak: f32| {
        let fill_h = (fader_h * peak).max(3.0);
        el().size(6.0, fader_h)
            .radius(2.0)
            .fill(theme::well())
            .child(
                el().size(6.0, fill_h)
                    .radius(2.0)
                    .fill(if peak > 0.85 { theme::warn() } else { theme::ok() })
                    .absolute(0.0, (fader_h - fill_h).max(0.0)),
            )
    };

    let fader_bar = {
        let fill_h = (fader_h * fader_norm).max(4.0);
        el().size(12.0, fader_h)
            .radius(3.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .child(
                el().size(10.0, fill_h)
                    .radius(2.0)
                    .fill(theme::accent_fill())
                    .absolute(1.0, (fader_h - fill_h).max(0.0)),
            )
            .child(
                el().size(12.0, 4.0)
                    .radius(2.0)
                    .fill(theme::text())
                    .absolute(0.0, (fader_h - fill_h).clamp(0.0, fader_h - 4.0)),
            )
    };

    let ms_btn = |lbl: &str, active: bool, active_col: Color, is_mute: bool| {
        el().key(format!("strip-{lbl}-{idx}"))
            .size(18.0, 16.0)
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
        .padding(6.0)
        .justify_between()
        .radius(6.0)
        .fill(if strip.is_bus {
            theme::surface()
        } else {
            theme::bg()
        })
        .border(
            1.0,
            if idx == s.selected_track {
                theme::accent()
            } else {
                theme::line()
            },
        )
        .child(
            col()
                .w(inner_w)
                .gap(if compact { 3.0 } else { 5.0 })
                .child(el().size(inner_w, 3.0).radius(1.5).fill(accent))
                .child(
                    col()
                        .w(inner_w)
                        .gap(1.0)
                        .child(
                            ui_text(
                                &strip.id,
                                if compact { 10.0 } else { 11.0 },
                                660.0,
                                theme::text(),
                            )
                            .truncate(),
                        )
                        .child(
                            mono(
                                &strip.device_label,
                                if compact { 8.0 } else { 8.5 },
                                500.0,
                                theme::faint(),
                            )
                            .truncate(),
                        ),
                )
                .child(badge(h_lbl, h_bg, h_fg, if compact { 8.0 } else { 8.5 }))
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
                                .child(meter_col(peak_l))
                                .child(meter_col(peak_r)),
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
                                .child(mono(
                                    format!("Pan {pan_str}"),
                                    if compact { 8.0 } else { 8.5 },
                                    500.0,
                                    theme::faint(),
                                ))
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
    let col_w = ((w - 28.0) / 3.0).floor().max(160.0);
    let make_node = |title: &str, sub: &str, h_bg: Color, h_fg: Color, h_lbl: &str, accent: Color| {
        row()
            .w(col_w)
            .px(8.0)
            .py(if compact { 5.0 } else { 7.0 })
            .radius(5.0)
            .items_center()
            .justify_between()
            .fill(theme::bg())
            .border(1.0, theme::line())
            .child(
                row()
                    .items_center()
                    .gap(6.0)
                    .child(el().size(3.0, 20.0).radius(1.5).fill(accent))
                    .child(
                        col()
                            .child(ui_text(title, 10.0, 650.0, theme::text()))
                            .child(mono(sub, 8.5, 500.0, theme::faint())),
                    ),
            )
            .child(badge(h_lbl, h_bg, h_fg, 8.5))
    };

    let mut sources = col().w(col_w).gap(5.0);
    for (i, st) in s.strips.iter().filter(|st| !st.is_bus).enumerate() {
        let (hb, hf, hl) = theme::horizon_colors(&st.horizon);
        sources = sources.child(make_node(
            &st.id,
            &format!("{} -> {}", st.device_label, st.output_target),
            hb,
            hf,
            hl,
            theme::track(i),
        ));
    }

    let mut buses = col().w(col_w).gap(8.0).justify_center();
    for st in s.strips.iter().filter(|st| st.is_bus && st.id != "master") {
        let (hb, hf, hl) = theme::horizon_colors(&st.horizon);
        buses = buses.child(make_node(
            &st.id,
            "sc_comp (sidechain: lead_vox @ -6dB)",
            hb,
            hf,
            hl,
            theme::accent(),
        ));
    }

    let master_strip = s.strips.last();
    let master_col = col().w(col_w).justify_center().children(master_strip.map(|st| {
        let (hb, hf, hl) = theme::horizon_colors(&st.horizon);
        make_node(&st.id, "bs1770_lim · -9.4 LUFS · -1.3 dBTP", hb, hf, hl, theme::ok())
    }));

    row()
        .size(w, h)
        .items_center()
        .justify_between()
        .child(sources)
        .child(mono("->", 12.0, 700.0, theme::faint()))
        .child(buses)
        .child(mono("->", 12.0, 700.0, theme::faint()))
        .child(master_col)
}

// ============================================================================
// 5. Bottom `muz-kb` Virtual Keyboard Strip
// ============================================================================

fn keyboard_panel(s: &DeskState, w: f32, h: f32, _compact: bool) -> El {
    let pad = 6.0;
    let strip_w = (w - pad * 2.0).max(320.0);
    let key_h = (h - pad * 2.0 - 30.0).clamp(48.0, 74.0);
    let mut opts = StripOptions::compact_dark(strip_w);
    opts.key_height = key_h;
    opts.show_note_names = true;

    let bindings = StripBindings::new(
        |st: &mut DeskState| &mut st.keyboard,
        |st: &mut DeskState, ev| {
            st.last_status = format!("KB: {ev:?}");
        },
    );

    el().key("kb-panel")
        .size(w, h)
        .padding(pad)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(view_strip(&s.keyboard, &opts, bindings))
}

// ============================================================================
// 6. Right Collaboration & CST Inspector Rail
// ============================================================================

fn collab_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 6.0 } else { 8.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let inner_w = w - pad * 2.0;

    let tab_btn = |tab: RailTab, lbl: &str| {
        let active = s.rail_tab == tab;
        el().key(format!("rail-tab-{lbl}"))
            .px(7.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(if active { theme::accent() } else { theme::raised() })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.rail_tab = tab)
            .child(mono(
                lbl,
                9.0,
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let rail_header = row()
        .size(inner_w, 24.0)
        .items_center()
        .justify_between()
        .child(mono(".MUZDESK & CST", 9.5, 700.0, theme::faint()))
        .child(
            row()
                .gap(4.0)
                .child(tab_btn(RailTab::Overview, "All"))
                .child(tab_btn(RailTab::Collab, "Collab"))
                .child(tab_btn(RailTab::CstInspector, "CST")),
        );

    // Notes card
    let note_card = {
        let mut c = col()
            .w(inner_w)
            .padding(if compact { 6.0 } else { 8.0 })
            .gap(4.0)
            .radius(6.0)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .child(
                row()
                    .w(inner_w - if compact { 12.0 } else { 16.0 })
                    .items_center()
                    .justify_between()
                    .child(mono("NOTES (.muzdesk/notes)", 8.5, 700.0, theme::faint()))
                    .child(badge("chorus#1 · gtr_rhythm", theme::surface(), theme::accent(), 8.0)),
            );
        if let Some(n) = s.notes.first() {
            c = c.child(
                text(n.body.clone())
                    .font(TextStyle::new(if compact { 10.0 } else { 11.0 }, 450.0))
                    .color(theme::text())
                    .wrap()
                    .w_full()
                    .min_w(0.0),
            );
        }
        c
    };

    // Requests card
    let req_card = {
        let mut c = col()
            .w(inner_w)
            .padding(if compact { 6.0 } else { 8.0 })
            .gap(5.0)
            .radius(6.0)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .child(
                row()
                    .w(inner_w - if compact { 12.0 } else { 16.0 })
                    .items_center()
                    .justify_between()
                    .child(mono("REQUESTS (.muzdesk/requests)", 8.5, 700.0, theme::faint()))
                    .child(badge("1 open", theme::warn_fill(), theme::warn(), 8.0)),
            );
        if let Some(req) = s.requests.first() {
            c = c.child(
                text(req.prompt.clone())
                    .font(TextStyle::new(if compact { 10.0 } else { 11.0 }, 560.0))
                    .color(theme::text())
                    .wrap()
                    .w_full()
                    .min_w(0.0),
            );
            let mut cands = row().gap(5.0).w_full();
            for cand in &req.candidates {
                let side = if cand.id == "A" {
                    AbxSide::A
                } else {
                    AbxSide::B
                };
                let selected = s.abx.active == side;
                cands = cands.child(
                    row()
                        .key(format!("req-cand-{}", cand.id))
                        .grow(1.0)
                        .min_w(0.0)
                        .px(6.0)
                        .py(4.0)
                        .radius(4.0)
                        .items_center()
                        .justify_between()
                        .fill(if selected {
                            theme::accent_fill()
                        } else {
                            theme::surface()
                        })
                        .border(1.0, if selected { theme::accent() } else { theme::line() })
                        .cursor(Cursor::Pointer)
                        .on_press(move |st: &mut DeskState| st.switch_abx(side))
                        .child(
                            mono(
                                &cand.label,
                                if compact { 8.5 } else { 9.0 },
                                560.0,
                                theme::text(),
                            )
                            .truncate(),
                        ),
                );
            }
            c = c.child(cands);
        }
        c
    };

    // Changes card with Iso / Proj / Opaque lens grade badges
    let changes_card = {
        let mut c = col()
            .w(inner_w)
            .padding(if compact { 6.0 } else { 8.0 })
            .gap(if compact { 4.0 } else { 5.0 })
            .radius(6.0)
            .fill(theme::bg())
            .border(1.0, theme::line())
            .child(
                row()
                    .w(inner_w - if compact { 12.0 } else { 16.0 })
                    .items_center()
                    .justify_between()
                    .child(mono("CHANGES (.muzdesk/changes)", 8.5, 700.0, theme::faint()))
                    .child(mono(format!("{} staged", s.changes.len()), 8.5, 550.0, theme::ok())),
            );
        for (ci, ch) in s.changes.iter().enumerate() {
            let (lbg, lfg, llbl) = theme::lens_colors(ch.lens_grade);
            c = c.child(
                row()
                    .key(format!("chg-{ci}"))
                    .w_full()
                    .px(6.0)
                    .py(if compact { 4.0 } else { 5.0 })
                    .gap(6.0)
                    .radius(4.0)
                    .items_center()
                    .justify_between()
                    .fill(theme::surface())
                    .border(1.0, theme::line())
                    .child(
                        row()
                            .items_center()
                            .gap(6.0)
                            .min_w(0.0)
                            .grow(1.0)
                            .child(badge(llbl, lbg, lfg, if compact { 8.0 } else { 8.5 }))
                            .child(
                                col()
                                    .min_w(0.0)
                                    .grow(1.0)
                                    .child(
                                        mono(
                                            &ch.record.summary,
                                            if compact { 9.0 } else { 9.5 },
                                            600.0,
                                            theme::text(),
                                        )
                                        .truncate(),
                                    )
                                    .child(
                                        mono(
                                            if ch.needs_generalize {
                                                format!("{} · needs_generalize", ch.target_file)
                                            } else {
                                                ch.target_file.clone()
                                            },
                                            8.0,
                                            450.0,
                                            theme::faint(),
                                        )
                                        .truncate(),
                                    ),
                            ),
                    ),
            );
        }
        c
    };

    // CST Override Preview card
    let preview_src = s.sketch.preview_mz_override();
    let mut code_lines = col()
        .w_full()
        .padding(if compact { 6.0 } else { 8.0 })
        .gap(2.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line());
    for line in preview_src.lines() {
        let color = if line.trim_start().starts_with("override")
            || line.trim_start().starts_with("score")
            || line.trim_start().starts_with("asset")
        {
            theme::code_keyword()
        } else if line.trim_start().starts_with('|') {
            theme::code_ident()
        } else {
            theme::dim()
        };
        code_lines = code_lines.child(
            mono(line, if compact { 9.0 } else { 10.0 }, 520.0, color)
                .wrap()
                .w_full()
                .min_w(0.0),
        );
    }

    let cst_card = col()
        .w(inner_w)
        .grow(1.0)
        .min_h(0.0)
        .padding(if compact { 6.0 } else { 8.0 })
        .gap(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono("CST OVERRIDE PREVIEW", 8.5, 700.0, theme::faint()))
                .child(badge("Proj · CAS Ready", theme::ok_fill(), theme::ok(), 8.0)),
        )
        .child(code_lines)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono("base sha256:94e1c8b0", 8.5, 500.0, theme::faint()))
                .child(
                    row()
                        .gap(5.0)
                        .child(
                            el().px(8.0)
                                .py(4.0)
                                .radius(4.0)
                                .fill(theme::raised())
                                .border(1.0, theme::line())
                                .child(mono("Rebase", 9.0, 600.0, theme::dim())),
                        )
                        .child(
                            el().px(8.0)
                                .py(4.0)
                                .radius(4.0)
                                .fill(theme::ok_fill())
                                .border(1.0, theme::ok())
                                .child(mono("Apply (CAS)", 9.0, 680.0, theme::ok())),
                        ),
                ),
        );

    let mut rail = col()
        .key("collab-rail")
        .size(w, h)
        .padding(pad)
        .gap(gap)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(rail_header);

    match s.rail_tab {
        RailTab::Overview => {
            rail = rail
                .child(note_card)
                .child(req_card)
                .child(changes_card)
                .child(cst_card);
        }
        RailTab::Collab => {
            rail = rail.child(note_card).child(req_card).child(changes_card);
        }
        RailTab::CstInspector => {
            rail = rail.child(changes_card).child(cst_card);
        }
    }
    rail
}
