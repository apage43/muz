//! Truthful Sketch workbench: arbitrary `[start_bar ..= end_bar]` bar ranges (1 bar up to
//! full piece), independent horizontal zoom & scroll camera, tight vertical pitch auto-fit
//! centered on sounding notes, Scale/Chord highlight overlays that never fold pitches,
//! explicit Track & Range selectors, auto-locate sounding bars with inline notice, dirty
//! draft pinning, and original-note ghosts.

use crate::lanes_view::push_contoured_note_ribbon;
use crate::state::{DeskState, SketchHighlight};
use crate::theme;
use crate::widgets::{
    body_bold, body_text, button_ok, close_button, compact_button, compact_toggle, control_mono,
    control_text, dot, heading_text, link, meta_bold, meta_mono, meta_text,
};
use muz_types::{BoundaryPolicy, CANONICAL_PPQ, ScoreTick};
use rune::{
    Align, Cursor, Drag, El, MagnifyEvent, Phase, PointerEvent, ScrollSpec, Shape, Side, Tx,
    WheelEvent, col, el, row,
};

fn handle_sketch_wheel(
    st: &mut DeskState,
    e: WheelEvent,
    origin_x: f32,
    grid_w: f32,
    max_scroll_y: f32,
) -> bool {
    if e.mods.ctrl || e.mods.cmd {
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
        st.zoom_sketch_at_x(factor, e.x, origin_x, grid_w);
        true
    } else if e.mods.shift || e.dx.abs() > 0.5 {
        let delta = if e.dx.abs() > 0.5 { -e.dx } else { -e.dy };
        if delta.abs() > 0.05 {
            st.pan_sketch(delta, grid_w);
        }
        true
    } else if max_scroll_y > 0.5 && e.dy.abs() > 1e-4 {
        let step = if e.precise { e.dy } else { e.dy * 24.0 };
        st.scroll_sketch_y(step, max_scroll_y);
        true
    } else {
        false
    }
}

fn handle_sketch_magnify(st: &mut DeskState, e: MagnifyEvent, origin_x: f32, grid_w: f32) -> bool {
    if !e.delta.is_finite() || e.delta.abs() < 1e-4 {
        return true;
    }
    let factor = (e.delta.clamp(-0.8, 0.8) * 0.372).exp();
    st.zoom_sketch_at_x(factor, e.x, origin_x, grid_w);
    true
}

/// Sizes of the Sketch panel's parts, shared by its components.
struct SketchFrame {
    inner_w: f32,
    header_h: f32,
    notice_h: f32,
    gutter_w: f32,
    base_grid_w: f32,
    viewport_h: f32,
}

impl SketchFrame {
    fn new(s: &DeskState, w: f32, h: f32, compact: bool) -> Self {
        let pad = SKETCH_PAD;

        let inner_w = (w - pad * 2.0).max(160.0);
        let header_h = 58.0;
        let has_notice = s.sketch_view.notice.is_some()
            || s.sketch_view.pinned_notice.is_some()
            || s.sketch_view.kept_draft_target.is_some();
        let notice_h = if has_notice { 28.0 } else { 0.0 };
        let gutter_w =
            (if compact { 82.0_f32 } else { 96.0_f32 }).min((inner_w * 0.28).floor().max(64.0));
        let base_grid_w = (inner_w - gutter_w).max(120.0);
        let viewport_h =
            (h - pad * 2.0 - header_h - notice_h - if has_notice { 10.0 } else { 6.0 }).max(72.0);
        Self {
            inner_w,
            header_h,
            notice_h,
            gutter_w,
            base_grid_w,
            viewport_h,
        }
    }
}

const SKETCH_PAD: f32 = 8.0;

pub fn sketch_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let f = SketchFrame::new(s, w, h, compact);
    let body = match &s.sketch_view.empty_reason {
        Some(reason) => sketch_empty_state(reason, &f),
        None => sketch_roll(s, &f),
    };
    col()
        .key("sketch-panel")
        .size(w, h)
        .padding(SKETCH_PAD)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(sketch_header(s, &f, compact))
        .children(sketch_notice(s, &f))
        .child(body)
}

/// Note count, selection and draft changes, for the header.
fn sketch_summary(s: &DeskState) -> String {
    let dirty = s.is_sketch_dirty();
    let (added, removed) = s.sketch_diff_counts();
    let selected_notes = s.sketch.selected_count();

    if s.sketch_view.empty_reason.is_some() {
        "No note part".into()
    } else if dirty || selected_notes > 0 {
        let mut parts = vec![format!("{} notes", s.sketch.notes.len())];
        if selected_notes > 0 {
            parts.push(format!("{selected_notes} selected"));
        }
        if dirty {
            if added > 0 {
                parts.push(format!("+{added} added"));
            }
            if removed > 0 {
                parts.push(format!("-{removed} removed"));
            }
            if added == 0 && removed == 0 {
                parts.push("edited".into());
            }
        }
        parts.join(" · ")
    } else {
        format!("{} notes", s.sketch.notes.len())
    }
}

/// The two header rows: range and zoom controls, then highlight, snap and draft actions.
fn sketch_header(s: &DeskState, f: &SketchFrame, compact: bool) -> El {
    col()
        .w(f.inner_w)
        .h(f.header_h)
        .gap(6.0)
        .child(sketch_range_row(s, f, compact))
        .child(sketch_edit_row(s, f))
}

