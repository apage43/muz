//! Piece Switcher (`Ctrl+K` modal overlay with `text_input` + `virtual_rows`)
//! and collapsible Library / Revision (`revisions/v*`) drawer.

use crate::state::DeskState;
use crate::theme;
use crate::view::{badge, mono, ui_text};
use rune::{Cursor, El, GrowthSpec, TextStyle, col, el, row, text_input};

const ROW_H: f32 = 38.0;

/// Collapsible left Library & Revisions drawer.
pub fn library_drawer(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let pad = if compact { 6.0 } else { 8.0 };
    let inner_w = (w - pad * 2.0).max(120.0);

    let mut list = col().w(inner_w).gap(4.0);
    if s.library.entries.is_empty() {
        list = list.child(mono("No .mz pieces discovered.", 9.0, 500.0, theme::faint()));
    } else {
        for (i, entry) in s.library.entries.iter().take(16).enumerate() {
            let is_open = s
                .compile_target_path
                .as_ref()
                .is_some_and(|p| p.canonicalize().ok().as_ref() == Some(&entry.path));
            let path = entry.path.clone();
            let mut item = col()
                .key(format!("lib-entry-{i}"))
                .w(inner_w)
                .px(6.0)
                .py(5.0)
                .gap(2.0)
                .radius(5.0)
                .fill(if is_open { theme::accent_fill() } else { theme::bg() })
                .border(1.0, if is_open { theme::accent() } else { theme::line() })
                .hover(theme::hover())
                .cursor(Cursor::Pointer)
                .on_press(move |st: &mut DeskState| st.open_piece_path(&path))
                .child(
                    row()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .child(ui_text(&entry.name, 10.0, 620.0, theme::text()).truncate())
                        .child(badge(&entry.category, theme::surface(), theme::faint(), 7.5)),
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
                            .on_press(move |st: &mut DeskState| st.open_piece_path(&rp))
                            .child(mono(rev_lbl, 7.5, 600.0, theme::accent())),
                    );
                }
                item = item.child(revs);
            }
            list = list.child(item);
        }
    }

    col()
        .key("library-drawer")
        .size(w, h)
        .padding(pad)
        .gap(6.0)
        .radius(7.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .child(
            row()
                .w(inner_w)
                .justify_between()
                .items_center()
                .child(mono("LIBRARY & REVISIONS", 9.0, 700.0, theme::faint()))
                .child(
                    el().key("lib-drawer-close")
                        .px(5.0)
                        .py(2.0)
                        .radius(4.0)
                        .fill(theme::raised())
                        .cursor(Cursor::Pointer)
                        .on_press(|st: &mut DeskState| st.library.drawer_open = false)
                        .child(mono("×", 9.5, 700.0, theme::dim())),
                ),
        )
        .child(list)
}

/// Modal `Ctrl+K` searchable Piece Switcher overlay.
pub fn switcher_overlay(s: &DeskState) -> Option<El> {
    let picker = s.library.picker.as_ref()?;
    let hits_len = picker.filtered.len();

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
            |st: &DeskState, row_i| {
                let p = st.library.picker.as_ref().unwrap();
                let entry_idx = p.filtered.get(row_i).copied().unwrap_or(0);
                let entry = &st.library.entries[entry_idx];
                let selected = row_i == p.selected;
                let path = entry.path.clone();
                let display_sub = {
                    let comps: Vec<_> = entry
                        .path
                        .components()
                        .rev()
                        .take(2)
                        .collect();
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
                    .px(8.0)
                    .gap(8.0)
                    .radius(5.0)
                    .items_center()
                    .justify_between()
                    .fill(if selected { theme::accent_fill() } else { theme::bg() })
                    .border(1.0, if selected { theme::accent() } else { theme::line() })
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
                            .child(ui_text(&entry.name, 11.0, 640.0, theme::text()).truncate())
                            .child(mono(display_sub, 8.5, 450.0, theme::faint()).truncate()),
                    )
                    .child(badge(&entry.category, theme::surface(), theme::dim(), 8.0))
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
        .placeholder("Search pieces by name or folder… (Enter to open, Esc to close)", theme::faint())
        .color(theme::text())
        .on_edit(|st: &mut DeskState| &mut st.library.picker.as_mut().unwrap().query)
        .on_input_change(|st: &mut DeskState, _| {
            let entries = st.library.entries.clone();
            if let Some(p) = st.library.picker.as_mut() {
                p.refilter(&entries);
            }
        })
        .on_submit(|st: &mut DeskState, _| {
            if let Some(idx) = st.library.picker.as_ref().and_then(|p| p.chosen_entry_index())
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
                    .w(540.0)
                    .max_h(380.0)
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
                            .child(mono("Ctrl+K", 9.0, 600.0, theme::faint())),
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
                            .scroll(rune::ScrollSpec { stick_bottom: false })
                            .w_full()
                            .h(240.0)
                            .child(results),
                    ),
            ),
    )
}
