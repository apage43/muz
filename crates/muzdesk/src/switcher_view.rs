//! Piece Switcher (`Ctrl+K` modal overlay with `text_input` + `virtual_rows`)
//! and grouped collapsible Library / Revision (`revisions/v*`) drawer.

use crate::state::DeskState;
use crate::theme;
use crate::view::{badge, mono, ui_text};
use rune::{Cursor, El, GrowthSpec, ScrollSpec, TextStyle, col, el, row, text_input};

const ROW_H: f32 = 40.0;

/// Collapsible left Library & Revisions drawer grouped cleanly by relative category.
pub fn library_drawer(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 7.0 } else { 9.0 };
    let inner_w = (w - pad * 2.0).max(130.0);

    let open_canon = s
        .compile_target_path
        .as_ref()
        .and_then(|p| p.canonicalize().ok());

    let mut list = col().w(inner_w).gap(4.0);
    if s.library.entries.is_empty() {
        list = list.child(mono("No .mz pieces discovered.", 9.0, 500.0, theme::faint()));
    } else {
        let mut last_category: Option<&str> = None;
        for (i, entry) in s.library.entries.iter().enumerate() {
            if last_category != Some(entry.category.as_str()) {
                last_category = Some(entry.category.as_str());
                list = list.child(
                    row()
                        .key(format!("lib-cat-{i}"))
                        .w(inner_w)
                        .pt(if i == 0 { 0.0 } else { 6.0 })
                        .pb(2.0)
                        .px(2.0)
                        .justify_between()
                        .items_center()
                        .child(
                            mono(
                                entry.category.to_ascii_uppercase(),
                                7.5,
                                700.0,
                                theme::faint(),
                            )
                            .truncate(),
                        ),
                );
            }

            let is_open = open_canon.as_ref() == Some(&entry.path);
            let path = entry.path.clone();
            let mut item = col()
                .key(format!("lib-entry-{i}"))
                .w(inner_w)
                .px(7.0)
                .py(5.0)
                .gap(3.0)
                .radius(5.0)
                .fill(if is_open {
                    theme::accent_fill()
                } else {
                    theme::bg()
                })
                .border(1.0, if is_open { theme::accent() } else { theme::line() })
                .hover(theme::hover())
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut DeskState| st.open_piece_path(&path))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap(4.0)
                        .child(
                            ui_text(
                                &entry.name,
                                if compact { 9.5 } else { 10.5 },
                                if is_open { 660.0 } else { 560.0 },
                                theme::text(),
                            )
                            .min_w(0.0)
                            .truncate(),
                        )
                        .children((entry.open_requests > 0).then(|| {
                            badge(
                                &format!("{} req", entry.open_requests),
                                theme::warn_fill(),
                                theme::warn(),
                                7.0,
                            )
                        })),
                );

            if !entry.revisions.is_empty() {
                let mut revs = row().gap(3.0);
                for (ri, rev_path) in entry.revisions.iter().take(4).enumerate() {
                    let rev_lbl = rev_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("v?");
                    let rp = rev_path.clone();
                    revs = revs.child(
                        el().key(format!("lib-rev-{i}-{ri}"))
                            .px(4.0)
                            .py(1.0)
                            .radius(3.0)
                            .fill(theme::surface())
                            .cursor(Cursor::Pointer)
                            .hover(theme::hover())
                            .on_press(move |st: &mut DeskState| st.open_piece_path(&rp))
                            .child(mono(rev_lbl, 7.5, 600.0, theme::accent())),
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
        .gap(4.0)
        .child(
            row()
                .items_center()
                .gap(5.0)
                .min_w(0.0)
                .grow(1.0)
                .child(mono("LIBRARY", 9.0, 700.0, theme::faint()))
                .children(
                    s.library
                        .primary_root_label
                        .as_deref()
                        .map(|lbl| badge(lbl, theme::surface(), theme::accent(), 7.5)),
                ),
        )
        .child(
            row()
                .gap(3.0)
                .child(
                    el().key("lib-refresh-btn")
                        .px(5.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.refresh_library())
                        .child(mono("↻", 9.0, 700.0, theme::dim())),
                )
                .child(
                    el().key("lib-drawer-close")
                        .px(5.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .hover(theme::hover())
                        .on_press(|st: &mut DeskState| st.toggle_library_drawer())
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        );

    let quick_switch = row()
        .key("lib-open-switcher")
        .w(inner_w)
        .px(7.0)
        .py(5.0)
        .radius(5.0)
        .justify_between()
        .items_center()
        .fill(theme::surface())
        .border(1.0, theme::line())
        .cursor(Cursor::Pointer)
        .hover(theme::hover())
        .on_press(|st: &mut DeskState| st.library.open_picker())
        .child(mono("Search pieces…", 8.5, 560.0, theme::dim()))
        .child(mono("Ctrl+K", 7.5, 600.0, theme::faint()));

    col()
        .key("library-drawer")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(title_row)
        .child(
            el().key("lib-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec { stick_bottom: false })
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
            .child(mono("No matching pieces found.", 10.0, 500.0, theme::dim()))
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
                        let comps: Vec<_> =
                            entry.path.components().rev().take(2).collect();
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
                        .px(9.0)
                        .gap(8.0)
                        .radius(5.0)
                        .items_center()
                        .justify_between()
                        .fill(if selected {
                            theme::accent_fill()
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
                        .cursor(Cursor::Pointer)
                        .on_press(move |state: &mut DeskState| {
                            state.library.close_picker();
                            state.open_piece_path(&path);
                        })
                        .child(
                            col()
                                .min_w(0.0)
                                .grow(1.0)
                                .gap(1.0)
                                .child(
                                    ui_text(&entry.name, 11.0, 640.0, theme::text()).truncate(),
                                )
                                .child(
                                    mono(display_sub, 8.5, 450.0, theme::faint()).truncate(),
                                ),
                        )
                        .child(
                            row()
                                .items_center()
                                .gap(5.0)
                                .children(is_current.then(|| {
                                    mono("Current", 8.0, 650.0, theme::accent())
                                }))
                                .children((entry.open_requests > 0).then(|| {
                                    badge(
                                        &format!("{} req", entry.open_requests),
                                        theme::warn_fill(),
                                        theme::warn(),
                                        7.5,
                                    )
                                }))
                                .child(badge(&entry.category, theme::surface(), theme::dim(), 8.0)),
                        )
                },
            )
    };

    let search_input = text_input(&picker.query, TextStyle::new(13.0, 500.0))
        .key("switcher-query")
        .label("Search pieces")
        .autofocus()
        .single_line()
        .w_full()
        .min_w(0.0)
        .placeholder(
            "Search pieces by name or category… (Enter to open, Esc to close)",
            theme::faint(),
        )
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
                    .w(560.0)
                    .max_h(410.0)
                    .padding(12.0)
                    .gap(8.0)
                    .radius(10.0)
                    .fill(theme::panel())
                    .border(1.0, theme::accent())
                    .child(
                        row()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .child(ui_text("Switch Piece", 14.0, 680.0, theme::text()))
                            .child(mono(
                                format!("{} pieces · Ctrl+K", s.library.entries.len()),
                                9.0,
                                600.0,
                                theme::faint(),
                            )),
                    )
                    .child(
                        el().w_full()
                            .px(8.0)
                            .py(6.0)
                            .radius(6.0)
                            .fill(theme::well())
                            .border(1.0, theme::line_strong())
                            .child(search_input),
                    )
                    .child(
                        el().key("switcher-scroll")
                            .scroll(ScrollSpec { stick_bottom: false })
                            .w_full()
                            .h(250.0)
                            .child(results),
                    )
                    .child(mono(
                        "↑ ↓ Select   ·   Enter Open   ·   Esc Close",
                        8.5,
                        500.0,
                        theme::faint(),
                    )),
            ),
    )
}
