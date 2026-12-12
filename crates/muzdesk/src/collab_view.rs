//! Truthful `Review` right rail (`Rail::Review`) and `Source changes` panel.
//!
//! Fixes all review trust defects:
//! - Lists ALL requests (oldest first) and ALL notes (newest first, scrollable) — zero hidden items!
//! - Explicit editable scope chip on new notes (`Bars 17–24 · gtr_open_l ×`), NEVER hidden Sketch window!
//! - Honest A/B/X: missing candidate audio disables Compare with clear reason (NEVER substitutes!),
//!   "Level matched" only appears when LUFS is actually measured, and answering is a clear
//!   "Choose A/B" -> optional comment -> "Send answer" flow.
//! - Plain musician wording everywhere (`Apply to source`, `Update to current source`, `Discard`,
//!   `Source changes`, `Value edit`, `Passage rewrite`, `Pinned`).

use crate::source_view::mz_line_color;
use crate::state::{AbxSide, DeskState, ReviewTab};
use crate::theme;
use crate::widgets::{
    body_bold, body_text, button_disabled, button_ok, close_button, compact_button, compact_toggle,
    control_text, heading_text, link, meta_bold, meta_mono, meta_text, styled_text, tab, tag,
};
use rune::{Cursor, El, ScrollSpec, auto_grow, col, el, row, text, text_input};