/// Header row 1: title, track picker, score mute, start/end bar range, Section/All, zoom,
/// Full/Close.
fn sketch_range_row(s: &DeskState, f: &SketchFrame, compact: bool) -> El {
    let inner_w = f.inner_w;
    let (start_bar, end_bar) = s.span_to_1based_bars(s.sketch.span);
    let total_bars = s.total_bars().max(1);
    let track_name = s.selected_track_name();
    let summary_text = sketch_summary(s);
    let base_grid_w = f.base_grid_w;

    let section_span = s.sketch_active_section_span();
    let full_span = s.sketch_full_piece_span();
    let is_section_scope = s.sketch.span == section_span && section_span != full_span;
    let is_all_scope = s.sketch.span == full_span;
    let has_different_sel = s.selection.bars.is_some_and(|sel| sel != s.sketch.span);

    let sketch_geom_preview = s.sketch_geometry_for(base_grid_w);
    let sketch_zoom_label = if sketch_geom_preview.is_fit() {
        "Fit".into()
    } else {
        format!("{:.0}%", sketch_geom_preview.zoom_ratio() * 100.0)
    };

    let tight = inner_w < 760.0;
    let very_tight = inner_w < 580.0;

    let track_picker_btn = row()
        .key("sketch-track-picker-btn")
        .h(24.0)
        .px(if very_tight { 6.0 } else { 8.0 })
        .gap(4.0)
        .max_w(if very_tight {
            88.0
        } else if tight {
            116.0
        } else {
            160.0
        })
        .items_center()
        .radius(5.0)
        .fill(theme::raised())
        .border(1.0, theme::line_strong())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(format!(
            "Choose which track to inspect in Sketch ({track_name})"
        ))
        .on_press(|st: &mut DeskState| {
            st.sketch_view.track_picker_open = !st.sketch_view.track_picker_open;
        })
        .child(
            control_text(track_name, theme::text())
                .min_w(0.0)
                .truncate()
                .help_when_truncated(track_name),
        )
        .child(meta_text("▾", theme::dim()));

    let score_muted = s.is_selected_track_score_muted();
    let score_mute_btn = compact_toggle(
        "sketch-mute-score-btn",
        if score_muted {
            if tight { "Muted" } else { "Score muted" }
        } else if tight {
            "Mute"
        } else {
            "Mute score"
        },
        score_muted,
        format!(
            "Silence {track_name}'s written score while keeping its instrument & FX live for noodling"
        ),
    )
    .px(if very_tight { 5.0 } else { 7.0 })
    .on_press(|st: &mut DeskState| st.toggle_selected_track_score_mute());

    let mut row1_left = row()
        .items_center()
        .gap(if very_tight { 3.0 } else { 5.0 })
        .grow(1.0)
        .min_w(0.0)
        .clip_rounded(0.0);

    if !very_tight {
        row1_left = row1_left.child(heading_text("Sketch"));
    }

    row1_left = row1_left
        .child(track_picker_btn)
        .child(score_mute_btn)
        .children((!tight).then(|| meta_text("Bars", theme::dim())))
        .child(
            row()
                .items_center()
                .gap(2.0)
                .child(
                    compact_button("sketch-start-dec", "‹", "Earlier start bar (−1 bar)")
                        .px(if very_tight { 4.0 } else { 6.0 })
                        .on_press(|st: &mut DeskState| st.sketch_nudge_start_bar(-1)),
                )
                .child(control_mono(format!("{start_bar}"), theme::text()))
                .child(
                    compact_button("sketch-start-inc", "›", "Later start bar (+1 bar)")
                        .px(if very_tight { 4.0 } else { 6.0 })
                        .on_press(|st: &mut DeskState| st.sketch_nudge_start_bar(1)),
                ),
        )
        .child(meta_text("–", theme::dim()))
        .child(
            row()
                .items_center()
                .gap(2.0)
                .child(
                    compact_button("sketch-end-dec", "‹", "Earlier end bar (−1 bar)")
                        .px(if very_tight { 4.0 } else { 6.0 })
                        .on_press(|st: &mut DeskState| st.sketch_nudge_end_bar(-1)),
                )
                .child(control_mono(format!("{end_bar}"), theme::text()))
                .child(
                    compact_button("sketch-end-inc", "›", "Later end bar (+1 bar)")
                        .px(if very_tight { 4.0 } else { 6.0 })
                        .on_press(|st: &mut DeskState| st.sketch_nudge_end_bar(1)),
                ),
        )
        .child(
            compact_toggle(
                "sketch-scope-section",
                if very_tight { "Sec" } else { "Section" },
                is_section_scope,
                format!(
                    "Load entire active section (bars {}) into Sketch",
                    s.format_span_bars(section_span)
                ),
            )
            .px(if very_tight { 5.0 } else { 7.0 })
            .on_press(|st: &mut DeskState| st.sketch_load_active_section()),
        )
        .child(
            compact_toggle(
                "sketch-scope-all",
                "All",
                is_all_scope,
                format!("Load entire piece (bars 1–{total_bars}) into Sketch"),
            )
            .px(if very_tight { 5.0 } else { 7.0 })
            .on_press(|st: &mut DeskState| st.sketch_load_full_piece()),
        );

    if has_different_sel && !very_tight {
        row1_left = row1_left.child(
            compact_button(
                "sketch-from-selection",
                if tight { "Sel" } else { "From selection" },
                "Pull the current Arrangement bar selection into Sketch",
            )
            .px(6.0)
            .on_press(|st: &mut DeskState| st.sketch_load_selection()),
        );
    } else if !compact && inner_w >= 860.0 {
        row1_left = row1_left.child(meta_text(&summary_text, theme::dim()).min_w(0.0).truncate());
    }

    let row1_right = row()
        .items_center()
        .gap(if very_tight { 3.0 } else { 5.0 })
        .child(
            row()
                .items_center()
                .gap(2.0)
                .child(
                    compact_button(
                        "sketch-zoom-out",
                        "−",
                        "Zoom Sketch horizontally out (Ctrl+Wheel)",
                    )
                    .px(if very_tight { 5.0 } else { 6.0 })
                    .on_press(|st: &mut DeskState| st.zoom_sketch_center(0.8)),
                )
                .child(
                    compact_button(
                        "sketch-zoom-reset",
                        sketch_zoom_label,
                        "Fit entire Sketch bar range horizontally",
                    )
                    .px(if very_tight { 5.0 } else { 7.0 })
                    .on_press(|st: &mut DeskState| st.reset_sketch_zoom()),
                )
                .child(
                    compact_button(
                        "sketch-zoom-in",
                        "+",
                        "Zoom Sketch horizontally in (Ctrl+Wheel)",
                    )
                    .px(if very_tight { 5.0 } else { 6.0 })
                    .on_press(|st: &mut DeskState| st.zoom_sketch_center(1.25)),
                ),
        )
        .child(
            compact_toggle(
                "sketch-max-btn",
                if s.shell.dock_maximized {
                    "Split"
                } else {
                    "Full"
                },
                s.shell.dock_maximized,
                "Toggle full-height Sketch view",
            )
            .px(if very_tight { 5.0 } else { 9.0 })
            .on_press(|st: &mut DeskState| {
                st.shell.dock_maximized = !st.shell.dock_maximized;
                st.sync_live_bindings();
            }),
        )
        .child(
            close_button("sketch-close-btn", "Close Sketch")
                .on_press(|st: &mut DeskState| st.toggle_sketch()),
        );

    row()
        .w(inner_w)
        .h(26.0)
        .items_center()
        .justify_between()
        .gap(6.0)
        .clip_rounded(0.0)
        .child(row1_left)
        .child(row1_right)
}

