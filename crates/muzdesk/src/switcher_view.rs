//! Piece Switcher (`Ctrl+K` modal overlay with `text_input` + `virtual_rows`)
//! and grouped collapsible Library / Revision (`revisions/v*`) drawer.
//!
//! All typography strictly adheres to the `11.0px` floor via `theme::type_*()`.

use crate::state::DeskState;
use crate::theme;
use crate::widgets::{
    body_bold, body_text, close_button, compact_button, control_text, heading_text, meta_bold,
    meta_mono, meta_text, tag,
};
use rune::{Cursor, El, GrowthSpec, ScrollSpec, col, el, row, text_input};

const ROW_H: f32 = 48.0;

/// Collapsible left Library & Revisions drawer grouped cleanly by relative category.
pub fn library_drawer(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 8.0 } else { 10.0 };
    let inner_w = (w - pad * 2.0).max(160.0);

    let open_canon = s
        .compile_target_path
        .as_ref()
        .and_then(|p| p.canonicalize().ok());

    let mut list = col().w(inner_w).gap(5.0);
    if s.library.entries.is_empty() {
        list = list.child(body_text("No .mz pieces discovered.", theme::faint()));
    } else {
        let mut last_category: Option<&str> = None;
        for (i, entry) in s.library.entries.iter().enumerate() {
            if last_category != Some(entry.category.as_str()) {
                last_category = Some(entry.category.as_str());
                list = list.child(
                    row()
                        .key(format!("lib-cat-{i}"))
                        .w(inner_w)
                        .pt(if i == 0 { 0.0 } else { 8.0 })
                        .pb(2.0)
                        .px(4.0)
                        .items_center()
                        .child(
                            meta_bold(&entry.category, theme::dim())
                                .truncate()
                                .help_when_truncated(&entry.category),
                        ),
                );
            }

            let is_open = open_canon.as_ref() == Some(&entry.path);
            let path = entry.path.clone();

            // Piece open button (sibling of any revision buttons — zero nested pressables!)
            let main_btn = row()
                .key(format!("lib-entry-btn-{i}"))
                .w_full()
                .px(8.0)
                .py(6.0)
                .gap(6.0)
                .items_center()
                .justify_between()
                .radius(5.0)
                .hover(theme::hover())
                .press(theme::press())
                .cursor(Cursor::Default)
                .help(format!("Open {}", entry.name))
                .on_press(move |st: &mut DeskState| st.open_piece_path(&path))
                .child(
                    body_bold(
                        &entry.name,
                        if is_open { theme::text() } else { theme::dim() },
                    )
                    .min_w(0.0)
                    .truncate()
                    .help_when_truncated(&entry.name),
                )
                .children((entry.open_requests > 0).then(|| {
                    tag(
                        format!("{}", entry.open_requests),
                        theme::cta_fill(),
                        theme::cta(),
                    )
                }));

            let mut item = col()
                .key(format!("lib-entry-{i}"))
                .w(inner_w)
                .gap(3.0)
                .radius(6.0)
                .fill(if is_open {
                    theme::focus_card()
                } else {
                    theme::bg()
                })
                .border(
                    1.0,
                    if is_open {
                        theme::accent()
                    } else {
                        theme::line()
                    },
                )
                .child(main_btn);

            if !entry.revisions.is_empty() {
                let mut revs = row().px(8.0).pb(6.0).gap(4.0);
                for (ri, rev_path) in entry.revisions.iter().take(4).enumerate() {
                    let rev_lbl = rev_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("v?");
                    let rp = rev_path.clone();
                    revs = revs.child(
                        compact_button(
                            format!("lib-rev-{i}-{ri}"),
                            rev_lbl,
                            format!("Open revision {rev_lbl} of {}", entry.name),
                        )
                        .h(24.0)
                        .px(6.0)
                        .hover_alone()
                        .on_press(move |st: &mut DeskState| st.open_piece_path(&rp)),
                    );
                }
                item = item.child(revs);
            }
            list = list.child(item);
        }
    }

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
                .children(
                    s.library
                        .primary_root_label
                        .as_deref()
                        .map(|lbl| tag(lbl, theme::surface(), theme::dim())),
                ),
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
        .gap(8.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(title_row)
        .child(
            col()
                .key("lib-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .clip_rounded(4.0)
                .child(list),
        )
        .child(quick_switch)
}

/// Modal `Ctrl+K` searchable Piece Switcher overlay.
pub fn switcher_overlay(s: &DeskState) -> Option<El> {
    let picker = s.library.picker.as_ref()?;
    let hits_len = picker.filtered.len();
    let open_canon = s
        .compile_target_path
        .as_ref()
        .and_then(|p| p.canonicalize().ok());

    let results = if hits_len == 0 {
        el().px(10.0)
            .py(12.0)
            .child(body_text("No matching pieces found.", theme::dim()))
    } else {
        col()
            .key("switcher-results")
            .w_full()
            .growth(GrowthSpec::default())
            .virtual_rows(
                hits_len,
                ROW_H,
                |st: &DeskState, row_i| {
                    let p = st.library.picker.as_ref().unwrap();
                    let entry_idx = p.filtered.get(row_i).copied().unwrap_or(0);
                    format!("switcher-row-{entry_idx}").into()
                },
                move |st: &DeskState, row_i| {
                    let p = st.library.picker.as_ref().unwrap();
                    let entry_idx = p.filtered.get(row_i).copied().unwrap_or(0);
                    let entry = &st.library.entries[entry_idx];
                    let selected = row_i == p.selected;
                    let is_current = open_canon.as_ref() == Some(&entry.path);
                    let path = entry.path.clone();
                    let display_sub = {
                        let comps: Vec<_> = entry.path.components().rev().take(2).collect();
                        comps
                            .into_iter()
                            .rev()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/")
                    };
                    row()
                        .w_full()
                        .h(ROW_H - 4.0)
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
                        .help(format!("Open {}", entry.name))
                        .on_press(move |state: &mut DeskState| {
                            state.library.close_picker();
                            state.open_piece_path(&path);
                        })
                        .child(
                            col()
                                .min_w(0.0)
                                .grow(1.0)
                                .gap(2.0)
                                .child(
                                    body_bold(&entry.name, theme::text())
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
                                .children(is_current.then(|| meta_bold("Current", theme::accent())))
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
        .placeholder("Search pieces by name or category…", theme::faint())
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
                st.open_piece_path(&entry.path);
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