/// Truthful **Review** right rail (`To answer` · `Notes` · `Pending edits`).
pub fn collab_rail(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let gap = 8.0;
    let inner_w = (w - pad * 2.0).max(200.0);

    let open_reqs = s.open_requests_count();
    let req_tab_lbl = if open_reqs > 0 {
        format!("To answer ({open_reqs})")
    } else {
        "To answer".into()
    };
    let notes_tab_lbl = if !s.notes.is_empty() {
        format!("Notes ({})", s.notes.len())
    } else {
        "Notes".into()
    };
    let edits_tab_lbl = if !s.edits.changes.is_empty() {
        format!("Edits ({})", s.edits.changes.len())
    } else {
        "Edits".into()
    };

    let rail_header = row()
        .size(inner_w, 28.0)
        .items_center()
        .justify_between()
        .child(heading_text("Review"))
        .child(
            close_button("review-close-btn", "Close Review")
                .on_press(|st: &mut DeskState| st.close_rail()),
        );

    let narrow = inner_w < 310.0;
    let tab_px = if narrow { 5.0 } else { 8.0 };
    let tabs_row = row()
        .w(inner_w)
        .h(30.0)
        .gap(if narrow { 2.0 } else { 4.0 })
        .items_center()
        .border(1.0, theme::line())
        .radius(6.0)
        .fill(theme::bg())
        .px(4.0)
        .child(
            tab(
                "rail-tab-answer",
                req_tab_lbl,
                s.shell.review_tab == ReviewTab::ToAnswer,
                open_reqs > 0,
                "Listening requests waiting for your answer",
            )
            .px(tab_px)
            .on_press(|st: &mut DeskState| st.shell.review_tab = ReviewTab::ToAnswer),
        )
        .child(
            tab(
                "rail-tab-notes",
                notes_tab_lbl,
                s.shell.review_tab == ReviewTab::Notes,
                false,
                "Timestamped and scoped listening notes",
            )
            .px(tab_px)
            .on_press(|st: &mut DeskState| st.shell.review_tab = ReviewTab::Notes),
        )
        .child(
            tab(
                "rail-tab-edits",
                edits_tab_lbl,
                s.shell.review_tab == ReviewTab::PendingEdits,
                false,
                "Pending mix and sketch edits to compare or apply to source",
            )
            .px(tab_px)
            .on_press(|st: &mut DeskState| st.shell.review_tab = ReviewTab::PendingEdits),
        );

    let mut body_col = col().w(inner_w).gap(gap);
    match s.shell.review_tab {
        ReviewTab::ToAnswer => {
            body_col = body_col.child(requests_section(s, inner_w, compact));
        }
        ReviewTab::Notes => {
            body_col = body_col.child(notes_section(s, inner_w, compact));
        }
        ReviewTab::PendingEdits => {
            body_col = body_col
                .child(changes_section(s, inner_w, compact))
                .child(source_preview_card(s, inner_w));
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
        .clip_rounded(8.0)
        .child(rail_header)
        .child(tabs_row)
        .child(
            col()
                .key("collab-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .clip_rounded(4.0)
                .child(body_col),
        )
}

/// Source changes sub-view rendered inside `Stage::Source` when `SourceTab::Changes` is selected.
pub fn source_changes_panel(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let content = col()
        .w(w)
        .gap(10.0)
        .child(changes_section(s, w, compact))
        .child(source_preview_card(s, w));

    col()
        .key("src-changes-scroll")
        .size(w, h)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.0)
        .child(content)
}

// ============================================================================
// 1. All Listening Requests & Honest A/B/X Comparison
// ============================================================================

fn requests_section(s: &DeskState, inner_w: f32, _compact: bool) -> El {
    let mut container = col().key("requests-section").w(inner_w).gap(8.0);

    if let Some(reason) = &s.abx.disabled_reason {
        container = container.child(
            body_text(reason, theme::warn())
                .key("trial-error")
                .wrap()
                .w(inner_w),
        );
    }
    if s.abx.rendering() || s.abx.clips_loaded() {
        container = container.child(
            meta_bold(s.trial_owner(), theme::text())
                .key("trial-owner")
                .wrap()
                .w(inner_w),
        );
    }
    // Active A/B/X comparator banner when clips are loaded
    if s.abx.rendering() {
        container = container.child(
            compact_button(
                "trial-cancel",
                "Cancel comparison",
                "Stop loading this pair",
            )
            .on_press(|st: &mut DeskState| st.stop_abx_compare()),
        );
    } else if s.abx.clips_loaded() {
        let abx_btn = |side: AbxSide| {
            let active = s.abx.active == side;
            compact_toggle(
                format!("abx-{}", side.label()),
                side.label(),
                active,
                format!("Switch comparison playback to {}", side.label()),
            )
            .w(34.0)
            .h(28.0)
            .help_keys([side.label()])
            .on_press(move |st: &mut DeskState| st.switch_abx(side))
        };

        let lufs_chip = if s.abx.is_level_matched() {
            Some(tag("Level matched", theme::ok_fill(), theme::ok()))
        } else {
            None
        };

        container = container.child(
            col()
                .key("abx-active-bar")
                .w(inner_w)
                .padding(10.0)
                .gap(8.0)
                .radius(6.0)
                .fill(theme::well())
                .border(
                    1.0,
                    if s.abx.compare_active {
                        theme::ok()
                    } else {
                        theme::line_strong()
                    },
                )
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap(6.0)
                        .child(
                            meta_bold(
                                if s.abx.compare_active {
                                    format!(
                                        "{} · {}",
                                        if s.abx.mode == crate::state::ListeningMode::Preference {
                                            "Preference"
                                        } else {
                                            "ABX"
                                        },
                                        s.abx.active.label()
                                    )
                                } else {
                                    "A/B/X ready (live engine active)".into()
                                },
                                if s.abx.compare_active {
                                    theme::ok()
                                } else {
                                    theme::dim()
                                },
                            )
                            .min_w(0.0)
                            .truncate(),
                        )
                        .children(lufs_chip),
                )
                .child(
                    meta_text(
                        format!("A → {}   B → {}", s.abx.label_a, s.abx.label_b),
                        theme::text(),
                    )
                    .wrap()
                    .w_full(),
                )
                .children(
                    (s.abx.mode == crate::state::ListeningMode::Discrimination).then(|| {
                        if s.abx.revealed {
                            let result = match s.abx.guess {
                                Some(side) if (side == AbxSide::B) == s.abx.hidden_x_is_b => {
                                    "Correct"
                                }
                                Some(_) => "Incorrect",
                                None => "Revealed",
                            };
                            meta_text(format!("{result} · {}", s.abx.status_text()), theme::text())
                        } else if s.abx.heard_x() {
                            row()
                                .gap(6.0)
                                .child(
                                    compact_button(
                                        "guess-a",
                                        "X is A",
                                        "Record a guess and reveal X",
                                    )
                                    .on_press(|st: &mut DeskState| st.guess_x(AbxSide::A)),
                                )
                                .child(
                                    compact_button(
                                        "guess-b",
                                        "X is B",
                                        "Record a guess and reveal X",
                                    )
                                    .on_press(|st: &mut DeskState| st.guess_x(AbxSide::B)),
                                )
                        } else {
                            meta_text("Play X to guess its identity", theme::dim())
                        }
                    }),
                )
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(4.0)
                        .child(abx_btn(AbxSide::A))
                        .child(abx_btn(AbxSide::B))
                        .child(abx_btn(AbxSide::X))
                        .child(
                            compact_toggle(
                                "abx-reveal",
                                if s.abx.revealed {
                                    "New trial"
                                } else if s.abx.mode == crate::state::ListeningMode::Preference {
                                    "Try ABX"
                                } else {
                                    "Reveal X"
                                },
                                s.abx.revealed,
                                "Reveal X without voting, or start another trial",
                            )
                            .grow(1.0)
                            .min_w(0.0)
                            .h(28.0)
                            .on_press(|st: &mut DeskState| {
                                if st.abx.mode == crate::state::ListeningMode::Preference {
                                    st.switch_abx(AbxSide::X);
                                } else {
                                    st.toggle_abx_reveal();
                                }
                            }),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .child(if s.abx.compare_active {
                            compact_button(
                                "abx-back-live",
                                "Back to live",
                                "Stop rendered comparison and return to live synthesis",
                            )
                            .grow(1.0)
                            .h(26.0)
                            .on_press(|st: &mut DeskState| st.stop_abx_compare())
                        } else {
                            compact_button(
                                "abx-resume",
                                "Resume comparison",
                                "Switch back to rendered A/B/X comparison",
                            )
                            .grow(1.0)
                            .h(26.0)
                            .on_press(|st: &mut DeskState| st.toggle_abx_compare())
                        }),
                ),
        );
    }

    if s.requests.is_empty() {
        return container.child(
            col()
                .w(inner_w)
                .padding(12.0)
                .gap(6.0)
                .radius(6.0)
                .fill(theme::bg())
                .border(1.0, theme::line())
                .child(body_bold("No listening requests", theme::text()))
                .child(body_text(
                    "When a collaborator or agent asks you to compare two options, requests appear here.",
                    theme::dim(),
                )),
        );
    }

    // List ALL requests (oldest first — zero hidden requests!)
    for (ri, req) in s.requests.iter().enumerate() {
        let answer = s.answer_for_request(&req.ulid);
        let is_answered = answer.is_some();
        let is_expanded = s.review.expanded_request_idx == ri && !is_answered;

        let status_tag = if let Some(ans) = answer {
            tag(
                format!(
                    "Answered: {}",
                    ans.chosen_candidate_id.as_deref().unwrap_or("Done")
                ),
                theme::ok_fill(),
                theme::ok(),
            )
        } else {
            tag("Needs answer", theme::cta_fill(), theme::cta())
        };

        let mut card = col()
            .key(format!("req-card-{ri}"))
            .w(inner_w)
            .padding(10.0)
            .gap(8.0)
            .radius(6.0)
            .fill(if is_expanded {
                theme::focus_card()
            } else {
                theme::bg()
            })
            .border(
                1.0,
                if !is_answered {
                    theme::cta()
                } else {
                    theme::line()
                },
            )
            .child(
                row()
                    .key(format!("req-hdr-{ri}"))
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap(6.0)
                    .hover(theme::hover_subtle())
                    .cursor(Cursor::Default)
                    .help("Expand or focus this listening request")
                    .on_press(move |st: &mut DeskState| st.focus_request(ri))
                    .child(
                        meta_mono(format!("Request #{}", ri + 1), theme::dim())
                            .help(req.ulid.clone()),
                    )
                    .child(status_tag),
            )
            .child(
                text(req.prompt.clone())
                    .font(theme::type_body_bold())
                    .color(theme::text())
                    .wrap()
                    .w_full()
                    .min_w(0.0),
            );

        if is_answered {
            if let Some(comment) = answer.and_then(|a| a.comment.as_deref()) {
                card = card.child(
                    text(comment.to_owned())
                        .font(theme::type_meta())
                        .color(theme::dim())
                        .wrap()
                        .w_full()
                        .min_w(0.0),
                );
            }
            container = container.child(card);
            continue;
        }

        // Unanswered request: show honest audio comparison button + candidate choices + send step
        if req.candidates.len() >= 2
            && req
                .candidates
                .iter()
                .filter(|c| c.audio_path.is_some())
                .count()
                < 2
        {
            card = card.child(
                body_text(
                    "Comparison unavailable. Ask for two audio files or answer without listening.",
                    theme::warn(),
                )
                .key(format!("req-unavailable-{ri}"))
                .wrap()
                .w_full(),
            );
        } else if req.candidates.len() >= 2 {
            let mut pairs = row().w_full().gap(4.0);
            for (i, a) in req.candidates.iter().enumerate() {
                for b in &req.candidates[i + 1..] {
                    if a.audio_path.is_none() || b.audio_path.is_none() {
                        continue;
                    }
                    let ids = [a.id.clone(), b.id.clone()];
                    let uid = req.ulid.clone();
                    pairs = pairs.child(
                        compact_button(
                            format!("req-compare-{ri}-{}-{}", a.id, b.id),
                            format!("{} / {}", a.id, b.id),
                            format!("Compare {} and {} at matched loudness", a.id, b.id),
                        )
                        .min_w(0.0)
                        .grow(1.0)
                        .on_press(move |st: &mut DeskState| {
                            if let Some(idx) = st.requests.iter().position(|r| r.ulid == uid) {
                                st.load_request_pair(idx, ids.clone());
                            }
                        }),
                    );
                }
            }
            card = card
                .child(meta_bold(
                    if req.blind {
                        "Blind preference · compare a pair"
                    } else {
                        "Compare a pair"
                    },
                    theme::dim(),
                ))
                .child(pairs);
        }

        let pending_choice = s
            .review
            .pending_request_choice
            .as_ref()
            .filter(|(id, _)| *id == req.ulid)
            .map(|(_, cid)| cid.as_str());

        let mut cands_col = col().w_full().gap(6.0);
        let recommended = req.visible_recommendation();
        for cand in &req.candidates {
            let chosen = pending_choice == Some(cand.id.as_str());
            let cid = cand.id.clone();
            let label = if req.blind { &cid } else { &cand.label };
            let heard = s
                .review
                .heard_candidates
                .contains(&(req.ulid.clone(), cand.id.clone()));
            cands_col = cands_col.child(
                row()
                    .key(format!("req-{ri}-cand-{}", cand.id))
                    .w_full()
                    .padding(8.0)
                    .gap(8.0)
                    .items_center()
                    .justify_between()
                    .radius(5.0)
                    .fill(if chosen {
                        theme::accent_fill()
                    } else {
                        theme::surface()
                    })
                    .border(
                        1.0,
                        if chosen {
                            theme::accent()
                        } else {
                            theme::line()
                        },
                    )
                    .child(
                        col()
                            .min_w(0.0)
                            .grow(1.0)
                            .gap(2.0)
                            .child(
                                control_text(label, theme::text())
                                    .min_w(0.0)
                                    .truncate()
                                    .help_when_truncated(label),
                            )
                            .children(heard.then(|| meta_bold("Heard", theme::ok())))
                            .children(
                                (recommended == Some(cand.id.as_str()))
                                    .then(|| meta_bold("Recommended", theme::warn())),
                            ),
                    )
                    .child(
                        compact_toggle(
                            format!("req-{ri}-choose-{}", cand.id),
                            if chosen {
                                format!("Chosen {}", cand.id)
                            } else {
                                format!("Choose {}", cand.id)
                            },
                            chosen,
                            format!(
                                "Select candidate {} (press Send answer to confirm)",
                                cand.id
                            ),
                        )
                        .hover_alone()
                        .on_press(move |st: &mut DeskState| st.select_request_candidate(ri, &cid)),
                    ),
            );
        }
        card = card.child(cands_col);

        if is_expanded || pending_choice.is_some() {
            let comment_field = text_input(&s.review.answer_comment, theme::type_body())
                .key(format!("answer-comment-{ri}"))
                .label("Optional comment")
                .single_line()
                .placeholder("Add a note with your answer…", theme::faint())
                .color(theme::text())
                .w_full()
                .min_w(0.0)
                .on_edit(|st: &mut DeskState| &mut st.review.answer_comment);

            let send_btn = if let Some(cid) = pending_choice {
                let lbl = if s.review.confirm_unauditioned_req == s.review.pending_request_choice {
                    format!("Confirm send ({cid})")
                } else {
                    format!("Send answer ({cid})")
                };
                button_ok(
                    format!("req-send-{ri}"),
                    lbl,
                    "Submit your selected answer to this listening request",
                )
                .on_press(move |st: &mut DeskState| st.send_pending_request_answer(ri))
            } else {
                button_disabled(
                    format!("req-send-dis-{ri}"),
                    "Send answer",
                    "Choose a candidate above before sending your answer",
                )
            };

            card = card
                .child(
                    el().w_full()
                        .px(8.0)
                        .py(6.0)
                        .radius(5.0)
                        .fill(theme::well())
                        .border(1.0, theme::line_strong())
                        .focus_visible_within_ring(2.0, 1.0, theme::accent())
                        .cursor(Cursor::Text)
                        .child(comment_field),
                )
                .child(row().w_full().justify_end().child(send_btn));
        }

        container = container.child(card);
    }

    container
}

// ============================================================================
// 2. All Listening Notes + Explicit Editable Scope Chip
// ============================================================================

fn notes_section(s: &DeskState, inner_w: f32, _compact: bool) -> El {
    let scope_chip = if let Some(lbl) = s.note_scope_label() {
        row()
            .key("note-scope-chip")
            .px(8.0)
            .h(24.0)
            .gap(6.0)
            .items_center()
            .radius(5.0)
            .fill(theme::surface())
            .border(1.0, theme::accent())
            .child(meta_bold(&lbl, theme::text()).truncate())
            .child(
                link(
                    "note-scope-clear",
                    "×",
                    "Remove scope anchor from this note",
                )
                .on_press(|st: &mut DeskState| st.clear_note_scope()),
            )
    } else {
        row()
            .items_center()
            .gap(6.0)
            .child(meta_text("Piece-wide note", theme::faint()))
            .child(
                link(
                    "note-scope-attach",
                    "Attach to selection",
                    "Anchor this note to the current bar selection and track",
                )
                .on_press(|st: &mut DeskState| st.reset_note_scope_to_selection()),
            )
    };

    let note_field = text_input(&s.review.note_draft, theme::type_body())
        .key("note-draft")
        .label("Add listening note")
        .placeholder("Write a note about the mix or arrangement…", theme::faint())
        .color(theme::text())
        .w_full()
        .min_w(0.0)
        .on_edit(|st: &mut DeskState| &mut st.review.note_draft)
        .on_submit(|st: &mut DeskState, _| st.save_note());

    let composer = col()
        .key("notes-composer")
        .w(inner_w)
        .padding(10.0)
        .gap(8.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .gap(6.0)
                .child(meta_bold("Scope", theme::dim()))
                .child(scope_chip),
        )
        .child(
            el().w_full()
                .px(8.0)
                .py(6.0)
                .radius(5.0)
                .fill(theme::well())
                .border(1.0, theme::line_strong())
                .focus_visible_within_ring(2.0, 1.0, theme::accent())
                .cursor(Cursor::Text)
                .child(auto_grow(note_field, 2, 4)),
        )
        .child(
            row()
                .w_full()
                .justify_between()
                .items_center()
                .child(meta_text("Enter saves note", theme::faint()))
                .child(
                    button_ok(
                        "save-note-btn",
                        "Save note",
                        "Save note anchored to the scope chip above",
                    )
                    .on_press(|st: &mut DeskState| st.save_note()),
                ),
        );

    let mut list = col().key("notes-list").w(inner_w).gap(8.0).child(composer);

    if s.notes.is_empty() {
        list = list.child(body_text("No listening notes yet.", theme::faint()));
    }

    // Render ALL notes (newest first — NO `.take(6)` cap!)
    for (ni, n) in s.notes.iter().enumerate() {
        let note_sec = n.section.clone();
        let note_span = n.span;
        let span_str = note_span.map(|sp| format!("Bars {}", s.format_span_bars(sp)));
        let sec_str = note_sec.as_deref().map(|id| s.humanized_section_name(id));
        let mut parts: Vec<String> = Vec::new();
        if let Some(sp) = span_str {
            parts.push(sp);
        } else if let Some(sec) = sec_str {
            parts.push(sec);
        }
        if let Some(p) = &n.part_id {
            parts.push(p.clone());
        }
        parts.push(format!("Revision {}", n.base_revision));
        let meta = parts.join(" · ");

        list = list.child(
            col()
                .key(format!("note-item-{ni}"))
                .w(inner_w)
                .padding(10.0)
                .gap(6.0)
                .radius(6.0)
                .fill(theme::surface())
                .border(1.0, theme::line())
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap(6.0)
                        .child(
                            meta_bold(&meta, theme::accent())
                                .min_w(0.0)
                                .truncate()
                                .help_when_truncated(&meta),
                        )
                        .children((note_span.is_some() || note_sec.is_some()).then(|| {
                            link(
                                format!("note-jump-{ni}"),
                                "Play scope",
                                "Seek and loop the bar range referenced by this note",
                            )
                            .on_press(move |st: &mut DeskState| {
                                if let Some(span) = note_span {
                                    st.transport.looping = true;
                                    st.set_loop_span(Some(span));
                                    st.seek_to_tick(span.start);
                                } else if let Some(sec_id) = &note_sec
                                    && let Some(si) = st
                                        .document
                                        .topology
                                        .spine
                                        .sections
                                        .iter()
                                        .position(|sec| &sec.id == sec_id)
                                {
                                    st.loop_section(si);
                                }
                            })
                        })),
                )
                .child(
                    text(n.body.clone())
                        .font(theme::type_body())
                        .color(theme::text())
                        .wrap()
                        .w_full()
                        .min_w(0.0),
                ),
        );
    }

    list
}

