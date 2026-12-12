//! Piece Switcher (`Ctrl+K` modal overlay with `text_input` + `virtual_rows`)
//! and virtualized, filterable, keyboard-navigable Library tree sidebar drawer.
//!
//! All typography strictly adheres to the `11.0px` floor via `theme::type_*()`.

use crate::keys::{on_library_filter_key, on_library_tree_key, submit_library_filter};
use crate::library::{EntryHealth, PickerState, root_category_label};
use crate::library_tree::{
    LIBRARY_FILTER_KEY, LIBRARY_ROWS_KEY, LIBRARY_TREE_KEY, TREE_ROW_H, TreeNodeKind,
    middle_truncate_filename, open_library_target, row_key_for_path,
};
use crate::state::{BgJobKind, BounceScope, BounceStatus, DeskState, LibraryTab};
use crate::theme;
use crate::widgets::{
    body_bold, body_text, button_disabled, close_button, compact_button, compact_toggle,
    control_text, dot, heading_text, link, meta_bold, meta_mono, meta_text, tag,
};
use rune::{Cursor, Drag, El, GrowthSpec, Phase, ScrollSpec, Tx, col, el, row, text_input};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

const SWITCHER_ROW_H: f32 = 48.0;

fn format_bounce_duration(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "—".to_owned();
    }
    if secs >= 60.0 {
        let total = secs.round() as u64;
        format!("{}:{:02}", total / 60, total % 60)
    } else {
        format!("{secs:.1}s")
    }
}

fn failed_targets_version(s: &DeskState) -> u64 {
    let mut keys: Vec<_> = s.failed_library_targets.iter().collect();
    keys.sort_by_key(|(a, _)| *a);
    let mut h = DefaultHasher::new();
    keys.len().hash(&mut h);
    for (p, diags) in keys {
        p.hash(&mut h);
        diags.len().hash(&mut h);
        if let Some(first) = diags.first() {
            first.code.as_str().hash(&mut h);
            first.message.hash(&mut h);
        }
    }
    h.finish()
}