/// Header row 2: highlight Off|Scale|Chord, snap, draw mode, held-note policy, undo/redo,
/// discard and attach.
fn sketch_edit_row(s: &DeskState, f: &SketchFrame) -> El {
    let inner_w = f.inner_w;
    let tight = inner_w < 740.0;
    let very_tight = inner_w < 580.0;

    let hl_btn = |hl: SketchHighlight, lbl: &str, tip: &str| {
        compact_toggle(
            format!("sketch-hl-{lbl}"),
            lbl,
            s.sketch_view.highlight == hl,
            tip,
        )
        .px(if very_tight {
            5.0
        } else if tight {
            6.0
        } else {
            9.0
        })
        .on_press(move |st: &mut DeskState| st.set_sketch_highlight(hl))
    };

    let sustain_count = s.sketch.incoming_sustains.len();
    let sustain_chip = (sustain_count > 0 && inner_w >= 540.0).then(|| {
        let trimmed = matches!(
            s.sketch.boundary_policy,
            BoundaryPolicy::ClipIncomingSustainsAtStart
        );
        compact_button(
            "sketch-policy-btn",
            if inner_w < 840.0 {
                format!("{sustain_count} held")
            } else if trimmed {
                format!("{sustain_count} held note(s) will be trimmed")
            } else {
                format!("{sustain_count} held note(s) protected")
            },
            if trimmed {
                format!("{sustain_count} held note(s) will be trimmed — click to protect")
            } else {
                format!("{sustain_count} held note(s) protected — click to trim")
            },
        )
        .px(if tight { 5.0 } else { 8.0 })
        .fill(theme::warn_fill())
        .border(1.0, theme::warn())
        .on_press(|st: &mut DeskState| st.toggle_boundary_policy())
    });

    row()
        .w(inner_w)
        .h(26.0)
        .items_center()
        .justify_between()
        .gap(6.0)
        .clip_rounded(0.0)
        .child(
            row()
                .items_center()
                .gap(if very_tight { 3.0 } else { 5.0 })
                .grow(1.0)
                .min_w(0.0)
                .clip_rounded(0.0)
                .children((!tight).then(|| meta_text("Highlight:", theme::dim())))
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
                        if tight {
                            format!("{} ▾", s.sketch.grid.label())
                        } else {
                            format!("Snap {} ▾", s.sketch.grid.label())
                        },
                        "Cycle note grid quantization snap",
                    )
                    .px(if very_tight { 5.0 } else { 8.0 })
                    .on_press(|st: &mut DeskState| st.cycle_sketch_grid()),
                )
                .child(
                    compact_toggle(
                        "sketch-draw-toggle",
                        if s.sketch_view.draw_mode {
                            "Draw"
                        } else {
                            "Select"
                        },
                        s.sketch_view.draw_mode,
                        "Toggle click-to-draw mode",
                    )
                    .px(if very_tight { 5.0 } else { 9.0 })
                    .help_keys(["D"])
                    .on_press(|st: &mut DeskState| {
                        st.sketch_view.draw_mode = !st.sketch_view.draw_mode;
                    }),
                )
                .children(sustain_chip),
        )
        .child(
            row()
                .items_center()
                .gap(if very_tight { 3.0 } else { 5.0 })
                .child(
                    compact_button(
                        "sketch-undo",
                        if very_tight { "↶" } else { "Undo" },
                        "Undo last sketch edit",
                    )
                    .px(if very_tight { 5.0 } else { 8.0 })
                    .help_keys(["Ctrl", "Z"])
                    .on_press(|st: &mut DeskState| st.undo_sketch_edit()),
                )
                .child(
                    compact_button(
                        "sketch-redo",
                        if very_tight { "↷" } else { "Redo" },
                        "Redo sketch edit",
                    )
                    .px(if very_tight { 5.0 } else { 8.0 })
                    .help_keys(["Ctrl", "Shift", "Z"])
                    .on_press(|st: &mut DeskState| st.redo_sketch_edit()),
                )
                .child(
                    compact_button(
                        "sketch-discard",
                        if very_tight { "Clear" } else { "Discard" },
                        "Discard unsaved edits in this bar window",
                    )
                    .px(if very_tight { 5.0 } else { 8.0 })
                    .on_press(|st: &mut DeskState| st.discard_sketch_draft()),
                )
                .child(
                    button_ok(
                        "sketch-stage",
                        "Attach to note",
                        "Stage this sketch as a proposal and open Review",
                    )
                    .h(24.0)
                    .px(if very_tight { 7.0 } else { 10.0 })
                    .on_press(|st: &mut DeskState| {
                        if st.stage_sketch_override().is_ok() {
                            st.shell.rail = Some(crate::state::Rail::Review);
                            st.shell.review_tab = crate::state::ReviewTab::PendingEdits;
                            st.sync_live_bindings();
                        }
                    }),
                ),
        )
}

/// The inline notice banner: a pinned dirty draft, a kept draft on another target, or where Sketch auto-located.
fn sketch_notice(s: &DeskState, f: &SketchFrame) -> Option<El> {
    let (inner_w, notice_h) = (f.inner_w, f.notice_h);

    if let Some(pin_msg) = &s.sketch_view.pinned_notice {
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
                .child(meta_bold(pin_msg, theme::text()).min_w(0.0).truncate())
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
    } else if let Some(target_path) = &s.sketch_view.kept_draft_target {
        let target_label = crate::library_tree::active_target_display(
            &s.library.entries,
            None,
            Some(target_path),
            "previous piece",
        )
        .0;
        let msg = format!("Unsaved draft kept on {target_label}");
        let jump_path = target_path.clone();
        Some(
            row()
                .key("sketch-kept-draft-banner")
                .size(inner_w, notice_h)
                .px(10.0)
                .gap(10.0)
                .items_center()
                .justify_between()
                .radius(5.0)
                .fill(theme::warn_fill())
                .border(1.0, theme::warn())
                .child(
                    meta_bold(&msg, theme::text())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&msg),
                )
                .child(
                    row()
                        .items_center()
                        .gap(8.0)
                        .child(
                            link(
                                "sketch-jump-kept-draft",
                                format!("Open {target_label}"),
                                format!("Switch back to {target_label} to resume your unsaved sketch draft"),
                            )
                            .on_press(move |st: &mut DeskState| {
                                st.sketch_view.kept_draft_target = None;
                                st.open_piece_path(&jump_path);
                            }),
                        )
                        .child(
                            link(
                                "sketch-dismiss-kept-draft",
                                "Dismiss",
                                "Dismiss this notice (your draft stays saved when you return)",
                            )
                            .on_press(|st: &mut DeskState| {
                                st.sketch_view.kept_draft_target = None;
                            }),
                        ),
                ),
        )
    } else if let Some(msg) = &s.sketch_view.notice {
        let req_label = s
            .sketch_view
            .requested_span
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
                .child(meta_bold(msg, theme::text()).min_w(0.0).truncate())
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
    }
}

fn sketch_empty_state(reason: &str, f: &SketchFrame) -> El {
    let (inner_w, viewport_h) = (f.inner_w, f.viewport_h);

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
            .on_press(|st: &mut DeskState| st.sketch_view.track_picker_open = true),
        )
}

