//! Truthful Sketch workbench: fitted chromatic piano roll covering the active part's
//! actual pitch range (±3 semitones), Scale/Chord highlight overlays that never fold
//! pitches, explicit Track & Bar window selectors, auto-locate sounding bars with
//! inline notice, dirty draft pinning, and original-note ghosts.

use crate::state::{DeskState, SketchHighlight};
use crate::theme;
use crate::widgets::{
    body_bold, body_text, button_ok, close_button, compact_button, compact_toggle, control_mono,
    control_text, dot, heading_text, link, meta_bold, meta_mono, meta_text, tag,
};
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, ScoreTick};
use rune::{
    Align, Cursor, Drag, El, Phase, PointerEvent, ScrollSpec, Side, Tx, col, el, row,
};

pub fn sketch_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = 8.0;
    let inner_w = (w - pad * 2.0).max(260.0);
    let header_h = 58.0;
    let has_notice = s.sketch_notice.is_some() || s.sketch_pinned_notice.is_some();
    let notice_h = if has_notice { 28.0 } else { 0.0 };
    let gutter_w = if compact { 82.0 } else { 96.0 };
    let grid_w = (inner_w - gutter_w).max(200.0);
    let viewport_h = (h - pad * 2.0 - header_h - notice_h - if has_notice { 10.0 } else { 6.0 }).max(96.0);

    let span_start = s.sketch.span.start;
    let span_end = s.sketch.span.end;
    let span_ticks = (span_end.0 - span_start.0).max(1) as f32;
    let bars_label = s.format_span_bars(s.sketch.span);
    let track_name = s.selected_track_name();
    let dirty = s.is_sketch_dirty();
    let (added, removed) = s.sketch_diff_counts();
    let summary_text = if s.sketch_empty_reason.is_some() {
        "No note part".into()
    } else if dirty {
        let mut parts = vec![format!("{} notes", s.sketch.notes.len())];
        if added > 0 {
            parts.push(format!("+{added} added"));
        }
        if removed > 0 {
            parts.push(format!("-{removed} removed"));
        }
        if added == 0 && removed == 0 {
            parts.push("edited".into());
        }
        parts.join(" · ")
    } else {
        format!("Loaded {} notes from piece", s.sketch.notes.len())
    };

    // ---- Header Row 1: Title, Track picker, Bar paginator, Span size, Summary, Max/Close ----
    let track_picker_btn = compact_button(
        "sketch-track-picker-btn",
        format!("{track_name} ▾"),
        "Choose which track to inspect in Sketch",
    )
    .on_press(|st: &mut DeskState| {
        st.sketch_track_picker_open = !st.sketch_track_picker_open;
    });

    let win_btn = |bars: u32| {
        compact_toggle(
            format!("sketch-win-{bars}"),
            format!("{bars}"),
            s.sketch_window_bars == bars,
            format!("Show {bars} bars in Sketch"),
        )
        .px(7.0)
        .on_press(move |st: &mut DeskState| st.sketch_set_window_bars(bars))
    };

    let row1 = row()
        .w(inner_w)
        .h(26.0)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(heading_text("Sketch"))
                .child(track_picker_btn)
                .child(meta_text("Bars", theme::dim()))
                .child(
                    compact_button("sketch-prev-bars", "‹", "Previous bar window")
                        .px(7.0)
                        .on_press(|st: &mut DeskState| st.sketch_step_window(-1)),
                )
                .child(control_mono(&bars_label, theme::text()))
                .child(
                    compact_button("sketch-next-bars", "›", "Next bar window")
                        .px(7.0)
                        .on_press(|st: &mut DeskState| st.sketch_step_window(1)),
                )
                .child(win_btn(2))
                .child(win_btn(4))
                .child(win_btn(8))
                .children((!compact).then(|| meta_text(&summary_text, theme::dim()))),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(
                    compact_toggle(
                        "sketch-max-btn",
                        if s.dock_maximized { "Split" } else { "Full" },
                        s.dock_maximized,
                        "Toggle full-height Sketch view",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.dock_maximized = !st.dock_maximized;
                        st.sync_live_bindings();
                    }),
                )
                .child(
                    close_button("sketch-close-btn", "Close Sketch")
                        .on_press(|st: &mut DeskState| st.toggle_sketch()),
                ),
        );

    // ---- Header Row 2: Highlight Off|Scale|Chord, Snap, Draw mode, Sustain warning, Undo/Redo/Discard/Attach ----
    let hl_btn = |hl: SketchHighlight, lbl: &str, tip: &str| {
        compact_toggle(
            format!("sketch-hl-{lbl}"),
            lbl,
            s.sketch_highlight == hl,
            tip,
        )
        .on_press(move |st: &mut DeskState| st.set_sketch_highlight(hl))
    };

    let sustain_count = s.sketch.incoming_sustains.len();
    let sustain_chip = (sustain_count > 0).then(|| {
        let trimmed = matches!(
            s.sketch.boundary_policy,
            BoundaryPolicy::ClipIncomingSustainsAtStart
        );
        compact_button(
            "sketch-policy-btn",
            if trimmed {
                format!("{sustain_count} held note(s) will be trimmed")
            } else {
                format!("{sustain_count} held note(s) protected")
            },
            "Click to toggle whether notes sustaining into this bar window are trimmed",
        )
        .fill(theme::warn_fill())
        .border(1.0, theme::warn())
        .on_press(|st: &mut DeskState| st.toggle_boundary_policy())
    });

    let row2 = row()
        .w(inner_w)
        .h(26.0)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(meta_text("Highlight:", theme::dim()))
                .child(hl_btn(
                    SketchHighlight::Off,
                    "Off",
                    "Plain chromatic piano roll without harmonic tinting",
                ))
                .child(hl_btn(
                    SketchHighlight::Scale,
                    "Scale",
                    "Tint rows belonging to the active key without removing chromatic semitones",
                ))
                .child(hl_btn(
                    SketchHighlight::Chord,
                    "Chord",
                    "Tint rows belonging to the active chord and label root/chord tones",
                ))
                .child(
                    compact_button(
                        "sketch-snap-btn",
                        format!("Snap {} ▾", s.sketch.grid.label()),
                        "Cycle note grid quantization snap",
                    )
                    .on_press(|st: &mut DeskState| st.cycle_sketch_grid()),
                )
                .child(
                    compact_toggle(
                        "sketch-draw-toggle",
                        if s.sketch_draw_mode { "Draw" } else { "Select" },
                        s.sketch_draw_mode,
                        "Toggle click-to-draw mode (double-click canvas also adds a note)",
                    )
                    .help_keys(["D"])
                    .on_press(|st: &mut DeskState| {
                        st.sketch_draw_mode = !st.sketch_draw_mode;
                    }),
                )
                .children(sustain_chip),
        )
        .child(
            row()
                .items_center()
                .gap(5.0)
                .child(
                    compact_button("sketch-undo", "Undo", "Undo last sketch edit")
                        .help_keys(["Ctrl", "Z"])
                        .on_press(|st: &mut DeskState| {
                            if st.sketch.undo() {
                                st.set_status("Sketch undo");
                            }
                        }),
                )
                .child(
                    compact_button("sketch-redo", "Redo", "Redo sketch edit")
                        .help_keys(["Ctrl", "Shift", "Z"])
                        .on_press(|st: &mut DeskState| {
                            if st.sketch.redo() {
                                st.set_status("Sketch redo");
                            }
                        }),
                )
                .child(
                    compact_button(
                        "sketch-discard",
                        "Discard",
                        "Discard unsaved edits in this bar window",
                    )
                    .on_press(|st: &mut DeskState| st.discard_sketch_draft()),
                )
                .child(
                    button_ok(
                        "sketch-stage",
                        "Attach to note",
                        "Stage this sketch as a proposal and open Review",
                    )
                    .h(24.0)
                    .on_press(|st: &mut DeskState| {
                        if st.stage_sketch_override().is_ok() {
                            st.rail = Some(crate::state::Rail::Review);
                            st.review_tab = crate::state::ReviewTab::PendingEdits;
                            st.sync_live_bindings();
                        }
                    }),
                ),
        );

    let header = col().w(inner_w).h(header_h).gap(6.0).child(row1).child(row2);

    // ---- Optional Inline Notice Banner (Auto-located or Pinned Dirty Draft) ----
    let notice_el = if let Some(pin_msg) = &s.sketch_pinned_notice {
        Some(
            row()
                .key("sketch-pinned-banner")
                .size(inner_w, notice_h)
                .px(10.0)
                .gap(10.0)
                .items_center()
                .justify_between()
                .radius(5.0)
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .child(meta_bold(pin_msg, theme::text()).truncate())
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(
                            link(
                                "sketch-goto-sel",
                                "Go to selection",
                                "Keep draft saved in background and jump Sketch to the new selection",
                            )
                            .on_press(|st: &mut DeskState| st.reload_sketch_for_target(false)),
                        )
                        .child(
                            link(
                                "sketch-discard-pinned",
                                "Discard",
                                "Discard this draft and follow selection",
                            )
                            .on_press(|st: &mut DeskState| {
                                st.discard_sketch_draft();
                                st.reload_sketch_for_target(false);
                            }),
                        ),
                ),
        )
    } else if let Some(msg) = &s.sketch_notice {
        let req_label = s
            .sketch_requested_span
            .map(|sp| format!("Show bars {} anyway", s.format_span_bars(sp)));
        Some(
            row()
                .key("sketch-notice-banner")
                .size(inner_w, notice_h)
                .px(10.0)
                .gap(10.0)
                .items_center()
                .justify_between()
                .radius(5.0)
                .fill(theme::accent_fill())
                .border(1.0, theme::accent())
                .child(meta_bold(msg, theme::text()).truncate())
                .children(req_label.map(|lbl| {
                    link(
                        "sketch-show-requested",
                        lbl,
                        "Switch Sketch back to the silent bar range you requested",
                    )
                    .on_press(|st: &mut DeskState| st.reload_sketch_for_target(true))
                })),
        )
    } else {
        None
    };

    // ---- Main Body: Empty State OR Fitted Chromatic Piano Roll ----
    let body = if let Some(reason) = &s.sketch_empty_reason {
        col()
            .key("sketch-empty-state")
            .size(inner_w, viewport_h)
            .center()
            .gap(10.0)
            .radius(6.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .child(body_bold("Nothing to sketch on this track", theme::text()))
            .child(body_text(reason, theme::dim()))
            .child(
                compact_button(
                    "sketch-empty-pick",
                    "Choose a track with notes",
                    "Open track picker",
                )
                .on_press(|st: &mut DeskState| st.sketch_track_picker_open = true),
            )
    } else {
        // Fitted chromatic piano roll covering the loaded notes' actual pitch range ± 3 semitones!
        let min_rows = ((viewport_h / 22.0).ceil() as usize).clamp(14, 24);
        let rows = s.sketch.describe_chromatic_rows_fitted(span_start, 3, min_rows);
        let row_h = 22.0_f32;
        let total_grid_h = (rows.len() as f32 * row_h).max(viewport_h);
        let row_midis: Vec<f64> = rows.iter().map(|r| r.midi_hint).collect();

        // Collect chord changes inside span for subtle header markers
        let mut window_chords: Vec<(ScoreTick, String)> = Vec::new();
        if let Some(first_ch) = s.topology.spine.chord_at(&s.sketch.part_id, span_start) {
            window_chords.push((span_start, first_ch.symbol.clone()));
        }
        for sec in &s.topology.spine.sections {
            if sec.span.end <= span_start || sec.span.start >= span_end {
                continue;
            }
            for (tick, ch) in &sec.harmony {
                if *tick > span_start
                    && *tick < span_end
                    && window_chords.last().map(|(_, sym)| sym.as_str())
                        != Some(ch.symbol.as_str())
                {
                    window_chords.push((*tick, ch.symbol.clone()));
                }
            }
        }

        let mut gutter = col().size(gutter_w, total_grid_h);
        for (ri, rd) in rows.iter().enumerate() {
            let midi_i = rd.row_index;
            let row_bg = match s.sketch_highlight {
                SketchHighlight::Off => {
                    if rd.is_black_key {
                        theme::well()
                    } else {
                        theme::bg()
                    }
                }
                SketchHighlight::Scale => {
                    if rd.is_root {
                        theme::accent_fill()
                    } else if rd.is_scale_tone {
                        theme::surface()
                    } else {
                        theme::well()
                    }
                }
                SketchHighlight::Chord => {
                    if rd.is_root {
                        theme::accent_fill()
                    } else if rd.is_chord_tone {
                        theme::surface()
                    } else if rd.is_black_key {
                        theme::well()
                    } else {
                        theme::bg()
                    }
                }
            };

            let badge_hint: Option<String> = match s.sketch_highlight {
                SketchHighlight::Off => None,
                SketchHighlight::Scale => s.sketch.scale_degree_label_for_midi(midi_i),
                SketchHighlight::Chord => s.sketch.chord_tone_label_for_midi(span_start, midi_i),
            };

            let midi_pitch = rd.midi_hint;
            gutter = gutter.child(
                row()
                    .key(format!("sketch-gutter-{ri}"))
                    .size(gutter_w, row_h)
                    .px(6.0)
                    .items_center()
                    .justify_between()
                    .fill(row_bg)
                    .border(1.0, theme::line())
                    .hover(theme::hover_subtle())
                    .cursor(Cursor::Default)
                    .help(format!("Click to audition {}", rd.label))
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                        Phase::Down => st.audition_sketch_pitch(midi_pitch, 0.8),
                        Phase::Up => st.release_sketch_pitch(midi_pitch),
                        Phase::Move => {}
                    })
                    .child(meta_mono(
                        &rd.label,
                        if rd.is_root && s.sketch_highlight != SketchHighlight::Off {
                            theme::text()
                        } else if rd.is_black_key {
                            theme::faint()
                        } else {
                            theme::dim()
                        },
                    ))
                    .children(badge_hint.map(|h| {
                        meta_text(
                            h,
                            if rd.is_root {
                                theme::accent()
                            } else {
                                theme::faint()
                            },
                        )
                    })),
            );
        }

        let row_midis_for_add = row_midis.clone();
        let draw_mode = s.sketch_draw_mode;
        let mut canvas = el()
            .key("sketch-canvas")
            .size(grid_w, total_grid_h)
            .fill(theme::well())
            .border(1.0, theme::line())
            .cursor(if draw_mode {
                Cursor::Crosshair
            } else {
                Cursor::Default
            })
            .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                if !draw_mode {
                    return;
                }
                let ri = ((d.y / row_h).floor() as isize)
                    .clamp(0, row_midis_for_add.len().saturating_sub(1) as isize)
                    as usize;
                let midi = row_midis_for_add.get(ri).copied().unwrap_or(60.0);
                match d.phase {
                    Phase::Down => {
                        let frac = (d.x / grid_w.max(1.0)).clamp(0.0, 0.99);
                        let at = ScoreTick(
                            st.sketch.span.start.0
                                + (frac
                                    * (st.sketch.span.end.0 - st.sketch.span.start.0) as f32)
                                    as i64,
                        );
                        let dur = st.sketch.grid.ticks().max(ScoreTick(CANONICAL_PPQ / 4));
                        let snap = !tx.mods().alt;
                        if let Ok(id) = st.sketch.add_note_midi(midi, at, dur, 0.82, snap) {
                            let _ = st.sketch.select_only(id);
                            st.audition_sketch_pitch(midi, 0.82);
                            d.data = midi as f32;
                            st.set_status(format!(
                                "Added note {} in {}",
                                muz_sketch::format_midi_name(midi),
                                st.sketch.part_id
                            ));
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

        // Row bands
        for (ri, rd) in rows.iter().enumerate() {
            let ry = ri as f32 * row_h;
            let band_fill = match s.sketch_highlight {
                SketchHighlight::Off => {
                    if rd.is_black_key {
                        theme::shade(0.14)
                    } else {
                        theme::wash(0.015)
                    }
                }
                SketchHighlight::Scale => {
                    if rd.is_root {
                        theme::wash(0.065)
                    } else if rd.is_scale_tone {
                        theme::wash(0.028)
                    } else {
                        theme::shade(0.16)
                    }
                }
                SketchHighlight::Chord => {
                    if rd.is_root {
                        theme::wash(0.075)
                    } else if rd.is_chord_tone {
                        theme::wash(0.038)
                    } else if rd.is_black_key {
                        theme::shade(0.14)
                    } else {
                        theme::shade(0.02)
                    }
                }
            };
            canvas = canvas.child(
                el().size(grid_w, row_h)
                    .fill(band_fill)
                    .border(1.0, theme::line())
                    .absolute(0.0, ry),
            );
        }

        // Beat & bar vertical grid lines
        let total_beats = (span_ticks / CANONICAL_PPQ as f32).round().max(1.0) as usize;
        let beats_per_bar = s.active_meter().beats.max(1) as usize;
        for b in 0..=total_beats {
            let bx = ((b as f32 * CANONICAL_PPQ as f32) / span_ticks) * grid_w;
            let is_bar = b % beats_per_bar == 0;
            canvas = canvas.child(
                el().size(if is_bar { 1.5 } else { 1.0 }, total_grid_h)
                    .fill(if is_bar {
                        theme::line_strong()
                    } else {
                        theme::line()
                    })
                    .absolute(bx, 0.0),
            );
        }

        // Chord markers along top of grid
        for (ci, (tick, sym)) in window_chords.iter().enumerate() {
            let cx = ((tick.0 - span_start.0) as f32 / span_ticks) * grid_w;
            canvas = canvas.child(
                tag(sym, theme::surface(), theme::dim())
                    .key(format!("sketch-ch-{ci}"))
                    .absolute((cx + 6.0).clamp(4.0, (grid_w - 52.0).max(4.0)), 4.0),
            );
        }

        // Original piece notes rendered as subtle ghosts when the draft has edits
        if dirty {
            for ghost in &s.sketch_baseline_notes {
                let midi = s.sketch.resolve_note_midi(ghost).unwrap_or(60.0);
                let target_i = midi.round() as i16;
                if let Some((ri, _)) = rows.iter().enumerate().find(|(_, r)| r.row_index == target_i)
                {
                    let nx = ((ghost.atom.at.0 - span_start.0) as f32 / span_ticks) * grid_w;
                    let nw = ((ghost.atom.dur.0 as f32 / span_ticks) * grid_w).max(20.0);
                    let ny = ri as f32 * row_h + 2.0;
                    let nh = (row_h - 4.0).max(12.0);
                    canvas = canvas.child(
                        el().size(nw, nh)
                            .radius(3.0)
                            .border(1.0, theme::dim())
                            .fill(theme::wash(0.06))
                            .opacity(0.45)
                            .absolute(nx, ny),
                    );
                }
            }
        }

        // Incoming sustains
        for sus in &s.sketch.incoming_sustains {
            let target_i = sus.pitch_midi.round() as i16;
            if let Some((ri, _)) = rows.iter().enumerate().find(|(_, r)| r.row_index == target_i) {
                let ry = ri as f32 * row_h + 2.0;
                let tail_ticks = (sus.ends_at.0 - span_start.0).max(CANONICAL_PPQ / 4) as f32;
                let tail_w = ((tail_ticks / span_ticks) * grid_w).clamp(28.0, grid_w * 0.28);
                canvas = canvas.child(
                    row()
                        .size(tail_w, (row_h - 4.0).max(12.0))
                        .px(4.0)
                        .items_center()
                        .radius(3.0)
                        .fill(theme::warn_fill())
                        .border(1.0, theme::warn())
                        .help(format!("Held note {} entering from previous bar", sus.label))
                        .absolute(1.0, ry)
                        .child(meta_mono(format!("→ {}", sus.label), theme::warn()).truncate()),
                );
            }
        }

        // Editable sketch notes sitting on their exact chromatic MIDI row
        for note in &s.sketch.notes {
            let midi = s.sketch.resolve_note_midi(note).unwrap_or(60.0);
            let target_i = midi.round() as i16;
            let Some((ri, _)) = rows
                .iter()
                .enumerate()
                .find(|(_, rd)| rd.row_index == target_i)
                .or_else(|| {
                    rows.iter()
                        .enumerate()
                        .min_by_key(|(_, rd)| (rd.row_index - target_i).abs())
                })
            else {
                continue;
            };
            let nx = ((note.atom.at.0 - span_start.0) as f32 / span_ticks) * grid_w;
            let nw = ((note.atom.dur.0 as f32 / span_ticks) * grid_w).max(26.0);
            let ny = ri as f32 * row_h + 2.0;
            let nh = (row_h - 4.0).max(14.0);
            let note_col = if note.selected {
                theme::playhead()
            } else {
                theme::track(s.selected_track)
            };
            let label = muz_sketch::format_midi_name(midi);
            let vel_pct = (note.atom.velocity * 100.0).round() as u32;
            let note_id = note.id;
            let note_vel = note.atom.velocity;
            let orig_dur = note.atom.dur.0;

            let resize_handle = el()
                .key(format!("snote-resize-{note_id}"))
                .size(8.0, nh)
                .cursor(Cursor::ResizeColumn)
                .hover_alone()
                .help("Drag edge to resize note duration")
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
                    .pl(5.0)
                    .items_center()
                    .justify_between()
                    .radius(4.0)
                    .fill(note_col)
                    .opacity(0.68 + 0.32 * note.atom.velocity)
                    .border(
                        1.0,
                        if note.selected {
                            theme::text()
                        } else {
                            theme::shade(0.35)
                        },
                    )
                    .cursor(Cursor::Grab)
                    .help(format!(
                        "{label} · velocity {vel_pct}% · drag to move, right-click to delete"
                    ))
                    .on_secondary_press_local(
                        move |st: &mut DeskState, _e: PointerEvent, _tx: &mut Tx| {
                            if st.sketch.delete_note(note_id).is_ok() {
                                st.set_status("Deleted note");
                            }
                        },
                    )
                    .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
                        let st_ticks =
                            (st.sketch.span.end.0 - st.sketch.span.start.0).max(1) as f32;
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
                    .child(meta_mono(label, theme::well()).truncate())
                    .child(resize_handle),
            );
        }

        canvas = canvas.child(
            el().key("sketch-playhead")
                .size(2.0, total_grid_h)
                .fill(theme::playhead())
                .absolute(0.0, 0.0)
                .live_offset(&s.live.sketch_playhead),
        );

        el().key("sketch-roll-scroll")
            .size(inner_w, viewport_h)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(row().size(inner_w, total_grid_h).child(gutter).child(canvas))
    };

    let mut panel = col()
        .key("sketch-panel")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(header)
        .children(notice_el)
        .child(body);

    // Anchored Track Picker Popover
    if s.sketch_track_picker_open {
        let mut list = col().w(232.0).gap(2.0);
        for (ti, tr) in s.topology.tracks.iter().enumerate() {
            let note_count = tr
                .part_id
                .as_deref()
                .and_then(|pid| s.workspace.parts.get(pid))
                .map(|p| p.events.len())
                .unwrap_or(0);
            let is_sel = ti == s.selected_track;
            list = list.child(
                row()
                    .key(format!("sketch-tp-{ti}"))
                    .w_full()
                    .h(28.0)
                    .px(8.0)
                    .items_center()
                    .justify_between()
                    .radius(5.0)
                    .fill(if is_sel {
                        theme::focus_card()
                    } else {
                        theme::bg()
                    })
                    .hover(theme::hover())
                    .press(theme::press())
                    .cursor(Cursor::Default)
                    .help(format!("Switch Sketch to {}", tr.track_id))
                    .on_press(move |st: &mut DeskState| st.sketch_pick_track(ti))
                    .child(
                        row()
                            .items_center()
                            .gap(6.0)
                            .min_w(0.0)
                            .child(dot(6.0, theme::track(ti)))
                            .child(
                                control_text(&tr.track_id, theme::text())
                                    .min_w(0.0)
                                    .truncate(),
                            ),
                    )
                    .child(meta_mono(
                        if note_count > 0 {
                            format!("{note_count}")
                        } else {
                            "—".into()
                        },
                        theme::faint(),
                    )),
            );
        }
        panel = panel.child(
            el().key("sketch-track-popover")
                .anchored_fit("sketch-track-picker-btn", Side::Bottom, Align::Start, 4.0)
                .w(248.0)
                .max_h(260.0)
                .padding(6.0)
                .radius(8.0)
                .fill(theme::raised())
                .border(1.0, theme::line_strong())
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list),
        );
    }

    panel
}
