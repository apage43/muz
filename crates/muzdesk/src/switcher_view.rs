//! Piece Switcher (`Ctrl+K` modal overlay with `text_input` + `virtual_rows`)
//! and virtualized, filterable, keyboard-navigable Library tree sidebar drawer.
//!
//! All typography strictly adheres to the `11.0px` floor via `theme::type_*()`.

use crate::keys::{on_library_filter_key, on_library_tree_key, submit_library_filter};
use crate::library_tree::{
    LIBRARY_FILTER_KEY, LIBRARY_ROWS_KEY, LIBRARY_TREE_KEY, TREE_ROW_H, TreeNodeKind,
    open_library_target,
};
use crate::state::DeskState;
use crate::theme;
use crate::widgets::{
    body_bold, body_text, close_button, compact_button, control_text, dot, heading_text, link,
    meta_bold, meta_mono, meta_text, tag,
};
use rune::{Cursor, El, GrowthSpec, ScrollSpec, col, el, row, text_input};

const SWITCHER_ROW_H: f32 = 48.0;

/// Collapsible left Library tree drawer with inline filter, virtualized rows,
/// grouping/form-only folders, archived dimming, and focused tree navigation.
pub fn library_drawer(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let inner_w = (w - pad * 2.0).max(160.0);

    let title_row = row()
        .w(inner_w)
        .justify_between()
        .items_center()
        .gap(6.0)
        .child(
            row()
                .items_center()
                .gap(6.0)
                .min_w(0.0)
                .grow(1.0)
                .child(heading_text("Library"))
                .children(s.library.primary_root_label.as_deref().map(|lbl| {
                    el().px(6.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::surface())
                        .min_w(0.0)
                        .max_w(if compact { 76.0 } else { 104.0 })
                        .clip_rounded(4.0)
                        .cursor(Cursor::Default)
                        .child(
                            meta_bold(lbl, theme::dim())
                                .truncate()
                                .help_when_truncated(lbl),
                        )
                })),
        )
        .child(
            row()
                .gap(4.0)
                .child(
                    compact_button("lib-refresh-btn", "↻", "Rescan library folders for pieces")
                        .size(26.0, 24.0)
                        .px(0.0)
                        .on_press(|st: &mut DeskState| st.refresh_library()),
                )
                .child(
                    close_button("lib-drawer-close", "Close Library sidebar")
                        .on_press(|st: &mut DeskState| st.toggle_library_drawer()),
                ),
        );

    let filter_input = text_input(&s.library.tree.filter, theme::type_control())
        .key(LIBRARY_FILTER_KEY)
        .label("Filter library")
        .single_line()
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .placeholder("Filter pieces & folders…", theme::faint())
        .color(theme::text())
        .on_edit(|st: &mut DeskState| &mut st.library.tree.filter)
        .on_input_change(|st: &mut DeskState, _| st.library.tree.refilter())
        .on_input_key(on_library_filter_key)
        .on_submit(submit_library_filter);

    let filter_bar = row()
        .key("lib-filter-bar")
        .w(inner_w)
        .h(28.0)
        .px(8.0)
        .gap(4.0)
        .items_center()
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, theme::line_strong())
        .focus_visible_within_ring(1.5, 0.5, theme::accent())
        .cursor(Cursor::Text)
        .help("Filter Library tree by filename or folder (↓ to navigate tree, Esc to clear)")
        .child(filter_input)
        .children(s.library.tree.is_filtering().then(|| {
            el().key("lib-filter-clear")
                .size(20.0, 20.0)
                .radius(4.0)
                .center()
                .hover(theme::hover())
                .press(theme::press())
                .hover_alone()
                .cursor(Cursor::Default)
                .help("Clear library filter")
                .on_press(|st: &mut DeskState| st.library.tree.clear_filter())
                .child(meta_bold("×", theme::dim()))
        }));

    let visible_len = s.library.tree.visible_rows().len();
    let tree_content = if s.library.tree.is_empty() {
        el().w(inner_w)
            .px(6.0)
            .py(8.0)
            .child(body_text("No .mz pieces discovered.", theme::faint()))
    } else if visible_len == 0 {
        col()
            .w(inner_w)
            .px(6.0)
            .py(8.0)
            .gap(6.0)
            .child(body_text("No matching items.", theme::dim()))
            .child(
                link("lib-filter-reset", "Clear filter", "Show all library items")
                    .on_press(|st: &mut DeskState| st.library.tree.clear_filter()),
            )
    } else {
        col()
            .key(LIBRARY_ROWS_KEY)
            .w(inner_w)
            .growth(GrowthSpec::default())
            .virtual_rows_version((
                s.library.tree.version(),
                s.library.active_path.as_deref(),
                compact,
            ))
            .virtual_rows(
                visible_len,
                TREE_ROW_H,
                |st: &DeskState, row_i| {
                    st.library
                        .tree
                        .visible_rows()
                        .get(row_i)
                        .map(|r| r.row_key.as_str())
                        .unwrap_or("")
                        .into()
                },
                move |st: &DeskState, row_i| build_tree_row(st, row_i, inner_w, compact),
            )
    };

    let tree_scroll = col()
        .key(LIBRARY_TREE_KEY)
        .w(inner_w)
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.0)
        .focusable(true)
        .focus_ring(1.5, -1.0, theme::accent())
        .on_key(on_library_tree_key)
        .child(tree_content);

    let quick_switch = row()
        .key("lib-open-switcher")
        .w(inner_w)
        .h(28.0)
        .px(10.0)
        .radius(6.0)
        .justify_between()
        .items_center()
        .fill(theme::raised())
        .border(1.0, theme::line_strong())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help("Search and switch pieces")
        .help_keys(["Ctrl", "K"])
        .on_press(|st: &mut DeskState| st.library.open_picker())
        .child(control_text("Search pieces…", theme::dim()))
        .child(meta_mono("Ctrl+K", theme::faint()));

    col()
        .key("library-drawer")
        .size(w, h)
        .padding(pad)
        .gap(7.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(title_row)
        .child(filter_bar)
        .child(tree_scroll)
        .child(quick_switch)
}

