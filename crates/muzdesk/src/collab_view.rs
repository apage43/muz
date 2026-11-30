//! Right Collaboration, A/B/X, CST Inspector, and `.mz` Source Viewer rail.
//!
//! - Inline `.muzdesk/notes` composer (`text_input` + `auto_grow` + `Save Note`)
//! - Interactive `.muzdesk/requests` with A/B/X auditioning, one-click `Pick` answer
//!   buttons + optional comment `text_input`
//! - Staged `.muzdesk/changes` cards with `Iso` / `Proj` / `Opaque` badges and working
//!   `Apply (CAS)`, `Rebase`, and `Revert` buttons
//! - Real `.mz` Source Viewer with syntax highlighting across `ws.sources`

use crate::state::{AbxSide, DeskState, RailTab};
use crate::theme;
use crate::view::{badge, mono};
use rune::{Cursor, El, GrowthSpec, TextStyle, auto_grow, col, el, row, text, text_input};

pub fn collab_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 6.0 } else { 8.0 };
    let gap = if compact { 6.0 } else { 7.0 };
    let inner_w = w - pad * 2.0;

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
        .child(mono(".MUZDESK & CST", 9.0, 700.0, theme::faint()))
        .child(
            row()
                .gap(3.0)
                .child(tab_btn(RailTab::Overview, "All"))
                .child(tab_btn(RailTab::Collab, "Collab"))
                .child(tab_btn(RailTab::CstInspector, "CST"))
                .child(tab_btn(RailTab::Source, ".mz")),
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
                .child(notes_card(s, inner_w, compact))
                .child(requests_card(s, inner_w, compact))
                .child(changes_card(s, inner_w, compact))
                .child(cst_preview_card(s, inner_w, compact));
        }
        RailTab::Collab => {
            rail = rail
                .child(notes_card(s, inner_w, compact))
                .child(requests_card(s, inner_w, compact))
                .child(changes_card(s, inner_w, compact));
        }
        RailTab::CstInspector => {
            rail = rail
                .child(changes_card(s, inner_w, compact))
                .child(cst_preview_card(s, inner_w, compact));
        }
        RailTab::Source => {
            rail = rail.child(source_viewer_card(s, inner_w, (h - pad * 2.0 - 34.0).max(200.0), compact));
        }
    }

    rail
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
    .label("Add collaboration note")
    .placeholder("Add note anchored to section & track…", theme::faint())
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
                .py(3.0)
                .radius(4.0)
                .fill(theme::well())
                .border(1.0, theme::line())
                .child(auto_grow(note_field, 1, 3)),
        )
        .child(
            el().key("save-note-btn")
                .px(7.0)
                .h(22.0)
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
        .padding(if compact { 6.0 } else { 7.0 })
        .gap(4.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono(
                    format!("NOTES ({})", s.notes.len()),
                    8.5,
                    700.0,
                    theme::faint(),
                ))
                .child(badge(&anchor_lbl, theme::surface(), theme::accent(), 7.5)),
        )
        .child(composer);

    for (ni, n) in s.notes.iter().take(2).enumerate() {
        c = c.child(
            el().key(format!("note-item-{ni}"))
                .w_full()
                .px(5.0)
                .py(3.0)
                .radius(4.0)
                .fill(theme::surface())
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
    let mut c = col()
        .key("requests-card")
        .w(inner_w)
        .padding(if compact { 6.0 } else { 7.0 })
        .gap(5.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(mono("A/B/X & REQUESTS", 8.5, 700.0, theme::faint()))
                .child(
                    row()
                        .gap(4.0)
                        .child(
                            el().key("abx-compare-btn")
                                .px(6.0)
                                .py(2.0)
                                .radius(4.0)
                                .fill(if s.abx.compare_active {
                                    theme::ok_fill()
                                } else {
                                    theme::raised()
                                })
                                .border(1.0, if s.abx.compare_active { theme::ok() } else { theme::line() })
                                .cursor(Cursor::Pointer)
                                .on_press(|st: &mut DeskState| st.toggle_abx_compare())
                                .child(mono(
                                    if s.abx.compare_active { "Comparing" } else { "Compare A/B" },
                                    8.0,
                                    650.0,
                                    if s.abx.compare_active { theme::ok() } else { theme::dim() },
                                )),
                        )
                        .child(badge(
                            &format!("{} open", s.requests.len()),
                            theme::warn_fill(),
                            theme::warn(),
                            7.5,
                        )),
                ),
        );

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
                    .gap(3.0)
                    .padding(5.0)
                    .radius(4.0)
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
                                    560.0,
                                    theme::text(),
                                )
                                .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("req-pick-{}", cand.id))
                            .px(5.0)
                            .py(2.0)
                            .radius(3.0)
                            .fill(theme::ok_fill())
                            .cursor(Cursor::Pointer)
                            .on_press(move |st: &mut DeskState| st.submit_request_answer(0, &cand_id))
                            .child(mono(format!("Pick {}", cand.id), 7.5, 650.0, theme::ok())),
                    ),
            );
        }
        c = c.child(cands);

        // Optional answer comment field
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
                .py(3.0)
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
        .padding(if compact { 6.0 } else { 7.0 })
        .gap(4.0)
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

    for (ci, ch) in s.changes.iter().take(4).enumerate() {
        let (lbg, lfg, llbl) = theme::lens_colors(ch.lens_grade);
        c = c.child(
            row()
                .key(format!("chg-{ci}"))
                .w_full()
                .px(5.0)
                .py(4.0)
                .gap(5.0)
                .radius(4.0)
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
                                .child(mono("Rev", 7.5, 600.0, theme::dim())),
                        )
                        .child(
                            el().key(format!("chg-apply-{ci}"))
                                .px(5.0)
                                .py(2.0)
                                .radius(3.0)
                                .fill(theme::ok_fill())
                                .border(1.0, theme::ok())
                                .cursor(Cursor::Pointer)
                                .hover(theme::hover())
                                .on_press(move |st: &mut DeskState| {
                                    let _ = st.apply_change_card(ci);
                                })
                                .child(mono("Apply", 7.5, 680.0, theme::ok())),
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
        .padding(if compact { 5.0 } else { 7.0 })
        .gap(1.5)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line());

    for line in preview_src.lines().take(if compact { 6 } else { 10 }) {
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
        .grow(1.0)
        .min_h(0.0)
        .padding(if compact { 6.0 } else { 7.0 })
        .gap(5.0)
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
                .px(6.0)
                .py(2.0)
                .radius(4.0)
                .fill(if active { theme::accent_fill() } else { theme::raised() })
                .border(1.0, if active { theme::accent() } else { theme::line() })
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut DeskState| st.source_file_idx = fi)
                .child(mono(name, 8.0, 620.0, theme::text())),
        );
    }

    let lines_count = files
        .get(idx)
        .map(|(_, src)| src.lines().count())
        .unwrap_or(0);
    let row_h = if compact { 14.0 } else { 15.0 };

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
                    .gap(6.0)
                    .items_center()
                    .child(mono(format!("{:>3}", row_i + 1), 8.0, 450.0, theme::faint()))
                    .child(mono(line, if compact { 8.5 } else { 9.0 }, 500.0, mz_line_color(line)).truncate())
            },
        );

    col()
        .key("source-viewer-card")
        .size(inner_w, avail_h)
        .padding(6.0)
        .gap(5.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(tabs)
        .child(
            el().key("mz-source-scroll")
                .scroll(rune::ScrollSpec { stick_bottom: false })
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .padding(5.0)
                .radius(4.0)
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
        || t.starts_with("score")
        || t.starts_with("drums")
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