// ============================================================================
// 3. Pending Edits & Plain-Language Source Changes Preview
// ============================================================================

fn edit_scope(s: &DeskState, mutation: &muz_proto::ChangeMutation) -> String {
    use muz_proto::{ChangeMutation, ParamScope};
    match mutation {
        ChangeMutation::Param(op) => match &op.scope {
            Some(ParamScope::Linked(impact)) => {
                format!("Linked · {} controls\n{impact}", impact.controls.len())
            }
            scope => format!(
                "{} · {}.{} · {} → {}",
                if scope.is_some() {
                    "Local"
                } else {
                    "Single control"
                },
                op.node_path,
                op.param_id,
                op.from_value,
                op.to_value
            ),
        },
        ChangeMutation::Score(op) => {
            let (first, last) = s.bars_covering(op.span);
            let policy = match op.boundary_policy {
                muz_types::BoundaryPolicy::ForbidCrossingSustains => "protect held notes",
                muz_types::BoundaryPolicy::ClipIncomingSustainsAtStart => "trim held notes",
            };
            format!("{} · bars {first}–{last} · {policy}", op.part_id)
        }
    }
}

fn changes_section(s: &DeskState, inner_w: f32, _compact: bool) -> El {
    let tight_changes = inner_w < 360.0;
    let mut c = col()
        .key("changes-card")
        .w(inner_w)
        .padding(10.0)
        .gap(8.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .gap(6.0)
                .child(
                    body_bold(
                        format!("Pending edits ({})", s.edits.changes.len()),
                        theme::text(),
                    )
                    .min_w(0.0)
                    .truncate(),
                )
                .child(
                    row()
                        .gap(5.0)
                        .items_center()
                        .children((!s.edits.changes.is_empty()).then(|| {
                            compact_button(
                                "changes-compare-btn",
                                "Compare",
                                "Render A/B comparison of current source vs pending edits",
                            )
                            .px(if tight_changes { 6.0 } else { 8.0 })
                            .on_press(|st: &mut DeskState| st.prepare_live_vs_staged_abx())
                        }))
                        .child(
                            compact_button(
                                "rebase-all-btn",
                                if tight_changes {
                                    "Re-base"
                                } else {
                                    "Update to current source"
                                },
                                "Re-base pending edits onto the latest saved revision",
                            )
                            .px(if tight_changes { 6.0 } else { 8.0 })
                            .on_press(|st: &mut DeskState| st.rebase_all_changes()),
                        ),
                ),
        );

    if s.edits.changes.is_empty() {
        c = c.child(body_text(
            "Adjust a fader, pan, device parameter, or attach a sketch draft to stage an edit.",
            theme::faint(),
        ));
    }

    for (ci, ch) in s.edits.changes.iter().enumerate() {
        let (lbg, lfg, llbl) = theme::lens_colors(ch.lens_grade);
        let conflict = s.edits.rebase_conflicts.get(&ch.record.ulid);
        let message = conflict
            .map(|why| format!("Could not update this edit\n{why}"))
            .or_else(|| {
                s.audition_failure(&ch.record.ulid)
                    .map(|why| format!("Could not audition this edit\n{why}"))
            });
        let audition_failure = message.map(|msg| {
            body_text(msg, theme::bad())
                .key(format!("chg-error-{ci}"))
                .wrap()
                .w_full()
        });
        c = c.child(
            col()
                .key(format!("chg-{ci}"))
                .w_full()
                .padding(8.0)
                .gap(6.0)
                .radius(5.0)
                .fill(theme::surface())
                .border(1.0, theme::line())
                .child(
                    row()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap(6.0)
                        .child(tag(llbl, lbg, lfg))
                        .child(
                            control_text(&ch.record.summary, theme::text())
                                .min_w(0.0)
                                .grow(1.0)
                                .truncate()
                                .help_when_truncated(&ch.record.summary),
                        ),
                )
                .children(
                    ch.record
                        .mutations
                        .iter()
                        .enumerate()
                        .map(|(mi, mutation)| {
                            meta_text(edit_scope(s, mutation), theme::dim())
                                .key(format!("chg-scope-{ci}-{mi}"))
                                .wrap()
                                .w_full()
                        }),
                )
                .children(audition_failure)
                .child(
                    row()
                        .w_full()
                        .justify_end()
                        .gap(6.0)
                        .child(
                            compact_button(
                                format!("chg-rev-{ci}"),
                                "Discard",
                                "Discard this pending edit and restore the source value",
                            )
                            .hover_alone()
                            .on_press(move |st: &mut DeskState| st.revert_change_card(ci)),
                        )
                        .child(
                            button_ok(
                                format!("chg-apply-{ci}"),
                                "Apply to source",
                                "Write this edit cleanly into the piece .mz source",
                            )
                            .h(24.0)
                            .hover_alone()
                            .on_press(move |st: &mut DeskState| {
                                let _ = st.apply_change_card(ci);
                            }),
                        ),
                ),
        );
    }
    c
}