fn broken_reason_for(
    st: &DeskState,
    path: &std::path::Path,
    health: Option<&EntryHealth>,
) -> Option<String> {
    if let Some(diags) = st.failed_library_targets.get(path) {
        return Some(if let Some(first) = diags.first() {
            if diags.len() > 1 {
                format!(
                    "{}: {} (+{} more)",
                    first.code.as_str(),
                    first.message,
                    diags.len() - 1
                )
            } else {
                format!("{}: {}", first.code.as_str(), first.message)
            }
        } else {
            "Failed to compile".to_owned()
        });
    }
    match health {
        Some(EntryHealth::Broken(reason)) => Some(reason.clone()),
        _ => None,
    }
}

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
                    compact_button(
                        "lib-refresh-btn",
                        if s.library_scanning { "…" } else { "↻" },
                        if s.library_scanning {
                            "Scanning library folders…"
                        } else {
                            "Rescan library folders for pieces"
                        },
                    )
                    .size(26.0, 24.0)
                    .px(0.0)
                    .fill(if s.library_scanning {
                        theme::accent_fill()
                    } else {
                        theme::raised()
                    })
                    .border(
                        1.0,
                        if s.library_scanning {
                            theme::accent()
                        } else {
                            theme::line_strong()
                        },
                    )
                    .on_press(|st: &mut DeskState| st.refresh_library()),
                )
                .child(
                    close_button("lib-drawer-close", "Close Library sidebar")
                        .on_press(|st: &mut DeskState| st.toggle_library_drawer()),
                ),
        );

    let renders_count = s.bounce_history.len();
    let renders_tab_lbl = if renders_count > 0 {
        format!("Renders ({renders_count})")
    } else {
        "Renders".to_owned()
    };
    let drawer_tabs = row()
        .key("lib-drawer-tabs")
        .w(inner_w)
        .gap(4.0)
        .items_center()
        .child(
            compact_toggle(
                "lib-tab-pieces",
                "Pieces",
                s.shell.library_tab == LibraryTab::Pieces,
                "Browse .mz pieces and project folders",
            )
            .grow(1.0)
            .on_press(|st: &mut DeskState| st.shell.library_tab = LibraryTab::Pieces),
        )
        .child(
            compact_toggle(
                "lib-tab-renders",
                renders_tab_lbl,
                s.shell.library_tab == LibraryTab::Renders,
                "View bounce render history and start piece or loop bounces",
            )
            .grow(1.0)
            .on_press(|st: &mut DeskState| st.shell.library_tab = LibraryTab::Renders),
        );

    let inner_col = match s.shell.library_tab {
        LibraryTab::Pieces => {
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
                .h(30.0)
                .px(6.0)
                .gap(4.0)
                .items_center()
                .radius(6.0)
                .fill(theme::well())
                .border(1.0, theme::line_strong())
                .focus_visible_within_ring(1.5, 0.5, theme::accent())
                .cursor(Cursor::Text)
                .help(
                    "Filter Library tree by filename or folder (↓ to navigate tree, Esc to clear)",
                )
                .child(filter_input)
                .children(s.library.tree.is_filtering().then(|| {
                    el().key("lib-filter-clear")
                        .size(24.0, 24.0)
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
            let failed_ver = failed_targets_version(s);
            let tree_content = if s.library.tree.is_empty() {
                if s.library_scanning {
                    row()
                        .key("lib-scanning-notice")
                        .w(inner_w)
                        .px(6.0)
                        .py(8.0)
                        .gap(6.0)
                        .items_center()
                        .child(dot(6.0, theme::accent()))
                        .child(body_text("Scanning library…", theme::accent()))
                } else {
                    el().w(inner_w)
                        .px(6.0)
                        .py(8.0)
                        .child(body_text("No .mz pieces discovered.", theme::faint()))
                }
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
                        s.pending_switch_target.as_deref(),
                        s.library.tree_focused,
                        s.transport.playing,
                        compact,
                        inner_w.to_bits(),
                        s.library_scanning,
                        failed_ver,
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
                .size(w, h)
                .padding(pad)
                .gap(7.0)
                .child(title_row)
                .child(drawer_tabs)
                .child(filter_bar)
                .child(tree_scroll)
                .child(quick_switch)
        }
        LibraryTab::Renders => {
            let loop_scope = s.active_loop_bounce_scope();
            let bounce_loop_btn = if let Some(scope) = loop_scope {
                compact_button(
                    "renders-bounce-loop",
                    if compact { "Loop" } else { "Bounce loop" },
                    "Render an offline cached bounce of the active loop or bar selection",
                )
                .grow(1.0)
                .on_press(move |st: &mut DeskState| st.start_bounce(scope))
            } else {
                button_disabled(
                    "renders-bounce-loop",
                    if compact { "Loop" } else { "Bounce loop" },
                    "Set a loop or select bars on the timeline to bounce a loop",
                )
                .h(24.0)
                .px(6.0)
                .radius(5.0)
                .grow(1.0)
            };

            let actions_row = row()
                .key("renders-actions")
                .w(inner_w)
                .gap(4.0)
                .items_center()
                .child(
                    compact_button(
                        "renders-bounce-piece",
                        if compact { "Piece" } else { "Bounce piece" },
                        "Render an offline cached bounce of the whole piece",
                    )
                    .grow(1.0)
                    .on_press(|st: &mut DeskState| st.start_bounce(BounceScope::WholePiece)),
                )
                .child(bounce_loop_btn);

            let mut list = col().w(inner_w).gap(6.0);
            if s.bounce_history.is_empty() {
                list = list.child(
                    col()
                        .w(inner_w)
                        .padding(8.0)
                        .gap(4.0)
                        .radius(6.0)
                        .fill(theme::bg())
                        .border(1.0, theme::line())
                        .child(body_text("No bounces yet.", theme::dim()))
                        .child(meta_text(
                            "Bounce the whole piece or a loop for glitch-free cached playback.",
                            theme::faint(),
                        )),
                );
            } else {
                let active_bounce_id = s.active_bounce_record_id();
                let loading_bounce_id = s.loading_bounce_record_id();
                for rec in &s.bounce_history {
                    let rec_id = rec.id;
                    let rec_scope = rec.scope;
                    let is_active = active_bounce_id == Some(rec_id);
                    let is_loading = loading_bounce_id == Some(rec_id);
                    let scope_lbl = match rec.scope {
                        BounceScope::WholePiece => "Whole piece".to_owned(),
                        BounceScope::Loop(span) => {
                            format!("Loop bars {}", s.format_span_bars(span))
                        }
                    };
                    let dur_lbl = format_bounce_duration(rec.duration_secs);
                    let (status_tag, action_btn) = match &rec.status {
                        BounceStatus::Rendering(progress) => {
                            let pct = (progress * 100.0).clamp(0.0, 100.0).round() as u8;
                            let status_lbl = if pct == 0 {
                                "Queued".to_owned()
                            } else {
                                format!("Rendering {pct}%")
                            };
                            (
                                tag(status_lbl, theme::accent_fill(), theme::accent()),
                                compact_button(
                                    format!("render-cancel-{rec_id}"),
                                    "Cancel",
                                    "Cancel this bounce render",
                                )
                                .h(22.0)
                                .px(6.0)
                                .on_press(move |st: &mut DeskState| st.cancel_bg_job(rec_id)),
                            )
                        }
                        BounceStatus::Ready(_) if is_loading => (
                            tag("Loading…", theme::accent_fill(), theme::accent()),
                            compact_button(
                                format!("render-cancel-{rec_id}"),
                                "Cancel",
                                "Cancel loading this cached bounce",
                            )
                            .h(22.0)
                            .px(6.0)
                            .on_press(|st: &mut DeskState| {
                                st.cancel_bg_job_of_kind(&BgJobKind::Bounce)
                            }),
                        ),
                        BounceStatus::Ready(_) => (
                            if is_active {
                                tag(
                                    if s.transport.playing {
                                        "Playing"
                                    } else {
                                        "Active"
                                    },
                                    theme::accent_fill(),
                                    theme::accent(),
                                )
                            } else {
                                tag("Ready", theme::ok_fill(), theme::ok())
                            },
                            compact_button(
                                format!("render-play-{rec_id}"),
                                "Play",
                                "Switch to this cached bounce and start playback",
                            )
                            .h(22.0)
                            .px(7.0)
                            .on_press(move |st: &mut DeskState| st.play_bounce_record(rec_id)),
                        ),
                        BounceStatus::MemoryOnly | BounceStatus::Stale => (
                            tag(
                                if matches!(rec.status, BounceStatus::MemoryOnly) {
                                    "Memory only"
                                } else {
                                    "Stale"
                                },
                                theme::warn_fill(),
                                theme::warn(),
                            ),
                            compact_button(
                                format!("render-rerun-{rec_id}"),
                                "Re-render",
                                "Render a fresh bounce matching the current source and mix",
                            )
                            .h(22.0)
                            .px(6.0)
                            .on_press(move |st: &mut DeskState| st.start_bounce(rec_scope)),
                        ),
                        BounceStatus::Failed(err) => (
                            tag("Failed", theme::bad_fill(), theme::bad()).help(err.clone()),
                            compact_button(
                                format!("render-retry-{rec_id}"),
                                "Retry",
                                format!("Retry bounce ({err})"),
                            )
                            .h(22.0)
                            .px(6.0)
                            .on_press(move |st: &mut DeskState| st.start_bounce(rec_scope)),
                        ),
                    };

                    let (card_fill, card_border) = if is_active {
                        (theme::accent_fill().alpha(0.35), theme::accent())
                    } else if is_loading {
                        (theme::surface(), theme::accent())
                    } else {
                        (theme::bg(), theme::line())
                    };

                    list = list.child(
                        col()
                            .key(format!("render-rec-{rec_id}"))
                            .w(inner_w)
                            .padding(8.0)
                            .gap(5.0)
                            .radius(6.0)
                            .fill(card_fill)
                            .border(1.0, card_border)
                            .child(
                                row()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap(4.0)
                                    .child(
                                        body_bold(&scope_lbl, theme::text())
                                            .min_w(0.0)
                                            .truncate()
                                            .help_when_truncated(&scope_lbl),
                                    )
                                    .child(meta_mono(dur_lbl, theme::faint())),
                            )
                            .child(
                                row()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap(4.0)
                                    .child(
                                        row()
                                            .items_center()
                                            .gap(4.0)
                                            .min_w(0.0)
                                            .child(status_tag)
                                            .children(rec.cached_hit.then(|| {
                                                tag("Cached", theme::frozen_fill(), theme::frozen())
                                            })),
                                    )
                                    .child(action_btn),
                            )
                            .children(rec.artifact.as_ref().map(|artifact| {
                                if let Some(r) = artifact.receipt.as_ref() {
                                    let misses = r
                                        .cache
                                        .values()
                                        .filter(|d| {
                                            !matches!(
                                                d.lookup.as_str(),
                                                "hit" | "disabled" | "fresh"
                                            )
                                        })
                                        .count();
                                    let label = if misses == 0 {
                                        format!("Receipt · {} Hz", r.sample_rate)
                                    } else {
                                        format!(
                                            "Receipt · {misses} cache {}",
                                            if misses == 1 { "miss" } else { "misses" }
                                        )
                                    };
                                    meta_mono(label, theme::dim())
                                        .truncate()
                                        .help(artifact.receipt_help.clone())
                                } else {
                                    meta_mono("Unverified · no receipt", theme::warn())
                                }
                            })),
                    );
                }
            }

            let renders_scroll = col()
                .key("renders-history-scroll")
                .w(inner_w)
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .clip_rounded(4.0)
                .child(list);

            col()
                .size(w, h)
                .padding(pad)
                .gap(7.0)
                .child(title_row)
                .child(drawer_tabs)
                .child(actions_row)
                .child(renders_scroll)
        }
    };

    let right_splitter = el()
        .key("library-drawer-splitter")
        .size(6.0, h)
        .fill(theme::shade(0.0))
        .hover(theme::accent().alpha(0.45))
        .hover_alone()
        .cursor(Cursor::ResizeColumn)
        .help("Drag edge to resize Library (200–360px) · double-click to reset")
        .absolute((w - 6.0).max(0.0), 0.0)
        .on_double_press(|st: &mut DeskState| {
            st.shell.drawer_width_override = None;
            st.sync_live_bindings();
        })
        .on_drag(
            move |st: &mut DeskState, d: &mut Drag, _tx: &mut Tx| match d.phase {
                Phase::Down => d.data = w,
                Phase::Move => {
                    let next = (d.data + d.dx).clamp(200.0, 360.0);
                    st.shell.drawer_width_override = Some(next);
                    st.sync_live_bindings();
                }
                Phase::Up if d.cancelled() => {
                    st.shell.drawer_width_override = Some(d.data.clamp(200.0, 360.0));
                    st.sync_live_bindings();
                }
                Phase::Up => {}
            },
        );

    el().key("library-drawer")
        .size(w, h)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(inner_col)
        .child(right_splitter)
}

/// Build one virtualized Library tree row with sibling chevron and body pressables
/// (zero nested pressables, bounded indentation, depth guides, and middle-truncated filenames).
fn build_tree_row(st: &DeskState, row_i: usize, row_w: f32, compact: bool) -> El {
    let Some(item) = st.library.tree.visible_rows().get(row_i) else {
        return el().size(row_w, TREE_ROW_H);
    };

    let is_active = st.library.active_path.as_deref() == Some(item.path.as_path());
    let is_pending = st.pending_switch_target.as_deref() == Some(item.path.as_path());
    let is_focused =
        st.library.tree_focused && st.library.tree.focused_path() == Some(item.path.as_path());
    let is_playable = item.entry_index.is_some();
    let has_children = item.has_children;
    let broken_reason = broken_reason_for(st, &item.path, item.health.as_ref());
    let is_broken = broken_reason.is_some();

    let indent_levels = item.depth.min(6);
    let indent_step = if compact { 10.0 } else { 12.0 };
    let indent_w = (indent_levels as f32) * indent_step;

    let chev_el = if has_children {
        let path_chev = item.path.clone();
        let glyph = if item.expanded { "▾" } else { "▸" };
        let tip = if item.expanded {
            format!("Collapse {}", item.label)
        } else {
            format!("Expand {}", item.label)
        };
        el().key(format!("{}-chev", item.row_key))
            .size(24.0, 24.0)
            .radius(4.0)
            .center()
            .hover(theme::hover())
            .press(theme::press())
            .hover_alone()
            .cursor(Cursor::Default)
            .help(tip)
            .on_press_tx(move |state: &mut DeskState, tx| {
                state.library.tree.set_focused_path(&path_chev);
                if state.is_piece_loading() {
                    state.library.cursor_moved_during_switch = true;
                }
                state.library.tree.toggle_expand(&path_chev);
                state.library.tree_focused = true;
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
        let marker = if is_broken {
            dot(6.0, theme::bad())
        } else if is_pending && !is_active {
            dot(6.0, theme::warn()).key(format!("{}-pending-dot", item.row_key))
        } else if is_active {
            dot(
                6.0,
                if st.transport.playing {
                    theme::ok()
                } else {
                    theme::accent()
                },
            )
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
        el().size(24.0, 24.0).center().child(marker)
    };

    let trailing_badge = if is_broken {
        Some(tag("err", theme::bad_fill(), theme::bad()))
    } else if is_pending && !is_active {
        Some(
            row()
                .key(format!("{}-pending-badge", item.row_key))
                .px(5.0)
                .py(2.0)
                .gap(4.0)
                .radius(999.0)
                .items_center()
                .fill(theme::accent_fill())
                .child(dot(5.0, theme::warn()))
                .child(meta_mono("…", theme::text())),
        )
    } else if is_active && st.transport.playing {
        Some(
            row()
                .key(format!("{}-playing-badge", item.row_key))
                .px(5.0)
                .py(2.0)
                .gap(3.0)
                .radius(999.0)
                .items_center()
                .fill(theme::ok_fill())
                .child(dot(5.0, theme::ok()))
                .child(meta_bold("▶", theme::ok())),
        )
    } else if item.open_requests > 0 {
        Some(
            row()
                .px(6.0)
                .py(2.0)
                .gap(4.0)
                .radius(999.0)
                .items_center()
                .fill(theme::cta_fill())
                .child(dot(5.0, theme::cta()))
                .child(meta_bold(
                    format!("{} req", item.open_requests),
                    theme::cta(),
                )),
        )
    } else if item.form_only && !has_children {
        Some(meta_text("form", theme::faint()))
    } else if matches!(item.kind, TreeNodeKind::Root | TreeNodeKind::Folder)
        && !item.expanded
        && !is_playable
        && item.playable_count > 0
    {
        Some(
            el().px(5.0)
                .py(1.0)
                .radius(3.0)
                .fill(theme::well())
                .border(1.0, theme::line())
                .child(meta_mono(
                    format!("{}♪", item.playable_count),
                    theme::faint(),
                )),
        )
    } else {
        None
    };

    let badge_reserve = if trailing_badge.is_some() { 44.0 } else { 0.0 };
    let avail_label_w = (row_w - indent_w - 24.0 - badge_reserve - 20.0).max(60.0);
    let max_file_chars = (avail_label_w / 7.2).floor() as usize;
    let display_label = if item.kind == TreeNodeKind::File {
        middle_truncate_filename(&item.label, max_file_chars.max(12))
    } else {
        item.label.clone()
    };

    let label_el = match item.kind {
        TreeNodeKind::Root => meta_bold(
            &display_label,
            if is_broken {
                theme::faint()
            } else if is_active {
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
                    &display_label,
                    if is_broken {
                        theme::faint()
                    } else if is_active {
                        theme::text()
                    } else if item.archived {
                        theme::faint()
                    } else {
                        theme::dim()
                    },
                )
            } else {
                meta_bold(
                    &display_label,
                    if item.archived || item.form_only {
                        theme::faint()
                    } else {
                        theme::dim()
                    },
                )
            }
        }
        TreeNodeKind::File => {
            if is_broken {
                body_text(&display_label, theme::faint())
            } else if is_active {
                body_bold(&display_label, theme::text())
            } else {
                body_text(
                    &display_label,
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

    let body_tip = if let Some(reason) = &broken_reason {
        format!("Broken: {} — {reason}", item.label)
    } else if is_pending && !is_active {
        format!("Loading {}…", item.label)
    } else if is_playable {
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
            if is_playable {
                open_library_target(state, &path_body);
                state.library.tree_focused = false;
                tx.blur();
            } else if has_children {
                if state.is_piece_loading() {
                    state.library.cursor_moved_during_switch = true;
                }
                state.library.tree_focused = true;
                tx.focus(LIBRARY_TREE_KEY, false);
                state.library.tree.toggle_expand(&path_body);
            }
        })
        .child(
            row()
                .min_w(0.0)
                .grow(1.0)
                .items_center()
                .gap(5.0)
                .children((is_broken && has_children).then(|| dot(6.0, theme::bad())))
                .children(
                    (!is_broken && is_pending && !is_active && has_children).then(|| {
                        dot(6.0, theme::warn()).key(format!("{}-pending-dot", item.row_key))
                    }),
                )
                .children((!is_broken && is_active && has_children).then(|| {
                    dot(
                        6.0,
                        if st.transport.playing {
                            theme::ok()
                        } else {
                            theme::accent()
                        },
                    )
                }))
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
        line = line.fill(theme::focus_card()).border(
            1.0,
            if st.transport.playing {
                theme::ok()
            } else {
                theme::accent()
            },
        );
    } else if is_pending {
        line = line
            .fill(theme::accent_fill().alpha(0.35))
            .border(1.0, theme::accent());
    } else if is_focused {
        line = line
            .fill(theme::surface())
            .border(1.0, theme::line_strong());
    }

    if indent_levels > 0 {
        let mut guides = el().size(indent_w, TREE_ROW_H);
        for d in 0..indent_levels {
            let gx = (d as f32) * indent_step + (indent_step * 0.5).floor();
            guides = guides.child(
                el().size(1.0, TREE_ROW_H)
                    .fill(theme::line())
                    .absolute(gx, 0.0),
            );
        }
        line = line.child(guides);
    }

    line = line.child(chev_el).child(body_el);

    if is_focused {
        line = line.child(
            el().key(format!("{}-focus-bar", item.row_key))
                .size(2.5, (TREE_ROW_H - 8.0).max(8.0))
                .radius(1.5)
                .fill(theme::accent())
                .absolute(1.0, 4.0),
        );
    }

    line
}

/// Modal `Ctrl+K` searchable Piece Switcher overlay.
pub fn switcher_overlay(s: &DeskState) -> Option<El> {
    let picker = s.library.picker.as_ref()?;
    let hits_len = picker.filtered.len();

    let failed_ver = failed_targets_version(s);
    let results =
        if hits_len == 0 {
            el().px(10.0).py(12.0).child(body_text(
                if s.library_scanning {
                    "Scanning library…"
                } else {
                    "No matching pieces found."
                },
                theme::dim(),
            ))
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
                    failed_ver,
                ))
                .virtual_rows(
                    hits_len,
                    SWITCHER_ROW_H,
                    |st: &DeskState, row_i| {
                        let entry_idx = st
                            .library
                            .picker
                            .as_ref()
                            .and_then(|p| p.filtered.get(row_i).copied())
                            .unwrap_or(row_i);
                        format!("switcher-row-{entry_idx}").into()
                    },
                    |st: &DeskState, row_i| {
                        let Some(p) = st.library.picker.as_ref() else {
                            return el().h(SWITCHER_ROW_H);
                        };
                        let Some(&entry_idx) = p.filtered.get(row_i) else {
                            return el().h(SWITCHER_ROW_H);
                        };
                        let Some(entry) = st.library.entries.get(entry_idx) else {
                            return el().h(SWITCHER_ROW_H);
                        };
                        let selected = row_i == p.selected;
                        let is_current =
                            st.library.active_path.as_deref() == Some(entry.path.as_path());
                        let broken_reason = broken_reason_for(st, &entry.path, Some(&entry.health));
                        let is_broken = broken_reason.is_some();
                        let path = entry.path.clone();
                        let display_sub = entry
                            .path
                            .strip_prefix(&entry.root)
                            .ok()
                            .map(|r| r.to_string_lossy().replace('\\', "/"))
                            .filter(|r| !r.is_empty())
                            .unwrap_or_else(|| entry.name.clone());
                        let root_tag = root_category_label(&entry.root);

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
                            .help(match &broken_reason {
                                Some(reason) => format!("Broken: {} — {reason}", entry.name),
                                None => format!("Open {} ({display_sub})", entry.name),
                            })
                            .on_press_tx(move |state: &mut DeskState, tx: &mut Tx| {
                                state.library.close_picker();
                                state.library.tree_focused = false;
                                tx.blur();
                                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key_for_path(&path));
                                open_library_target(state, &path);
                            })
                            .child(
                                col()
                                    .min_w(0.0)
                                    .grow(1.0)
                                    .gap(2.0)
                                    .child(
                                        row()
                                            .items_center()
                                            .gap(6.0)
                                            .min_w(0.0)
                                            .children(is_broken.then(|| dot(6.0, theme::bad())))
                                            .child(
                                                body_bold(
                                                    &entry.name,
                                                    if is_broken || (entry.archived && !selected) {
                                                        theme::dim()
                                                    } else {
                                                        theme::text()
                                                    },
                                                )
                                                .key(format!("switcher-name-{entry_idx}"))
                                                .min_w(0.0)
                                                .truncate()
                                                .help_when_truncated(&entry.name),
                                            ),
                                    )
                                    .child(
                                        meta_text(&display_sub, theme::faint())
                                            .min_w(0.0)
                                            .truncate()
                                            .help_when_truncated(&display_sub),
                                    ),
                            )
                            .child(
                                row()
                                    .items_center()
                                    .gap(5.0)
                                    .children(
                                        is_broken
                                            .then(|| tag("Error", theme::bad_fill(), theme::bad())),
                                    )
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
                                    .child(
                                        el().px(6.0)
                                            .py(2.0)
                                            .radius(4.0)
                                            .max_w(84.0)
                                            .fill(theme::surface())
                                            .clip_rounded(4.0)
                                            .cursor(Cursor::Default)
                                            .child(
                                                meta_bold(&root_tag, theme::dim())
                                                    .min_w(0.0)
                                                    .truncate()
                                                    .help_when_truncated(&root_tag),
                                            ),
                                    ),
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
        .on_edit(|st: &mut DeskState| {
            &mut st
                .library
                .picker
                .get_or_insert_with(PickerState::empty)
                .query
        })
        .on_input_change(|st: &mut DeskState, _| {
            st.library.refilter_picker();
        })
        .on_submit(|st: &mut DeskState, tx: &mut Tx| {
            if let Some(idx) = st
                .library
                .picker
                .as_ref()
                .and_then(|p| p.chosen_entry_index())
                && let Some(entry) = st.library.entries.get(idx).cloned()
            {
                st.library.close_picker();
                st.library.tree_focused = false;
                tx.blur();
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key_for_path(&entry.path));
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
