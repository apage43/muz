//! Explicit Right Drawers for `mz desk`:
//! - `collab_rail` (`Review` drawer): timestamped/section-anchored `.muzdesk/notes`,
//!   A/B/X level-matched `BouncePlayer` requests + one-click `Pick` answers, and
//!   staged `.muzdesk/changes` (`Apply (CAS)`, `Rebase`, `Revert`).
//! - `source_drawer` (`Source` drawer): multi-file `.mz` Source Viewer with syntax
//!   highlighting across `ws.sources` + live CST override diff preview.

use crate::state::{AbxSide, DeskState, RailTab, SourceTab};
use crate::theme;
use crate::view::{badge, mono, ui_text};
use rune::{Cursor, El, GrowthSpec, ScrollSpec, TextStyle, auto_grow, col, el, row, text, text_input};

/// Explicit **NOTES & REVIEW** right drawer (`panels.review`).
pub fn collab_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let inner_w = (w - pad * 2.0).max(200.0);

    let tab_btn = |tab: RailTab, lbl: &str| {
        let active = s.rail_tab == tab;
        el().key(format!("rail-tab-{lbl}"))
            .px(6.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(if active { theme::accent() } else { theme::raised() })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.rail_tab = tab)
            .child(mono(
                lbl,
                if compact { 8.0 } else { 8.5 },
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let rail_header = row()
        .size(inner_w, 24.0)
        .items_center()
        .justify_between()
        .child(mono("NOTES & REVIEW", 9.5, 700.0, theme::faint()))
        .child(
            row()
                .gap(3.0)
                .items_center()
                .child(tab_btn(RailTab::Overview, "All"))
                .child(tab_btn(RailTab::Collab, "A/B/X"))
                .child(tab_btn(RailTab::CstInspector, "Changes"))
                .child(
                    el().key("review-close-btn")
                        .px(5.0)
                        .h(20.0)
                        .radius(4.0)
                        .center()
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.toggle_review())
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        );

    let mut body_col = col().w(inner_w).gap(gap);
    match s.rail_tab {
        RailTab::Overview | RailTab::Source => {
            body_col = body_col
                .child(requests_card(s, inner_w, compact))
                .child(notes_card(s, inner_w, compact))
                .child(changes_card(s, inner_w, compact));
        }
        RailTab::Collab => {
            body_col = body_col
                .child(requests_card(s, inner_w, compact))
                .child(notes_card(s, inner_w, compact));
        }
        RailTab::CstInspector => {
            body_col = body_col
                .child(changes_card(s, inner_w, compact))
                .child(cst_preview_card(s, inner_w, compact));
        }
    }

    col()
        .key("collab-rail")
        .size(w, h)
        .padding(pad)
        .gap(gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(rail_header)
        .child(
            el().key("collab-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(body_col),
        )
}

/// Dedicated **SOURCE & CST** right drawer (`panels.source`).
pub fn source_drawer(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let gap = if compact { 6.0 } else { 8.0 };
    let inner_w = (w - pad * 2.0).max(240.0);
    let body_h = (h - pad * 2.0 - 24.0 - gap).max(200.0);

    let sub_btn = |tab: SourceTab, lbl: &str| {
        let active = s.source_tab == tab;
        el().key(format!("src-mode-{lbl}"))
            .px(7.0)
            .h(20.0)
            .radius(4.0)
            .center()
            .fill(if active { theme::accent() } else { theme::raised() })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.source_tab = tab)
            .child(mono(
                lbl,
                if compact { 8.0 } else { 8.5 },
                650.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let header = row()
        .size(inner_w, 24.0)
        .items_center()
        .justify_between()
        .child(mono("SOURCE & CST", 9.5, 700.0, theme::faint()))
        .child(
            row()
                .gap(4.0)
                .items_center()
                .child(sub_btn(SourceTab::Source, ".mz Files"))
                .child(sub_btn(SourceTab::CstDiff, "CST Diff"))
                .child(
                    el().key("source-close-btn")
                        .px(5.0)
                        .h(20.0)
                        .radius(4.0)
                        .center()
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.toggle_source())
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        );

    let content = match s.source_tab {
        SourceTab::Source => source_viewer_card(s, inner_w, body_h, compact),
        SourceTab::CstDiff => col()
            .w(inner_w)
            .h(body_h)
            .gap(gap)
            .child(cst_preview_card(s, inner_w, compact))
            .child(changes_card(s, inner_w, compact)),
    };

    col()
        .key("source-drawer")
        .size(w, h)
        .padding(pad)
        .gap(gap)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(header)
        .child(content)
}

fn notes_card(s: &DeskState, inner_w: f32, compact: bool) -> El {
    let sec_lbl = s
        .active_section()
        .map(|sec| sec.id.as_str())
        .unwrap_or("section");
    let anchor_lbl = format!("{sec_lbl} · {}", s.selected_track_name());

    let note_field = text_input(
        &s.note_draft,
        TextStyle::new(if compact { 10.0 } else { 10.5 }, 450.0),
    )
    .key("note-draft")
    .label("Add listening note")
    .placeholder("Write note anchored to section & track…", theme::faint())
    .color(theme::text())
    .w_full()
    .min_w(0.0)
    .on_edit(|st: &mut DeskState| &mut st.note_draft)
    .on_submit(|st: &mut DeskState, _| st.save_note());

    let composer = row()
        .w_full()
        .gap(5.0)
        .items_center()
        .child(
            el().grow(1.0)
                .min_w(0.0)
                .px(6.0)
                .py(4.0)
                .radius(4.0)
                .fill(theme::well())
                .border(1.0, theme::line())
                .child(auto_grow(note_field, 1, 3)),
        )
        .child(
            el().key("save-note-btn")
                .px(8.0)
                .h(24.0)
                .radius(4.0)
                .center()
                .fill(theme::accent_fill())
                .border(1.0, theme::accent())
                .hover(theme::hover())
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut DeskState| st.save_note())
                .child(mono("Save", 8.5, 650.0, theme::text())),
        );

    let mut c = col()
        .key("notes-card")
        .w(inner_w)
        .padding(if compact { 7.0 } else { 8.0 })
        .gap(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono(
                    format!("LISTENING NOTES ({})", s.notes.len()),
                    8.5,
                    700.0,
                    theme::faint(),
                ))
                .child(badge(&anchor_lbl, theme::surface(), theme::accent(), 7.5)),
        )
        .child(composer);

    if s.notes.is_empty() {
        c = c.child(mono(
            "No listening notes yet. Add a note anchored to the current section.",
            8.5,
            450.0,
            theme::faint(),
        ));
    }

    for (ni, n) in s.notes.iter().take(6).enumerate() {
        let note_sec = n.section.clone();
        let note_span = n.span;
        let meta = match (&n.section, &n.part_id) {
            (Some(sec), Some(part)) => format!("{sec} · {part} · rev {}", n.base_revision),
            (Some(sec), None) => format!("{sec} · rev {}", n.base_revision),
            (None, Some(part)) => format!("{part} · rev {}", n.base_revision),
            (None, None) => format!("rev {}", n.base_revision),
        };
        c = c.child(
            col()
                .key(format!("note-item-{ni}"))
                .w_full()
                .px(7.0)
                .py(5.0)
                .gap(3.0)
                .radius(5.0)
                .fill(theme::surface())
                .border(1.0, theme::line())
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(mono(meta, 7.5, 600.0, theme::accent()).truncate())
                        .children((note_span.is_some() || note_sec.is_some()).then(|| {
                            el().key(format!("note-jump-{ni}"))
                                .px(5.0)
                                .py(1.5)
                                .radius(3.0)
                                .fill(theme::raised())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(move |st: &mut DeskState| {
                                    if let Some(span) = note_span {
                                        st.looping = true;
                                        st.set_loop_span(Some(span));
                                        st.seek_to_tick(span.start);
                                    } else if let Some(sec_id) = &note_sec
                                        && let Some(si) = st
                                            .topology
                                            .spine
                                            .sections
                                            .iter()
                                            .position(|sec| &sec.id == sec_id)
                                    {
                                        st.loop_section(si);
                                    }
                                })
                                .child(mono("Loop scope", 7.5, 600.0, theme::dim()))
                        })),
                )
                .child(
                    text(n.body.clone())
                        .font(TextStyle::new(if compact { 9.5 } else { 10.0 }, 450.0))
                        .color(theme::text())
                        .wrap()
                        .w_full()
                        .min_w(0.0),
                ),
        );
    }
    c
}

fn requests_card(s: &DeskState, inner_w: f32, compact: bool) -> El {
    let abx_btn = |side: AbxSide| {
        let active = s.abx.active == side;
        el().key(format!("abx-{}", side.label()))
            .size(24.0, 22.0)
            .radius(4.0)
            .center()
            .fill(if active { theme::accent() } else { theme::raised() })
            .hover(theme::hover())
            .cursor(Cursor::Pointer)
            .on_press(move |st: &mut DeskState| st.switch_abx(side))
            .child(mono(
                side.label(),
                9.0,
                700.0,
                if active { theme::well() } else { theme::dim() },
            ))
    };

    let reveal_btn = el()
        .key("abx-reveal")
        .px(7.0)
        .h(22.0)
        .radius(4.0)
        .center()
        .fill(if s.abx.revealed {
            theme::warn_fill()
        } else {
            theme::raised()
        })
        .border(
            1.0,
            if s.abx.revealed {
                theme::warn()
            } else {
                theme::line()
            },
        )
        .hover(theme::hover())
        .cursor(Cursor::Pointer)
        .on_press(|st: &mut DeskState| st.toggle_abx_reveal())
        .child(mono(
            if s.abx.revealed {
                s.abx.status_text()
            } else {
                "Reveal".into()
            },
            8.5,
            620.0,
            if s.abx.revealed {
                theme::warn()
            } else {
                theme::dim()
            },
        ));

    let abx_bar = row()
        .w_full()
        .px(6.0)
        .py(4.0)
        .gap(5.0)
        .radius(5.0)
        .items_center()
        .justify_between()
        .fill(theme::well())
        .border(
            1.0,
            if s.abx.compare_active {
                theme::ok()
            } else {
                theme::line()
            },
        )
        .child(
            row()
                .items_center()
                .gap(4.0)
                .child(abx_btn(AbxSide::A))
                .child(abx_btn(AbxSide::B))
                .child(abx_btn(AbxSide::X))
                .child(reveal_btn),
        )
        .child(
            el().key("abx-compare-btn")
                .px(7.0)
                .h(22.0)
                .radius(4.0)
                .center()
                .fill(if s.abx.compare_active {
                    theme::ok_fill()
                } else {
                    theme::raised()
                })
                .border(
                    1.0,
                    if s.abx.compare_active {
                        theme::ok()
                    } else {
                        theme::line()
                    },
                )
                .hover(theme::hover())
                .cursor(Cursor::Pointer)
                .on_press(|st: &mut DeskState| st.toggle_abx_compare())
                .child(mono(
                    if s.abx.compare_active { "Live A/B ON" } else { "Compare A/B" },
                    8.0,
                    650.0,
                    if s.abx.compare_active {
                        theme::ok()
                    } else {
                        theme::dim()
                    },
                )),
        );

    let open_count = s.open_requests_count();
    let mut c = col()
        .key("requests-card")
        .w(inner_w)
        .padding(if compact { 7.0 } else { 8.0 })
        .gap(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono("A/B/X & LISTENING REQUESTS", 8.5, 700.0, theme::faint()))
                .child(badge(
                    &format!("{open_count} open"),
                    if open_count > 0 {
                        theme::warn_fill()
                    } else {
                        theme::surface()
                    },
                    if open_count > 0 {
                        theme::warn()
                    } else {
                        theme::faint()
                    },
                    7.5,
                )),
        )
        .child(abx_bar);

    if let Some(req) = s.requests.first() {
        c = c.child(
            text(req.prompt.clone())
                .font(TextStyle::new(if compact { 9.5 } else { 10.5 }, 560.0))
                .color(theme::text())
                .wrap()
                .w_full()
                .min_w(0.0),
        );
        let mut cands = row().gap(5.0).w_full();
        for (ci, cand) in req.candidates.iter().enumerate() {
            let side = if ci == 0 || cand.id == "A" {
                AbxSide::A
            } else {
                AbxSide::B
            };
            let selected = s.abx.active == side;
            let cand_id = cand.id.clone();
            cands = cands.child(
                col()
                    .key(format!("req-cand-{}", cand.id))
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .padding(6.0)
                    .radius(5.0)
                    .fill(if selected {
                        theme::accent_fill()
                    } else {
                        theme::surface()
                    })
                    .border(1.0, if selected { theme::accent() } else { theme::line() })
                    .child(
                        el().cursor(Cursor::Pointer)
                            .on_press(move |st: &mut DeskState| {
                                if !st.abx.clips_loaded {
                                    st.load_abx_for_request(0);
                                }
                                st.switch_abx(side);
                            })
                            .child(
                                mono(
                                    &cand.label,
                                    if compact { 8.0 } else { 8.5 },
                                    580.0,
                                    theme::text(),
                                )
                                .truncate(),
                            ),
                    )
                    .child(
                        row()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(
                                el().key(format!("req-pick-{}", cand.id))
                                    .px(6.0)
                                    .py(2.0)
                                    .radius(3.0)
                                    .fill(theme::ok_fill())
                                    .border(1.0, theme::ok())
                                    .cursor(Cursor::Pointer)
                                    .hover(theme::hover())
                                    .on_press(move |st: &mut DeskState| {
                                        st.submit_request_answer(0, &cand_id)
                                    })
                                    .child(mono(
                                        format!("Pick {}", cand.id),
                                        7.5,
                                        650.0,
                                        theme::ok(),
                                    )),
                            )
                            .children(cand.recommended.then(|| {
                                mono("rec", 7.5, 600.0, theme::warn())
                            })),
                    ),
            );
        }
        c = c.child(cands);

        let comment_field = text_input(&s.answer_comment, TextStyle::new(9.5, 450.0))
            .key("answer-comment")
            .label("Request answer comment")
            .single_line()
            .placeholder("Optional answer note…", theme::faint())
            .color(theme::text())
            .w_full()
            .min_w(0.0)
            .on_edit(|st: &mut DeskState| &mut st.answer_comment);

        c = c.child(
            el().w_full()
                .px(6.0)
                .py(4.0)
                .radius(4.0)
                .fill(theme::well())
                .border(1.0, theme::line())
                .child(comment_field),
        );
    } else {
        c = c.child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(mono(
                    format!("A: {} ({:.1} LUFS)", s.abx.label_a, s.abx.lufs_a),
                    8.5,
                    500.0,
                    theme::dim(),
                ))
                .child(mono(
                    format!("B: {} ({:.1} LUFS)", s.abx.label_b, s.abx.lufs_b),
                    8.5,
                    500.0,
                    theme::dim(),
                )),
        );
    }
    c
}

fn changes_card(s: &DeskState, inner_w: f32, compact: bool) -> El {
    let mut c = col()
        .key("changes-card")
        .w(inner_w)
        .padding(if compact { 7.0 } else { 8.0 })
        .gap(5.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono("STAGED CHANGES", 8.5, 700.0, theme::faint()))
                .child(
                    row()
                        .gap(5.0)
                        .items_center()
                        .child(mono(
                            format!("{} staged", s.changes.len()),
                            8.5,
                            550.0,
                            theme::ok(),
                        ))
                        .child(
                            el().key("rebase-all-btn")
                                .px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .fill(theme::raised())
                                .border(1.0, theme::line())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(|st: &mut DeskState| st.rebase_all_changes())
                                .child(mono("Rebase", 8.0, 600.0, theme::dim())),
                        ),
                ),
        );

    if s.changes.is_empty() {
        c = c.child(mono(
            "Adjust a mixer param or click Stage Override in Sketch Roll.",
            8.5,
            450.0,
            theme::faint(),
        ));
    }

    for (ci, ch) in s.changes.iter().take(6).enumerate() {
        let (lbg, lfg, llbl) = theme::lens_colors(ch.lens_grade);
        c = c.child(
            row()
                .key(format!("chg-{ci}"))
                .w_full()
                .px(6.0)
                .py(5.0)
                .gap(5.0)
                .radius(5.0)
                .items_center()
                .justify_between()
                .fill(theme::surface())
                .border(1.0, theme::line())
                .child(
                    row()
                        .items_center()
                        .gap(5.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .child(badge(llbl, lbg, lfg, 7.5))
                        .child(
                            col()
                                .min_w(0.0)
                                .grow(1.0)
                                .child(
                                    mono(
                                        &ch.record.summary,
                                        if compact { 8.5 } else { 9.0 },
                                        600.0,
                                        theme::text(),
                                    )
                                    .truncate(),
                                )
                                .child(
                                    mono(
                                        if ch.needs_generalize {
                                            format!("{} · generalize", ch.target_file)
                                        } else {
                                            ch.target_file.clone()
                                        },
                                        7.5,
                                        450.0,
                                        theme::faint(),
                                    )
                                    .truncate(),
                                ),
                        ),
                )
                .child(
                    row()
                        .gap(3.0)
                        .child(
                            el().key(format!("chg-rev-{ci}"))
                                .px(5.0)
                                .py(2.0)
                                .radius(3.0)
                                .fill(theme::raised())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(move |st: &mut DeskState| st.revert_change_card(ci))
                                .child(mono("Revert", 7.5, 600.0, theme::dim())),
                        )
                        .child(
                            el().key(format!("chg-apply-{ci}"))
                                .px(6.0)
                                .py(2.0)
                                .radius(3.0)
                                .fill(theme::ok_fill())
                                .border(1.0, theme::ok())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(move |st: &mut DeskState| {
                                    let _ = st.apply_change_card(ci);
                                })
                                .child(mono("Apply (CAS)", 7.5, 680.0, theme::ok())),
                        ),
                ),
        );
    }
    c
}

fn cst_preview_card(s: &DeskState, inner_w: f32, compact: bool) -> El {
    let preview_src = s.sketch.preview_mz_override();
    let mut code_lines = col()
        .w_full()
        .padding(if compact { 6.0 } else { 8.0 })
        .gap(2.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line());

    for line in preview_src.lines().take(if compact { 8 } else { 14 }) {
        let color = mz_line_color(line);
        code_lines = code_lines.child(
            mono(line, if compact { 8.5 } else { 9.5 }, 520.0, color)
                .wrap()
                .w_full()
                .min_w(0.0),
        );
    }

    col()
        .key("cst-preview-card")
        .w(inner_w)
        .padding(if compact { 7.0 } else { 8.0 })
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
                .child(badge("Proj · CAS Ready", theme::ok_fill(), theme::ok(), 7.5)),
        )
        .child(code_lines)
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono(format!("rev {}", s.revision), 8.0, 500.0, theme::faint()))
                .child(
                    row()
                        .gap(4.0)
                        .child(
                            el().key("cst-stage-btn")
                                .px(7.0)
                                .py(3.0)
                                .radius(4.0)
                                .fill(theme::raised())
                                .border(1.0, theme::line())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(|st: &mut DeskState| {
                                    let _ = st.stage_sketch_override();
                                })
                                .child(mono("Stage", 8.5, 620.0, theme::dim())),
                        )
                        .child(
                            el().key("cst-apply-btn")
                                .px(7.0)
                                .py(3.0)
                                .radius(4.0)
                                .fill(theme::ok_fill())
                                .border(1.0, theme::ok())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(|st: &mut DeskState| {
                                    if st.changes.is_empty() {
                                        let _ = st.stage_sketch_override();
                                    }
                                    if !st.changes.is_empty() {
                                        let _ = st.apply_change_card(0);
                                    }
                                })
                                .child(mono("Apply (CAS)", 8.5, 680.0, theme::ok())),
                        ),
                ),
        )
}