/// Vertical and horizontal layout of the piano roll: its pitch rows, sizes, scroll offsets and
/// the horizontal camera.
struct RollLayout {
    rows: Vec<muz_sketch::RowDescriptor>,
    row_midis: Vec<f64>,
    row_h: f32,
    roll_h: f32,
    total_grid_h: f32,
    max_scroll_y: f32,
    scroll_y: f32,
    needs_vscroll: bool,
    vscroll_w: f32,
    grid_w: f32,
    geom: crate::state::TimelineGeometry,
    span_start: ScoreTick,
    span_end: ScoreTick,
    start_bar: u32,
    beats_per_bar: usize,
    total_beats: usize,
    show_hscroll: bool,
    hscroll_h: f32,
    hscroll_gap: f32,
}

impl RollLayout {
    fn new(s: &DeskState, f: &SketchFrame) -> Self {
        let (inner_w, gutter_w, viewport_h) = (f.inner_w, f.gutter_w, f.viewport_h);
        let span_start = s.sketch.span.start;
        let span_end = s.sketch.span.end;
        let (start_bar, _) = s.span_to_1based_bars(s.sketch.span);
        let show_hscroll = !s.sketch_geometry_for(f.base_grid_w).is_fit();

        let bar_ruler_h = 20.0_f32;
        let hscroll_h = if show_hscroll { 12.0 } else { 0.0 };
        let hscroll_gap = if show_hscroll { 4.0 } else { 0.0 };
        let roll_h = (viewport_h - bar_ruler_h - hscroll_h - hscroll_gap).max(72.0);

        // Tight vertical pitch auto-fit around sounding notes (±3 semitones margin)
        let needed_rows = if let Some((n_lo, n_hi)) = s.sketch.pitch_range_midi() {
            ((n_hi - n_lo + 1) + 6).max(8) as usize
        } else {
            14
        };
        let (row_h, min_rows) = if (needed_rows as f32 * 22.0) <= roll_h {
            (22.0_f32, (roll_h / 22.0).floor().max(8.0) as usize)
        } else if (needed_rows as f32 * 16.0) <= roll_h {
            ((roll_h / needed_rows as f32).clamp(16.0, 22.0), needed_rows)
        } else {
            (18.0_f32, (roll_h / 18.0).ceil().max(10.0) as usize)
        };

        let rows = s
            .sketch
            .describe_chromatic_rows_fitted(span_start, 3, min_rows);
        let total_grid_h = (rows.len() as f32 * row_h).max(roll_h);
        let max_scroll_y = (total_grid_h - roll_h).max(0.0);
        let needs_vscroll = max_scroll_y > 1.0;
        let vscroll_w = if needs_vscroll { 10.0 } else { 0.0 };
        let grid_w = (inner_w - gutter_w - vscroll_w).max(120.0);
        let geom = s.sketch_geometry_for(grid_w);
        let scroll_y = s.effective_sketch_scroll_y(&rows, row_h, roll_h);
        let row_midis: Vec<f64> = rows.iter().map(|r| r.midi_hint).collect();
        let beats_per_bar = s.active_meter().beats.max(1) as usize;
        let total_beats = s.sketch_total_beats().ceil().max(1.0) as usize;
        Self {
            rows,
            row_midis,
            row_h,
            roll_h,
            total_grid_h,
            max_scroll_y,
            scroll_y,
            needs_vscroll,
            vscroll_w,
            grid_w,
            geom,
            span_start,
            span_end,
            start_bar,
            beats_per_bar,
            total_beats,
            show_hscroll,
            hscroll_h,
            hscroll_gap,
        }
    }

    /// Canvas x of absolute tick `t`.
    fn tick_to_x(&self, t: ScoreTick) -> f32 {
        let rel_beat = (t.0 - self.span_start.0) as f64 / CANONICAL_PPQ as f64;
        self.geom.beat_to_x(rel_beat)
    }

    /// Index of the row showing MIDI pitch `midi`, or the nearest row when it is off the
    /// fitted range and `nearest`.
    fn row_of(&self, midi: f64, nearest: bool) -> Option<usize> {
        let target_i = midi.round() as i16;
        self.rows
            .iter()
            .position(|rd| rd.row_index == target_i)
            .or_else(|| {
                nearest
                    .then(|| {
                        self.rows
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, rd)| (rd.row_index - target_i).abs())
                            .map(|(ri, _)| ri)
                    })
                    .flatten()
            })
    }
}

/// The zoomable, vertically auto-centred piano roll: bar and chord ruler, pitch gutter,
/// canvas and scrollbars.
fn sketch_roll(s: &DeskState, f: &SketchFrame) -> El {
    let r = RollLayout::new(s, f);
    let roll_row = row()
        .size(f.inner_w, r.roll_h)
        .child(sketch_gutter(s, f, &r))
        .child(sketch_canvas(s, &r))
        .children(sketch_vscroll(&r));
    col()
        .key("sketch-roll-container")
        .size(f.inner_w, f.viewport_h)
        .child(sketch_ruler(s, f, &r))
        .child(roll_row)
        .children(r.show_hscroll.then(|| el().h(r.hscroll_gap)))
        .children(sketch_hscroll(f, &r))
}

/// Top strip: bar numbers and the chord symbols of the window.
fn sketch_ruler(s: &DeskState, f: &SketchFrame, r: &RollLayout) -> El {
    let (inner_w, gutter_w) = (f.inner_w, f.gutter_w);
    let RollLayout {
        grid_w,
        geom,
        span_start,
        span_end,
        start_bar,
        beats_per_bar,
        total_beats,
        needs_vscroll,
        vscroll_w,
        ..
    } = *r;
    let bar_ruler_h = 20.0_f32;
    let tick_to_x = |t: ScoreTick| r.tick_to_x(t);

    let mut window_chords: Vec<(ScoreTick, String)> = Vec::new();
    if let Some(first_ch) = s.topology.spine.chord_at(&s.sketch.part_id, span_start) {
        window_chords.push((span_start, first_ch.symbol.clone()));
    }
    for sec in &s.topology.spine.sections {
        if sec.span.end <= span_start || sec.span.start >= span_end {
            continue;
        }
        for (tick, ch) in &sec.harmony {
            let Some(ch) = ch else { continue };
            if *tick > span_start
                && *tick < span_end
                && window_chords.last().map(|(_, sym)| sym.as_str()) != Some(ch.symbol.as_str())
            {
                window_chords.push((*tick, ch.symbol.clone()));
            }
        }
    }

    let mut bar_ruler = el()
        .key("sketch-bar-ruler")
        .size(grid_w, bar_ruler_h)
        .fill(theme::surface())
        .border(1.0, theme::line())
        .clip_rounded(0.0)
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            handle_sketch_wheel(st, e, 0.0, grid_w, 0.0)
        })
        .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
            handle_sketch_magnify(st, e, 0.0, grid_w)
        });

    let bar_px = (beats_per_bar as f64 * geom.px_per_beat) as f32;
    let bar_label_step: usize = if bar_px >= 42.0 {
        1
    } else if bar_px >= 22.0 {
        2
    } else {
        4
    };

    for b in (0..=total_beats).step_by(beats_per_bar) {
        let bx = geom.beat_to_x(b as f64);
        if bx < -2.0 || bx > grid_w + 2.0 {
            continue;
        }
        bar_ruler = bar_ruler.child(
            el().size(1.0, bar_ruler_h)
                .fill(theme::line_strong())
                .absolute(bx, 0.0),
        );
        let bar_idx = b / beats_per_bar;
        if b < total_beats && bar_idx % bar_label_step == 0 && bx <= grid_w - 22.0 {
            let bar_num = start_bar + bar_idx as u32;
            bar_ruler = bar_ruler.child(
                meta_mono(format!("{bar_num}"), theme::faint()).absolute((bx + 4.0).max(2.0), 3.0),
            );
        }
    }

    // Chord symbols cleanly placed along the bar ruler (never overlapping note rows!)
    let mut last_chord_x = -100.0_f32;
    for (ci, (tick, sym)) in window_chords.iter().enumerate() {
        let cx = tick_to_x(*tick);
        if cx < -12.0 || cx > grid_w - 24.0 {
            continue;
        }
        let draw_x = (cx + 24.0).max(4.0);
        if draw_x < last_chord_x + 48.0 {
            continue;
        }
        last_chord_x = draw_x;
        bar_ruler = bar_ruler.child(
            meta_bold(sym, theme::accent())
                .key(format!("sketch-ch-{ci}"))
                .absolute(draw_x.min((grid_w - 44.0).max(4.0)), 3.0),
        );
    }

    row()
        .size(inner_w, bar_ruler_h)
        .child(
            row()
                .size(gutter_w, bar_ruler_h)
                .px(6.0)
                .items_center()
                .fill(theme::surface())
                .border(1.0, theme::line())
                .child(meta_text("Pitch", theme::faint())),
        )
        .child(bar_ruler)
        .children(needs_vscroll.then(|| el().size(vscroll_w, bar_ruler_h)))
}