/// Build one virtualized Library tree row with sibling chevron and body pressables
/// (zero nested pressables, bounded indentation, and full filename display).
fn build_tree_row(st: &DeskState, row_i: usize, row_w: f32, compact: bool) -> El {
    let Some(item) = st.library.tree.visible_rows().get(row_i) else {
        return el().size(row_w, TREE_ROW_H);
    };

    let is_active = st.library.active_path.as_deref() == Some(item.path.as_path());
    let is_focused = st.library.tree.focused_path() == Some(item.path.as_path());
    let is_playable = item.entry_index.is_some();
    let has_children = item.has_children;

    let indent_step = if compact { 10.0 } else { 12.0 };
    let indent_w = (item.depth.min(6) as f32) * indent_step;

    let chev_el = if has_children {
        let path_chev = item.path.clone();
        let glyph = if item.expanded { "▾" } else { "▸" };
        let tip = if item.expanded {
            format!("Collapse {}", item.label)
        } else {
            format!("Expand {}", item.label)
        };
        el().key(format!("{}-chev", item.row_key))
            .size(18.0, 24.0)
            .radius(4.0)
            .center()
            .hover(theme::hover())
            .press(theme::press())
            .hover_alone()
            .cursor(Cursor::Default)
            .help(tip)
            .on_press_tx(move |state: &mut DeskState, tx| {
                state.library.tree.set_focused_path(&path_chev);
                state.library.tree.toggle_expand(&path_chev);
                tx.focus(LIBRARY_TREE_KEY, false);
            })
            .child(meta_bold(
                glyph,
                if item.archived {
                    theme::faint()
                } else {
                    theme::dim()
                },
            ))
    } else {
        let marker = if is_active {
            dot(6.0, theme::accent())
        } else if item.form_only {
            meta_text("○", theme::faint())
        } else {
            dot(
                4.0,
                if item.archived {
                    theme::line_strong()
                } else {
                    theme::faint()
                },
            )
        };
        el().size(18.0, 24.0).center().child(marker)
    };

    let label_el = match item.kind {
        TreeNodeKind::Root => meta_bold(
            &item.label,
            if is_active {
                theme::text()
            } else if item.archived {
                theme::faint()
            } else {
                theme::dim()
            },
        ),
        TreeNodeKind::Folder => {
            if is_playable {
                control_text(
                    &item.label,
                    if is_active {
                        theme::text()
                    } else if item.archived {
                        theme::faint()
                    } else {
                        theme::dim()
                    },
                )
            } else {
                meta_bold(
                    &item.label,
                    if item.archived || item.form_only {
                        theme::faint()
                    } else {
                        theme::dim()
                    },
                )
            }
        }
        TreeNodeKind::File => {
            if is_active {
                body_bold(&item.label, theme::text())
            } else {
                body_text(
                    &item.label,
                    if item.archived {
                        theme::faint()
                    } else {
                        theme::dim()
                    },
                )
            }
        }
    }
    .min_w(0.0)
    .truncate()
    .help_when_truncated(&item.label);

    let body_tip = if is_playable {
        let where_str = if item.rel_path.is_empty() {
            item.label.clone()
        } else {
            item.rel_path.clone()
        };
        if item.archived {
            format!("Open archived {} ({where_str})", item.label)
        } else if item.kind == TreeNodeKind::File {
            format!("Open {} ({where_str})", item.label)
        } else {
            format!("Open piece {} ({where_str})", item.label)
        }
    } else if item.form_only {
        if has_children {
            format!("{} — form-only folder (click to toggle)", item.label)
        } else {
            format!("{} — form-only folder (no playable tracks)", item.label)
        }
    } else if has_children {
        format!("{} (click to toggle)", item.label)
    } else {
        item.label.clone()
    };

    let trailing_badge = if item.open_requests > 0 {
        Some(tag(
            format!("{}", item.open_requests),
            theme::cta_fill(),
            theme::cta(),
        ))
    } else if item.form_only && !has_children {
        Some(meta_text("form", theme::faint()))
    } else if matches!(item.kind, TreeNodeKind::Root | TreeNodeKind::Folder)
        && !item.expanded
        && !is_playable
        && item.playable_count > 0
    {
        Some(meta_mono(
            format!("{}", item.playable_count),
            theme::faint(),
        ))
    } else {
        None
    };

    let path_body = item.path.clone();
    let body_el = row()
        .key(format!("{}-body", item.row_key))
        .grow(1.0)
        .min_w(0.0)
        .h(24.0)
        .px(4.0)
        .gap(5.0)
        .items_center()
        .justify_between()
        .radius(4.0)
        .hover(theme::hover())
        .press(theme::press())
        .hover_alone()
        .cursor(Cursor::Default)
        .help(body_tip)
        .on_press_tx(move |state: &mut DeskState, tx| {
            state.library.tree.set_focused_path(&path_body);
            tx.focus(LIBRARY_TREE_KEY, false);
            if is_playable {
                open_library_target(state, &path_body);
            } else if has_children {
                state.library.tree.toggle_expand(&path_body);
            }
        })
        .child(
            row()
                .min_w(0.0)
                .grow(1.0)
                .items_center()
                .gap(5.0)
                .children((is_active && has_children).then(|| dot(6.0, theme::accent())))
                .child(label_el),
        )
        .children(trailing_badge);

    let mut line = row()
        .size(row_w, TREE_ROW_H)
        .px(2.0)
        .gap(2.0)
        .items_center()
        .radius(5.0)
        .clip_rounded(5.0);

    if is_active {
        line = line.fill(theme::focus_card()).border(1.0, theme::accent());
    } else if is_focused {
        line = line
            .fill(theme::surface())
            .border(1.0, theme::line_strong());
    }

    if indent_w > 0.0 {
        line = line.child(el().size(indent_w, 1.0));
    }

    line.child(chev_el).child(body_el)
}

