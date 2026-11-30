//! Interactive `FormSpine`-backed `muz-sketch` harmonic roll panel.
//!
//! Supports `Chromatic` / `ScaleDegree` / `ChordDegree` coordinate spaces,
//! dynamic chord badges from `spine.chord_at`, click-to-add notes, drag-to-move,
//! 8px right-edge resize handle, right-click delete, live pitch auditioning,
//! `Snap` (`GridDivision`), `BoundaryPolicy`, `Undo`/`Redo`, `Capture` from `muz-kb`,
//! and `Stage Override` -> `.muzdesk/changes/<ulid>.toml`.

use crate::state::DeskState;
use crate::theme;
use crate::view::{badge, dot, mono, ui_text};
use muz_proto::SketchCoordinateSpace;
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, ScoreTick};
use rune::{Cursor, Drag, El, Phase, PointerEvent, Tx, col, el, row};

pub fn sketch_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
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
            .px(6.0)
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
                if compact { 8.0 } else { 9.0 },
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let sustain_count = s.sketch.incoming_sustains.len();
    let policy_str = match s.sketch.boundary_policy {
        BoundaryPolicy::ForbidCrossingSustains => "Forbid",
        BoundaryPolicy::ClipIncomingSustainsAtStart => "Clip",
    };

    // Dynamically collect chord changes inside `s.sketch.span` from `FormSpine`
    let span_start = s.sketch.span.start;
    let span_end = s.sketch.span.end;
    let span_ticks = (span_end.0 - span_start.0).max(1) as f32;
    let mut window_chords: Vec<(ScoreTick, String)> = Vec::new();
    if let Some(first_ch) = s.topology.spine.chord_at(&s.sketch.part_id, span_start) {
        window_chords.push((span_start, first_ch.symbol.clone()));
    }
    for sec in &s.topology.spine.sections {
        if sec.span.end <= span_start || sec.span.start >= span_end {
            continue;
        }
        for (tick, ch) in &sec.harmony {
            if *tick > span_start && *tick < span_end {
                if window_chords.last().map(|(_, sym)| sym.as_str()) != Some(ch.symbol.as_str()) {
                    window_chords.push((*tick, ch.symbol.clone()));
                }
            }
        }
    }
    let chord_summary = if window_chords.is_empty() {
        "-".into()
    } else {
        window_chords
            .iter()
            .take(3)
            .map(|(_, sym)| sym.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    };

    let tool_btn = |key: &str, lbl: &str, fill: rune::Color, fg: rune::Color, action: fn(&mut DeskState)| {
        el().key(key)
            .px(6.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(fill)
            .border(1.0, theme::line())
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(action)
            .child(mono(lbl, if compact { 8.0 } else { 8.5 }, 650.0, fg))
    };

    let header = row()
        .size(w - pad * 2.0, header_h)
        .items_center()
        .justify_between()
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(mono("SKETCH ROLL", 9.5, 700.0, theme::faint()))
                .child(ui_text(
                    format!(
                        "{} · {}",
                        s.sketch.part_id,
                        s.sketch.occurrence.0.join(".")
                    ),
                    if compact { 9.5 } else { 10.5 },
                    620.0,
                    theme::text(),
                ))
                .child(space_pill(SketchCoordinateSpace::Chromatic, "Chrom"))
                .child(space_pill(SketchCoordinateSpace::ScaleDegree, "Scale"))
                .child(space_pill(SketchCoordinateSpace::ChordDegree, "Chord")),
        )
        .child(
            row()
                .items_center()
                .gap(4.0)
                .child(
                    el().key("sketch-snap-btn")
                        .px(6.0)
                        .h(20.0)
                        .radius(4.0)
                        .center()
                        .fill(theme::surface())
                        .border(1.0, theme::line())
                        .hover(theme::hover())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| st.cycle_sketch_grid())
                        .child(mono(
                            format!("Snap {}", s.sketch.grid.label()),
                            8.5,
                            600.0,
                            theme::dim(),
                        )),
                )
                .child(
                    el().key("sketch-policy-btn")
                        .px(6.0)
                        .h(20.0)
                        .radius(4.0)
                        .center()
                        .fill(if sustain_count > 0 {
                            theme::warn_fill()
                        } else {
                            theme::surface()
                        })
                        .border(1.0, theme::line())
                        .hover(theme::hover())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| st.toggle_boundary_policy())
                        .child(mono(
                            format!("{sustain_count} sus · {policy_str}"),
                            8.5,
                            600.0,
                            if sustain_count > 0 { theme::warn() } else { theme::dim() },
                        )),
                )
                .child(tool_btn("sketch-undo", "Undo", theme::raised(), theme::dim(), |st| {
                    if st.sketch.undo() {
                        st.last_status = "Sketch undo".into();
                    }
                }))
                .child(tool_btn("sketch-redo", "Redo", theme::raised(), theme::dim(), |st| {
                    if st.sketch.redo() {
                        st.last_status = "Sketch redo".into();
                    }
                }))
                .child(tool_btn("sketch-stage", "Stage Override", theme::ok_fill(), theme::ok(), |st| {
                    let _ = st.stage_sketch_override();
                }))
                .children((w >= 760.0).then(|| badge(&chord_summary, theme::surface(), theme::accent(), 8.5)))
                .child(
                    el().key("sketch-close-btn")
                        .px(5.0)
                        .h(20.0)
                        .radius(4.0)
                        .center()
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.toggle_sketch())
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        );

    let rows = s.sketch.describe_rows(span_start, row_count);
    let row_midis: Vec<f64> = rows.iter().map(|r| r.midi_hint).collect();

    let mut gutter = col().size(gutter_w, actual_grid_h);
    for (ri, rd) in rows.iter().enumerate() {
        let row_bg = if rd.is_root {
            theme::accent_fill()
        } else if rd.is_chord_tone {
            theme::surface()
        } else if rd.is_black_key {
            theme::well()
        } else {
            theme::bg()
        };
        let midi_pitch = rd.midi_hint;

        gutter = gutter.child(
            row()
                .key(format!("sketch-gutter-{ri}"))
                .size(gutter_w, row_h)
                .px(5.0)
                .items_center()
                .justify_between()
                .fill(row_bg)
                .border(1.0, theme::line())
                .cursor(Cursor::Pointer)
                .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                    Phase::Down => st.audition_sketch_pitch(midi_pitch, 0.8),
                    Phase::Up => st.release_sketch_pitch(midi_pitch),
                    Phase::Move => {}
                })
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
    }

    // Interactive sketch canvas: click empty canvas to add a snapped note & audition live
    let row_midis_for_add = row_midis.clone();
    let mut canvas = el()
        .key("sketch-canvas")
        .size(grid_w, actual_grid_h)
        .fill(theme::well())
        .border(1.0, theme::line())
        .clip_rounded(2.0)
        .cursor(Cursor::Crosshair)
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let ri = ((d.y / row_h).floor() as isize).clamp(0, row_midis_for_add.len().saturating_sub(1) as isize) as usize;
            let midi = row_midis_for_add.get(ri).copied().unwrap_or(64.0);
            match d.phase {
                Phase::Down => {
                    let frac = (d.x / grid_w.max(1.0)).clamp(0.0, 0.99);
                    let at = ScoreTick(st.sketch.span.start.0 + (frac * (st.sketch.span.end.0 - st.sketch.span.start.0) as f32) as i64);
                    let dur = st.sketch.grid.ticks().max(ScoreTick(CANONICAL_PPQ / 4));
                    let snap = !tx.mods().alt;
                    if let Ok(id) = st.sketch.add_note_midi(midi, at, dur, 0.82, snap) {
                        let _ = st.sketch.select_only(id);
                        st.audition_sketch_pitch(midi, 0.82);
                        d.data = midi as f32;
                        st.last_status = format!("Added note {midi:.0} in {}", st.sketch.part_id);
                    }
                }
                Phase::Up => {
                    if d.data > 0.0 {
                        st.release_sketch_pitch(d.data as f64);
                    }
                }
                Phase::Move => {}
            }
        });

    for (ri, rd) in rows.iter().enumerate() {
        let ry = ri as f32 * row_h;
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

    // Beat and bar vertical grid lines
    let total_beats = (span_ticks / CANONICAL_PPQ as f32).round().max(1.0) as usize;
    let beats_per_bar = s.active_meter().beats.max(1) as usize;
    for b in 0..=total_beats {
        let bx = ((b as f32 * CANONICAL_PPQ as f32) / span_ticks) * grid_w;
        let is_bar = b % beats_per_bar == 0;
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

    // Dynamic chord change labels from FormSpine
    for (ci, (tick, sym)) in window_chords.iter().enumerate() {
        let cx = ((tick.0 - span_start.0) as f32 / span_ticks) * grid_w;
        canvas = canvas.child(
            badge(sym, theme::surface(), theme::warn(), 8.5)
                .key(format!("sketch-ch-{ci}"))
                .absolute((cx + 5.0).clamp(4.0, (grid_w - 44.0).max(4.0)), 3.0),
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
            let tail_ticks = (sus.ends_at.0 - span_start.0).max(CANONICAL_PPQ / 4) as f32;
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

    // Interactive sketch notes: move drag + 8px right-edge resize handle + right-click delete
    for note in &s.sketch.notes {
        let midi = s.sketch.resolve_note_midi(note).unwrap_or(64.0);
        let Some((ri, _)) = rows
            .iter()
            .enumerate()
            .min_by_key(|(_, rd)| (rd.midi_hint - midi).abs().round() as i32)
        else {
            continue;
        };
        let nx = ((note.atom.at.0 - span_start.0) as f32 / span_ticks) * grid_w;
        let nw = ((note.atom.dur.0 as f32 / span_ticks) * grid_w).max(22.0);
        let ny = ri as f32 * row_h + 1.5;
        let nh = (row_h - 3.0).max(9.0);
        let note_col = if note.selected {
            theme::playhead()
        } else {
            theme::track(s.selected_track)
        };
        let label = s.sketch.note_label(note);
        let vel_pct = (note.atom.velocity * 100.0).round() as u32;
        let note_id = note.id;
        let note_vel = note.atom.velocity;
        let orig_dur = note.atom.dur.0;

        let resize_handle = el()
            .key(format!("snote-resize-{note_id}"))
            .size(8.0, nh)
            .cursor(Cursor::ResizeColumn)
            .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                let st_ticks = (st.sketch.span.end.0 - st.sketch.span.start.0).max(1) as f32;
                match d.phase {
                    Phase::Down => {
                        let _ = st.sketch.select_only(note_id);
                        d.data = orig_dur as f32;
                    }
                    Phase::Up if !d.cancelled() => {
                        let dt = ((d.dx / grid_w.max(1.0)) * st_ticks) as i64;
                        let new_dur = ScoreTick((d.data as i64 + dt).max(CANONICAL_PPQ / 8));
                        let _ = st.sketch.resize_note(note_id, new_dur, !tx.mods().alt);
                    }
                    _ => {}
                }
            });

        canvas = canvas.child(
            row()
                .key(format!("snote-{note_id}"))
                .size(nw, nh)
                .pl(4.0)
                .items_center()
                .justify_between()
                .radius(3.0)
                .fill(note_col)
                .opacity(0.65 + 0.35 * note.atom.velocity)
                .border(1.0, if note.selected { theme::text() } else { theme::shade(0.35) })
                .cursor(Cursor::Grab)
                .on_secondary_press_local(move |st: &mut DeskState, _e: PointerEvent, _tx: &mut Tx| {
                    if st.sketch.delete_note(note_id).is_ok() {
                        st.last_status = "Deleted sketch note".into();
                    }
                })
                .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                    let st_ticks = (st.sketch.span.end.0 - st.sketch.span.start.0).max(1) as f32;
                    match d.phase {
                        Phase::Down => {
                            if tx.mods().shift {
                                let _ = st.sketch.toggle_select(note_id);
                            } else {
                                let _ = st.sketch.select_only(note_id);
                            }
                            st.audition_sketch_pitch(midi, note_vel);
                            d.data = midi as f32;
                        }
                        Phase::Up => {
                            st.release_sketch_pitch(d.data as f64);
                            if !d.cancelled() && (d.dx.abs() > 4.0 || d.dy.abs() > 4.0) {
                                let dt = ((d.dx / grid_w.max(1.0)) * st_ticks) as i64;
                                let dsteps = (-(d.dy / row_h).round()) as i16;
                                st.sketch.drag_selected(dt, dsteps, !tx.mods().alt);
                            }
                        }
                        Phase::Move => {}
                    }
                })
                .absolute(nx, ny)
                .child(
                    row()
                        .items_center()
                        .gap(4.0)
                        .child(mono(
                            label,
                            if compact { 8.0 } else { 8.5 },
                            700.0,
                            theme::well(),
                        ))
                        .children((nw >= 54.0).then(|| {
                            mono(format!("{vel_pct}"), 7.5, 600.0, theme::well())
                        })),
                )
                .child(resize_handle),
        );
    }

    // Live 60fps playhead inside sketch window
    canvas = canvas.child(
        el().key("sketch-playhead")
            .size(2.0, actual_grid_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.sketch_playhead),
    );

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