fn source_viewer_card(s: &DeskState, inner_w: f32, avail_h: f32, compact: bool) -> El {
    let files: Vec<(&std::path::PathBuf, &String)> = s.workspace.sources.iter().collect();
    let idx = s.source_file_idx.min(files.len().saturating_sub(1));

    let mut tabs = row().w_full().gap(4.0);
    for (fi, (path, _)) in files.iter().enumerate() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("piece.mz");
        let active = fi == idx;
        tabs = tabs.child(
            el().key(format!("src-tab-{fi}"))
                .px(7.0)
                .py(3.0)
                .radius(4.0)
                .fill(if active { theme::accent_fill() } else { theme::raised() })
                .border(1.0, if active { theme::accent() } else { theme::line() })
                .hover(theme::hover())
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut DeskState| st.source_file_idx = fi)
                .child(mono(name, 8.5, 620.0, theme::text())),
        );
    }

    let active_file_path = files
        .get(idx)
        .map(|(p, _)| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "piece.mz".into());
    let lines_count = files
        .get(idx)
        .map(|(_, src)| src.lines().count())
        .unwrap_or(0);
    let row_h = if compact { 15.0 } else { 16.5 };

    let code_view = col()
        .key("mz-source-rows")
        .w_full()
        .growth(GrowthSpec::default())
        .virtual_rows(
            lines_count,
            row_h,
            |_st: &DeskState, row_i| format!("src-line-{row_i}").into(),
            move |st: &DeskState, row_i| {
                let line = st
                    .workspace
                    .sources
                    .values()
                    .nth(idx)
                    .and_then(|src| src.lines().nth(row_i))
                    .unwrap_or("");
                row()
                    .w_full()
                    .h(row_h)
                    .gap(8.0)
                    .items_center()
                    .child(mono(format!("{:>3}", row_i + 1), 8.5, 450.0, theme::faint()))
                    .child(
                        mono(
                            line,
                            if compact { 9.0 } else { 9.5 },
                            500.0,
                            mz_line_color(line),
                        )
                        .truncate(),
                    )
            },
        );

    col()
        .key("source-viewer-card")
        .size(inner_w, avail_h)
        .padding(7.0)
        .gap(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(tabs)
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(ui_text(active_file_path, 8.5, 500.0, theme::faint()).truncate())
                .child(mono(
                    format!("{lines_count} lines · {} file(s)", files.len()),
                    8.0,
                    500.0,
                    theme::faint(),
                )),
        )
        .child(
            el().key("mz-source-scroll")
                .scroll(ScrollSpec { stick_bottom: false })
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .padding(6.0)
                .radius(5.0)
                .fill(theme::well())
                .border(1.0, theme::line())
                .child(code_view),
        )
}

fn mz_line_color(line: &str) -> rune::Color {
    let t = line.trim_start();
    if t.starts_with("//") {
        theme::code_comment()
    } else if t.starts_with("piece ")
        || t.starts_with("meter ")
        || t.starts_with("tempo ")
        || t.starts_with("key ")
        || t.starts_with("form ")
        || t.starts_with("harmony ")
        || t.starts_with("patch ")
        || t.starts_with("part ")
        || t.starts_with("track ")
        || t.starts_with("bus ")
        || t.starts_with("override ")
        || t.starts_with("automate ")
        || t.starts_with("gate ")
        || t.starts_with("check ")
        || t.starts_with("score")
        || t.starts_with("drums")
        || t.starts_with("import ")
    {
        theme::code_keyword()
    } else if t.starts_with('|') {
        theme::code_ident()
    } else if t.contains('"') {
        theme::code_string()
    } else {
        theme::dim()
    }
}