/// Modal `Ctrl+K` searchable Piece Switcher overlay.
pub fn switcher_overlay(s: &DeskState) -> Option<El> {
    let picker = s.library.picker.as_ref()?;
    let hits_len = picker.filtered.len();

    let results =
        if hits_len == 0 {
            el().px(10.0)
                .py(12.0)
                .child(body_text("No matching pieces found.", theme::dim()))
        } else {
            col()
                .key("switcher-results")
                .w_full()
                .growth(GrowthSpec::default())
                .virtual_rows_version((
                    &picker.query.text,
                    hits_len,
                    picker.selected,
                    s.library.active_path.as_deref(),
                    s.library.tree.version(),
                ))
                .virtual_rows(
                    hits_len,
                    SWITCHER_ROW_H,
                    |st: &DeskState, row_i| {
                        let p = st.library.picker.as_ref().unwrap();
                        let entry_idx = p.filtered.get(row_i).copied().unwrap_or(0);
                        format!("switcher-row-{entry_idx}").into()
                    },
                    |st: &DeskState, row_i| {
                        let p = st.library.picker.as_ref().unwrap();
                        let Some(&entry_idx) = p.filtered.get(row_i) else {
                            return el().h(SWITCHER_ROW_H);
                        };
                        let Some(entry) = st.library.entries.get(entry_idx) else {
                            return el().h(SWITCHER_ROW_H);
                        };
                        let selected = row_i == p.selected;
                        let is_current =
                            st.library.active_path.as_deref() == Some(entry.path.as_path());
                        let path = entry.path.clone();
                        let display_sub = entry
                            .path
                            .strip_prefix(&entry.root)
                            .ok()
                            .map(|r| r.to_string_lossy().replace('\\', "/"))
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| entry.name.clone());

                        row()
                            .w_full()
                            .h(SWITCHER_ROW_H - 4.0)
                            .px(10.0)
                            .gap(8.0)
                            .radius(6.0)
                            .items_center()
                            .justify_between()
                            .fill(if selected {
                                theme::focus_card()
                            } else {
                                theme::bg()
                            })
                            .border(
                                1.0,
                                if selected {
                                    theme::accent()
                                } else {
                                    theme::line()
                                },
                            )
                            .hover(theme::hover())
                            .press(theme::press())
                            .cursor(Cursor::Default)
                            .help(format!("Open {} ({display_sub})", entry.name))
                            .on_press(move |state: &mut DeskState| {
                                state.library.close_picker();
                                open_library_target(state, &path);
                            })
                            .child(
                                col()
                                    .min_w(0.0)
                                    .grow(1.0)
                                    .gap(2.0)
                                    .child(
                                        body_bold(
                                            &entry.name,
                                            if entry.archived && !selected {
                                                theme::dim()
                                            } else {
                                                theme::text()
                                            },
                                        )
                                        .truncate()
                                        .help_when_truncated(&entry.name),
                                    )
                                    .child(
                                        meta_text(&display_sub, theme::faint())
                                            .truncate()
                                            .help_when_truncated(&display_sub),
                                    ),
                            )
                            .child(
                                row()
                                    .items_center()
                                    .gap(6.0)
                                    .children(is_current.then(|| {
                                        tag("Active", theme::accent_fill(), theme::accent())
                                    }))
                                    .children(
                                        entry.archived.then(|| {
                                            tag("Archived", theme::surface(), theme::faint())
                                        }),
                                    )
                                    .children((entry.open_requests > 0).then(|| {
                                        tag(
                                            format!("{} open", entry.open_requests),
                                            theme::cta_fill(),
                                            theme::cta(),
                                        )
                                    }))
                                    .child(tag(&entry.category, theme::surface(), theme::dim())),
                            )
                    },
                )
        };

    let search_input = text_input(&picker.query, theme::type_body())
        .key("switcher-query")
        .label("Search pieces")
        .autofocus()
        .single_line()
        .w_full()
        .min_w(0.0)
        .placeholder("Search pieces by filename or folder…", theme::faint())
        .color(theme::text())
        .on_edit(|st: &mut DeskState| &mut st.library.picker.as_mut().unwrap().query)
        .on_input_change(|st: &mut DeskState, _| {
            let entries = st.library.entries.clone();
            if let Some(p) = st.library.picker.as_mut() {
                p.refilter(&entries);
            }
        })
        .on_submit(|st: &mut DeskState, _| {
            if let Some(idx) = st
                .library
                .picker
                .as_ref()
                .and_then(|p| p.chosen_entry_index())
                && let Some(entry) = st.library.entries.get(idx).cloned()
            {
                st.library.close_picker();
                open_library_target(st, &entry.path);
            }
        });

    Some(
        el().key("switcher-scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(theme::shade(0.58))
            .center()
            .on_background_press(|st: &mut DeskState| st.library.close_picker())
            .child(
                col()
                    .key("switcher-modal")
                    .modal(true, |st: &mut DeskState| st.library.close_picker())
                    .w(580.0)
                    .max_h(430.0)
                    .padding(14.0)
                    .gap(10.0)
                    .radius(10.0)
                    .fill(theme::panel())
                    .border(1.0, theme::accent())
                    .clip_rounded(10.0)
                    .child(
                        row()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(heading_text("Switch piece"))
                            .child(meta_text(
                                format!("{} pieces · Ctrl+K", s.library.entries.len()),
                                theme::dim(),
                            )),
                    )
                    .child(
                        el().w_full()
                            .px(10.0)
                            .py(7.0)
                            .radius(6.0)
                            .fill(theme::well())
                            .border(1.0, theme::line_strong())
                            .focus_visible_within_ring(2.0, 1.0, theme::accent())
                            .cursor(Cursor::Text)
                            .child(search_input),
                    )
                    .child(
                        col()
                            .key("switcher-scroll")
                            .scroll(ScrollSpec {
                                stick_bottom: false,
                            })
                            .w_full()
                            .h(256.0)
                            .clip_rounded(4.0)
                            .child(results),
                    )
                    .child(meta_text(
                        "↑ ↓ Select · Enter Open · Esc Close",
                        theme::faint(),
                    )),
            ),
    )
}