/// Left chromatic pitch gutter, scrolled with the canvas; a click auditions the row.
fn sketch_gutter(s: &DeskState, f: &SketchFrame, r: &RollLayout) -> El {
    let gutter_w = f.gutter_w;
    let RollLayout {
        ref rows,
        row_h,
        roll_h,
        scroll_y,
        max_scroll_y,
        grid_w,
        span_start,
        ..
    } = *r;

    let mut gutter = el()
        .key("sketch-gutter")
        .size(gutter_w, roll_h)
        .fill(theme::bg())
        .clip_rounded(0.0)
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            handle_sketch_wheel(st, e, gutter_w, grid_w, max_scroll_y)
        });

    for (ri, rd) in rows.iter().enumerate() {
        let ry = ri as f32 * row_h - scroll_y;
        if ry + row_h < -1.0 || ry > roll_h + 1.0 {
            continue;
        }
        let midi_i = rd.row_index;
        let row_bg = match s.sketch_view.highlight {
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

        let badge_hint: Option<String> = match s.sketch_view.highlight {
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
                .absolute(0.0, ry)
                .on_drag(
                    move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                        Phase::Down => st.audition_sketch_pitch(midi_pitch, 0.8),
                        Phase::Up => st.release_sketch_pitch(midi_pitch),
                        Phase::Move => {}
                    },
                )
                .child(meta_mono(
                    &rd.label,
                    if rd.is_root && s.sketch_view.highlight != SketchHighlight::Off {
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
    gutter
}

/// The piano-roll canvas: marquee selection and click-to-draw, then its layers.
fn sketch_canvas(s: &DeskState, r: &RollLayout) -> El {
    let RollLayout {
        ref row_midis,
        row_h,
        roll_h,
        scroll_y,
        max_scroll_y,
        grid_w,
        ..
    } = *r;

    let row_midis_for_add = row_midis.clone();
    let draw_mode = s.sketch_view.draw_mode;
    let mut canvas = el()
        .key("sketch-canvas")
        .size(grid_w, roll_h)
        .fill(theme::well())
        .border(1.0, theme::line())
        .clip_rounded(0.0)
        .cursor(if draw_mode {
            Cursor::Crosshair
        } else {
            Cursor::Default
        })
        .on_wheel(move |st: &mut DeskState, e: WheelEvent, _tx: &mut Tx| {
            handle_sketch_wheel(st, e, 0.0, grid_w, max_scroll_y)
        })
        .on_magnify(move |st: &mut DeskState, e: MagnifyEvent, _tx: &mut Tx| {
            handle_sketch_magnify(st, e, 0.0, grid_w)
        })
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            if !draw_mode {
                match d.phase {
                    Phase::Down => {
                        if !tx.mods().shift {
                            st.sketch.clear_selection();
                        }
                        st.sketch_view.marquee_base = st.sketch.selected_ids();
                        st.sketch_view.marquee = Some((d.x, d.y, d.x, d.y));
                    }
                    Phase::Move => {
                        if let Some((x0, y0, _, _)) = st.sketch_view.marquee {
                            let x1 = d.x.clamp(0.0, grid_w);
                            let y1 = d.y.clamp(0.0, roll_h);
                            st.sketch_view.marquee = Some((x0, y0, x1, y1));
                            if (x1 - x0).abs() > 2.0 || (y1 - y0).abs() > 2.0 {
                                st.apply_sketch_marquee(
                                    x0,
                                    y0,
                                    x1,
                                    y1,
                                    grid_w,
                                    row_h,
                                    scroll_y,
                                    &row_midis_for_add,
                                );
                            }
                        }
                    }
                    Phase::Up => {
                        if let Some((x0, y0, _, _)) = st.sketch_view.marquee.take() {
                            if d.cancelled() {
                                st.sketch.select_ids(&st.sketch_view.marquee_base);
                            } else {
                                let x1 = d.x.clamp(0.0, grid_w);
                                let y1 = d.y.clamp(0.0, roll_h);
                                if (x1 - x0).abs() > 2.0 || (y1 - y0).abs() > 2.0 {
                                    let count = st.apply_sketch_marquee(
                                        x0,
                                        y0,
                                        x1,
                                        y1,
                                        grid_w,
                                        row_h,
                                        scroll_y,
                                        &row_midis_for_add,
                                    );
                                    if count > 0 {
                                        st.set_status(format!("Selected {count} sketch note(s)"));
                                    }
                                }
                            }
                        }
                        st.sketch_view.marquee_base.clear();
                    }
                }
                return;
            }
            let ri = (((d.y + scroll_y) / row_h).floor() as isize)
                .clamp(0, row_midis_for_add.len().saturating_sub(1) as isize)
                as usize;
            let midi = row_midis_for_add.get(ri).copied().unwrap_or(60.0);
            match d.phase {
                Phase::Down => {
                    let g = st.sketch_geometry_for(grid_w);
                    let rel_beat = g.x_to_beat(d.x);
                    let at = ScoreTick(
                        st.sketch.span.start.0 + (rel_beat * CANONICAL_PPQ as f64).round() as i64,
                    );
                    let dur = st.sketch.grid.ticks().max(ScoreTick(CANONICAL_PPQ / 4));
                    let snap = !tx.mods().alt;
                    if let Ok(id) = st.sketch.add_note_midi(midi, at, dur, 0.82, snap) {
                        let _ = st.sketch.select_only(id);
                        st.sync_sketch_draft();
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
    canvas = sketch_row_bands(canvas, s, r);
    canvas = sketch_grid_lines(canvas, r);
    if s.is_sketch_dirty() {
        canvas = sketch_ghost_notes(canvas, s, r);
    }
    canvas = sketch_incoming_sustains(canvas, s, r);
    canvas = sketch_contour_ribbons(canvas, s, r);
    let vocal_tr = s.vocals.track_by_index(s.selected_track);
    for note in &s.sketch.notes {
        if let Some(note_el) = sketch_note(s, r, note, vocal_tr) {
            canvas = canvas.child(note_el);
        }
    }

    // Active box-select marquee rectangle
    if let Some((x0, y0, x1, y1)) = s.sketch_view.marquee {
        let rx = x0.min(x1);
        let ry = y0.min(y1);
        let rw = (x1 - x0).abs();
        let rh = (y1 - y0).abs();
        if rw > 2.0 || rh > 2.0 {
            canvas = canvas.child(
                el().key("sketch-marquee")
                    .size(rw.max(1.0), rh.max(1.0))
                    .radius(2.0)
                    .fill(theme::accent_fill())
                    .border(1.0, theme::accent())
                    .opacity(0.65)
                    .absolute(rx, ry),
            );
        }
    }

    // Live 60fps playhead
    canvas = canvas.child(
        el().key("sketch-playhead")
            .size(2.0, roll_h)
            .fill(theme::playhead())
            .absolute(0.0, 0.0)
            .live_offset(&s.live.sketch_playhead),
    );
    canvas
}

/// Visible pitch row bands, tinted by the highlight mode.
fn sketch_row_bands(mut canvas: El, s: &DeskState, r: &RollLayout) -> El {
    let RollLayout {
        ref rows,
        row_h,
        roll_h,
        scroll_y,
        grid_w,
        ..
    } = *r;

    for (ri, rd) in rows.iter().enumerate() {
        let ry = ri as f32 * row_h - scroll_y;
        if ry + row_h < -1.0 || ry > roll_h + 1.0 {
            continue;
        }
        let band_fill = match s.sketch_view.highlight {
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
    canvas
}

/// Beat and bar lines (beat lines are skipped when zoomed far out).
fn sketch_grid_lines(mut canvas: El, r: &RollLayout) -> El {
    let RollLayout {
        roll_h,
        grid_w,
        geom,
        beats_per_bar,
        total_beats,
        ..
    } = *r;

    let show_beat_lines = geom.px_per_beat >= 16.0;
    let beat_step = if show_beat_lines { 1 } else { beats_per_bar };
    for b in (0..=total_beats).step_by(beat_step) {
        let bx = geom.beat_to_x(b as f64);
        if bx < -2.0 || bx > grid_w + 2.0 {
            continue;
        }
        let is_bar = b % beats_per_bar == 0;
        canvas = canvas.child(
            el().size(if is_bar { 1.5 } else { 1.0 }, roll_h)
                .fill(if is_bar {
                    theme::line_strong()
                } else {
                    theme::line()
                })
                .absolute(bx, 0.0),
        );
    }
    canvas
}

/// The piece's original notes, as ghosts behind an edited draft.
fn sketch_ghost_notes(mut canvas: El, s: &DeskState, r: &RollLayout) -> El {
    let RollLayout {
        row_h,
        roll_h,
        scroll_y,
        grid_w,
        ..
    } = *r;
    let tick_to_x = |t: ScoreTick| r.tick_to_x(t);
    for ghost in &s.sketch_baseline_notes {
        let midi = s.sketch.resolve_note_midi(ghost).unwrap_or(60.0);
        if let Some(ri) = r.row_of(midi, false) {
            let nx = tick_to_x(ghost.atom.at);
            let nx1 = tick_to_x(ScoreTick(ghost.atom.at.0 + ghost.atom.dur.0));
            if nx1 < -4.0 || nx > grid_w + 4.0 {
                continue;
            }
            let ny = ri as f32 * row_h - scroll_y + 2.0;
            let nh = (row_h - 4.0).max(10.0);
            if ny + nh < 0.0 || ny > roll_h {
                continue;
            }
            let nw = (nx1 - nx).max(8.0);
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
    canvas
}

/// Notes held into the window from before it.
fn sketch_incoming_sustains(mut canvas: El, s: &DeskState, r: &RollLayout) -> El {
    let RollLayout {
        row_h,
        roll_h,
        scroll_y,
        grid_w,
        span_start,
        ..
    } = *r;
    let tick_to_x = |t: ScoreTick| r.tick_to_x(t);
    for sus in &s.sketch.incoming_sustains {
        if let Some(ri) = r.row_of(sus.pitch_midi, false) {
            let ry = ri as f32 * row_h - scroll_y + 2.0;
            let nh = (row_h - 4.0).max(10.0);
            if ry + nh < 0.0 || ry > roll_h {
                continue;
            }
            let x0 = tick_to_x(span_start);
            let x1 = tick_to_x(sus.ends_at);
            if x1 < 0.0 || x0 > grid_w {
                continue;
            }
            let tail_w = (x1 - x0).clamp(24.0, (grid_w * 0.28).max(24.0));
            canvas = canvas.child(
                row()
                    .size(tail_w, nh)
                    .px(4.0)
                    .items_center()
                    .radius(3.0)
                    .fill(theme::warn_fill())
                    .border(1.0, theme::warn())
                    .help(format!(
                        "Held note {} entering from previous bar",
                        sus.label
                    ))
                    .absolute(x0.max(1.0), ry)
                    .child(meta_mono(format!("→ {}", sus.label), theme::warn()).truncate()),
            );
        }
    }
    canvas
}

/// Vector ribbons for notes with performed pitch bend, vibrato, glide or swells.
fn sketch_contour_ribbons(mut canvas: El, s: &DeskState, r: &RollLayout) -> El {
    let RollLayout {
        row_h,
        roll_h,
        scroll_y,
        grid_w,
        ..
    } = *r;
    let tick_to_x = |t: ScoreTick| r.tick_to_x(t);

    let mut sketch_contour_shape = Shape::new();
    let mut has_contoured_notes = false;
    for note in &s.sketch.notes {
        let midi = s.sketch.resolve_note_midi(note).unwrap_or(60.0);
        let Some(contour) = s.note_contour_for_sketch_note(s.selected_track, note.atom.at, midi)
        else {
            continue;
        };
        let Some(ri) = r.row_of(midi, true) else {
            continue;
        };

        let nx = tick_to_x(note.atom.at);
        let nx1 = tick_to_x(ScoreTick(note.atom.at.0 + note.atom.dur.0));
        if nx1 < -4.0 || nx > grid_w + 4.0 {
            continue;
        }
        let ny = ri as f32 * row_h - scroll_y + 2.0;
        let nh = (row_h - 4.0).max(12.0);
        if ny + nh < -row_h * 3.0 || ny > roll_h + row_h * 3.0 {
            continue;
        }
        let note_col = if note.selected {
            theme::accent()
        } else {
            theme::track(s.selected_track)
        };
        let alpha = 0.72 + 0.28 * note.atom.velocity;
        sketch_contour_shape = push_contoured_note_ribbon(
            sketch_contour_shape,
            contour,
            nx,
            nx1.max(nx + 8.0),
            ny + nh * 0.5,
            nh,
            row_h,
            1.0,
            (roll_h - 1.0).max(2.0),
            note_col,
            alpha,
        );
        has_contoured_notes = true;
    }
    if has_contoured_notes {
        canvas = canvas.child(
            rune::canvas(sketch_contour_shape)
                .key("sketch-contoured-ribbons")
                .size(grid_w, roll_h)
                .absolute(0.0, 0.0),
        );
    }
    canvas
}

/// One editable note on its chromatic row: drag to move, edge to resize, right-click to delete.
fn sketch_note(
    s: &DeskState,
    r: &RollLayout,
    note: &muz_sketch::SketchNote,
    vocal_tr: Option<&crate::vocals::DeskVocalTrack>,
) -> Option<El> {
    let RollLayout {
        row_h,
        roll_h,
        scroll_y,
        grid_w,
        ..
    } = *r;
    let tick_to_x = |t: ScoreTick| r.tick_to_x(t);
    let midi = s.sketch.resolve_note_midi(note).unwrap_or(60.0);
    let ri = r.row_of(midi, true)?;

    let nx = tick_to_x(note.atom.at);
    let nx1 = tick_to_x(ScoreTick(note.atom.at.0 + note.atom.dur.0));
    if nx1 < -4.0 || nx > grid_w + 4.0 {
        return None;
    }
    let ny = ri as f32 * row_h - scroll_y + 2.0;
    let nh = (row_h - 4.0).max(12.0);
    if ny + nh < 0.0 || ny > roll_h {
        return None;
    }
    let nw = (nx1 - nx).max(8.0);
    let is_contoured = s
        .note_contour_for_sketch_note(s.selected_track, note.atom.at, midi)
        .is_some();
    let note_col = if note.selected {
        theme::accent()
    } else {
        theme::track(s.selected_track)
    };
    let label = muz_sketch::format_midi_name(midi);
    let syl_text = vocal_tr.and_then(|vt| {
        vt.syllables
            .iter()
            .find(|sy| (sy.at_tick.0 - note.atom.at.0).abs() <= CANONICAL_PPQ / 16)
            .map(|sy| sy.text.as_str())
    });
    let vel_pct = (note.atom.velocity * 100.0).round() as u32;
    let note_id = note.id;
    let note_vel = note.atom.velocity;
    let orig_dur = note.atom.dur.0;

    let resize_w = if nw >= 22.0 { 7.0 } else { 4.0 };
    let resize_handle = el()
        .key(format!("snote-resize-{note_id}"))
        .size(resize_w, nh)
        .cursor(Cursor::ResizeColumn)
        .hover_alone()
        .help("Drag edge to resize note duration")
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let g = st.sketch_geometry_for(grid_w);
            match d.phase {
                Phase::Down => {
                    let _ = st.sketch.select_only(note_id);
                    st.drag_origin_tick = Some(orig_dur);
                }
                Phase::Up if !d.cancelled() => {
                    let origin = st.drag_origin_tick.take().unwrap_or(orig_dur);
                    let dt = ((d.dx as f64 / g.px_per_beat.max(1e-6)) * CANONICAL_PPQ as f64)
                        .round() as i64;
                    let new_dur = ScoreTick((origin + dt).max(CANONICAL_PPQ / 8));
                    if st
                        .sketch
                        .resize_note(note_id, new_dur, !tx.mods().alt)
                        .is_ok()
                    {
                        st.sync_sketch_draft();
                    }
                }
                Phase::Up => {
                    st.drag_origin_tick = None;
                }
                _ => {}
            }
        });

    let mut note_el = row()
        .key(format!("snote-{note_id}"))
        .size(nw, nh)
        .pl(if nw >= 28.0 { 5.0 } else { 2.0 })
        .items_center()
        .justify_between()
        .radius(3.0)
        .fill(if is_contoured {
            theme::shade(0.0)
        } else {
            note_col
        })
        .opacity(if is_contoured {
            1.0
        } else {
            0.70 + 0.30 * note.atom.velocity
        })
        .border(
            if is_contoured && !note.selected {
                0.0
            } else {
                1.0
            },
            if note.selected {
                theme::text()
            } else {
                theme::shade(0.35)
            },
        )
        .cursor(Cursor::Grab)
        .help(if let Some(syl) = syl_text {
            format!(
                "{label} · \"{syl}\" · velocity {vel_pct}% · drag to move, right-click to delete"
            )
        } else {
            format!("{label} · velocity {vel_pct}% · drag to move, right-click to delete")
        })
        .on_secondary_press_local(move |st: &mut DeskState, _e: PointerEvent, _tx: &mut Tx| {
            if st.sketch.delete_note(note_id).is_ok() {
                st.sync_sketch_draft();
                st.set_status("Deleted note");
            }
        })
        .on_drag(move |st: &mut DeskState, d: &mut Drag, tx: &mut Tx| {
            let g = st.sketch_geometry_for(grid_w);
            match d.phase {
                Phase::Down => {
                    if tx.mods().shift {
                        let _ = st.sketch.toggle_select(note_id);
                    } else if !st.sketch.is_selected(note_id) {
                        let _ = st.sketch.select_only(note_id);
                    }
                    st.audition_sketch_pitch(midi, note_vel);
                    d.data = midi as f32;
                }
                Phase::Up => {
                    st.release_sketch_pitch(d.data as f64);
                    if !d.cancelled() && (d.dx.abs() > 4.0 || d.dy.abs() > 4.0) {
                        let dt = ((d.dx as f64 / g.px_per_beat.max(1e-6)) * CANONICAL_PPQ as f64)
                            .round() as i64;
                        let dsteps = (-(d.dy / row_h).round()) as i16;
                        if st.sketch.drag_selected(dt, dsteps, !tx.mods().alt) > 0 {
                            st.sync_sketch_draft();
                        }
                    } else if !d.cancelled() && !tx.mods().shift && st.sketch.selected_count() > 1 {
                        let _ = st.sketch.select_only(note_id);
                    }
                }
                Phase::Move => {}
            }
        })
        .absolute(nx, ny);

    if let Some(syl) = syl_text {
        if nw >= 22.0 {
            let bar_label = if nw >= 64.0 {
                format!("{syl} ({label})")
            } else {
                syl.to_owned()
            };
            note_el = note_el.child(meta_bold(bar_label, theme::well()).truncate());
        } else {
            note_el = note_el.child(el().grow(1.0));
        }
    } else if nw >= 28.0 {
        note_el = note_el.child(meta_mono(label, theme::well()).truncate());
    } else {
        note_el = note_el.child(el().grow(1.0));
    }
    Some(note_el.child(resize_handle))
}

/// Vertical scrollbar, when the fitted pitch rows are taller than the roll.
fn sketch_vscroll(r: &RollLayout) -> Option<El> {
    let RollLayout {
        roll_h,
        total_grid_h,
        scroll_y,
        max_scroll_y,
        needs_vscroll,
        vscroll_w,
        ..
    } = *r;

    needs_vscroll.then(|| {
        let thumb_h = ((roll_h / total_grid_h.max(1.0)) * roll_h)
            .clamp(24.0_f32.min(roll_h.max(0.0)), roll_h.max(0.0));
        let avail_y = (roll_h - thumb_h).max(1.0);
        let thumb_y = ((scroll_y / max_scroll_y.max(1e-6)) * avail_y).clamp(0.0, avail_y);
        let init_sy = scroll_y;
        el().key("sketch-vscroll-track")
            .size(vscroll_w, roll_h)
            .fill(theme::well())
            .border(1.0, theme::line())
            .cursor(Cursor::Default)
            .help("Drag to scroll pitch range vertically")
            .on_drag(
                move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                    Phase::Down => {
                        if d.y >= thumb_y && d.y <= thumb_y + thumb_h {
                            d.data = init_sy;
                        } else {
                            let next = (((d.y - thumb_h * 0.5) / avail_y) * max_scroll_y)
                                .clamp(0.0, max_scroll_y);
                            d.data = next;
                            st.set_sketch_scroll_y(next, max_scroll_y);
                        }
                    }
                    Phase::Move => {
                        let next =
                            (d.data + (d.dy / avail_y) * max_scroll_y).clamp(0.0, max_scroll_y);
                        st.set_sketch_scroll_y(next, max_scroll_y);
                    }
                    Phase::Up => {}
                },
            )
            .child(
                el().key("sketch-vscroll-thumb")
                    .size(vscroll_w - 4.0, thumb_h)
                    .radius(3.0)
                    .fill(theme::raised())
                    .border(1.0, theme::line_strong())
                    .hover(theme::hover())
                    .absolute(2.0, thumb_y),
            )
    })
}

/// Horizontal scrollbar, when Sketch is zoomed in.
fn sketch_hscroll(f: &SketchFrame, r: &RollLayout) -> Option<El> {
    let (inner_w, gutter_w) = (f.inner_w, f.gutter_w);
    let RollLayout {
        grid_w,
        geom,
        show_hscroll,
        hscroll_h,
        ..
    } = *r;

    show_hscroll.then(|| {
        let total_b = geom.total_beats.max(1.0);
        let vis_b = geom.visible_beats().min(total_b);
        let thumb_w = ((vis_b / total_b) as f32 * grid_w)
            .clamp(28.0_f32.min(grid_w.max(0.0)), grid_w.max(0.0));
        let max_sb = geom.max_scroll_beat().max(1e-6);
        let avail_px = (grid_w - thumb_w).max(1.0);
        let thumb_x = ((geom.scroll_beat / max_sb) as f32 * avail_px).clamp(0.0, avail_px);
        let init_sb = geom.scroll_beat;

        let track = el()
            .key("sketch-hscroll-track")
            .size(grid_w, hscroll_h)
            .radius(4.0)
            .fill(theme::well())
            .border(1.0, theme::line())
            .clip_rounded(4.0)
            .cursor(Cursor::Default)
            .help("Drag to scroll Sketch horizontally (Shift+Wheel)")
            .on_drag(move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| {
                let g = st.sketch_geometry_for(grid_w);
                if g.is_fit() {
                    return;
                }
                let max_s = g.max_scroll_beat().max(1e-6);
                let tw = ((g.visible_beats() / g.total_beats.max(1.0)) as f32 * grid_w)
                    .clamp(28.0_f32.min(grid_w.max(0.0)), grid_w.max(0.0));
                let av = (grid_w - tw).max(1.0);
                match d.phase {
                    Phase::Down => {
                        let cur_tx = ((g.scroll_beat / max_s) as f32) * av;
                        if d.x >= cur_tx && d.x <= cur_tx + tw {
                            d.data = init_sb as f32;
                        } else {
                            let target = ((d.x / grid_w.max(1.0)) as f64) * g.total_beats
                                - g.visible_beats() * 0.5;
                            let clamped = target.clamp(0.0, max_s);
                            d.data = clamped as f32;
                            st.set_sketch_scroll_beat(clamped);
                        }
                    }
                    Phase::Move => {
                        let delta_b = (d.dx / av) as f64 * max_s;
                        st.set_sketch_scroll_beat(d.data as f64 + delta_b);
                    }
                    Phase::Up => {}
                }
            })
            .child(
                el().key("sketch-hscroll-thumb")
                    .size(thumb_w, hscroll_h - 4.0)
                    .radius(3.0)
                    .fill(theme::raised())
                    .border(1.0, theme::line_strong())
                    .hover(theme::hover())
                    .absolute(thumb_x, 2.0),
            );

        row()
            .key("sketch-hscroll-row")
            .size(inner_w, hscroll_h)
            .items_center()
            .child(el().size(gutter_w, hscroll_h))
            .child(track)
    })
}

/// Track picker overlay hoisted to `desk-root` so it never clips when `dock_h < 300px`,
/// with backdrop click dismissal (`on_background_press`) and `Esc` dismissal.
pub fn sketch_track_picker_overlay(s: &DeskState) -> Option<El> {
    if !s.sketch_view.track_picker_open || s.shell.dock != Some(crate::state::Dock::Sketch) {
        return None;
    }
    let mut list = col().w(232.0).gap(2.0);
    for (ti, tr) in s.topology.tracks.iter().enumerate() {
        let note_count = tr
            .part_id
            .as_deref()
            .and_then(|pid| s.workspace.parts.get(pid))
            .map(|p| p.score.events.len())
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
    Some(
        el().key("sketch-track-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(theme::shade(0.12))
            .on_background_press(|st: &mut DeskState| st.sketch_view.track_picker_open = false)
            .child(
                col()
                    .key("sketch-track-popover")
                    .modal(true, |st: &mut DeskState| {
                        st.sketch_view.track_picker_open = false
                    })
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
            ),
    )
}