/// Lines of generated source the "Source changes" card shows.
const SOURCE_PREVIEW_LINES: usize = 12;

/// The first `max` lines of `src`, and how many lines follow them.
fn source_preview_lines(src: &str, max: usize) -> (Vec<&str>, usize) {
    let mut lines = src.lines();
    let shown = lines.by_ref().take(max).collect();
    (shown, lines.count())
}

fn source_preview_card(s: &DeskState, inner_w: f32) -> El {
    let preview_src = s.sketch.preview_mz_override();
    let mut code_lines = col()
        .w_full()
        .padding(8.0)
        .gap(2.0)
        .radius(5.0)
        .fill(theme::well())
        .border(1.0, theme::line());

    let (shown, hidden) = source_preview_lines(&preview_src, SOURCE_PREVIEW_LINES);
    for line in shown {
        code_lines = code_lines.child(
            styled_text(line, theme::type_code(), mz_line_color(line))
                .wrap()
                .w_full()
                .min_w(0.0),
        );
    }
    if hidden > 0 {
        // The preview is a cut of exact text: say so rather than end mid-edit.
        code_lines = code_lines.child(meta_text(
            format!("… {hidden} more line{}", if hidden == 1 { "" } else { "s" }),
            theme::faint(),
        ));
    }

    col()
        .key("source-changes-preview")
        .w(inner_w)
        .padding(10.0)
        .gap(8.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .child(
            row()
                .w_full()
                .items_center()
                .justify_between()
                .child(body_bold("Source changes", theme::text()))
                .child(meta_text(
                    format!("Revision {}", s.document.revision),
                    theme::faint(),
                )),
        )
        .child(code_lines)
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(6.0)
                .child(
                    compact_button(
                        "src-preview-stage",
                        "Attach to note",
                        "Stage this sketch passage as a pending edit",
                    )
                    .on_press(|st: &mut DeskState| {
                        let _ = st.stage_sketch_override();
                    }),
                )
                .child(
                    button_ok(
                        "src-preview-apply",
                        "Apply to source",
                        "Apply the top pending edit to the piece source",
                    )
                    .h(24.0)
                    .on_press(|st: &mut DeskState| {
                        if st.edits.changes.is_empty() {
                            let _ = st.stage_and_apply_sketch_override();
                        } else {
                            let _ = st.apply_change_card(0);
                        }
                    }),
                ),
        )
}

#[cfg(test)]
#[allow(non_snake_case)]
mod X_desk_source_preview_tests {
    use super::*;

    #[test]
    fn X_desk_source_changes_preview_counts_the_lines_it_leaves_out() {
        let src: String = (1..=15).map(|i| format!("line {i}\n")).collect();
        let (shown, hidden) = source_preview_lines(&src, SOURCE_PREVIEW_LINES);
        assert_eq!(shown.len(), SOURCE_PREVIEW_LINES);
        assert_eq!(shown.last(), Some(&"line 12"));
        assert_eq!(hidden, 3);

        let (shown, hidden) = source_preview_lines("a\nb", SOURCE_PREVIEW_LINES);
        assert_eq!((shown, hidden), (vec!["a", "b"], 0));
    }
}
