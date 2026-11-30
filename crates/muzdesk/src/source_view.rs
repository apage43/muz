//! Piece-first full-stage vertical Source viewer (`Stage::Source`).
//!
//! Layout:
//! - Compact `60px` Song Map strip at top for musical orientation while reading `.mz`.
//! - Left `260px` (`200px` compact) scrollable vertical file tree grouped into
//!   `This piece` (expanded, entry file first), `Project modules`, `Standard library`
//!   (collapsed), and `Sample packs` (collapsed) — ZERO horizontal pill overflow!
//! - Right code viewport: `13px` mono (`20px` row height) inside `.scroll_xy()` +
//!   `virtual_rows` so long lines scroll cleanly horizontally without awkward truncation.

use crate::collab_view::source_changes_panel;
use crate::lanes_view::compact_song_map_bar;
use crate::state::{DeskState, SourceTab};
use crate::theme;
use crate::widgets::{
    body_bold, close_button, compact_toggle, control_text, dot, heading_text, meta_bold, meta_mono,
    meta_text, styled_text,
};
use rune::{Cursor, El, GrowthSpec, ScrollSpec, col, el, row};

pub fn source_stage_view(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let map_h = 56.0_f32;
    let gap = 8.0_f32;
    let main_h = (h - map_h - gap).max(200.0);

    let pad = 8.0_f32;
    let header_h = 30.0_f32;
    let inner_w = (w - pad * 2.0).max(260.0);
    let body_h = (main_h - pad * 2.0 - header_h - 6.0).max(150.0);

    let active_rel = s.active_source_rel_path();
    let active_lines = s
        .active_source_entry()
        .map(|(_, src)| src.lines().count())
        .unwrap_or(0);

    let header = row()
        .size(inner_w, header_h)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(10.0)
                .min_w(0.0)
                .child(heading_text("Source"))
                .child(
                    body_bold(&active_rel, theme::dim())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&active_rel),
                )
                .child(meta_mono(format!("{active_lines} lines"), theme::faint())),
        )
        .child(
            row()
                .items_center()
                .gap(6.0)
                .child(
                    compact_toggle(
                        "src-mode-files",
                        ".mz files",
                        s.source_tab == SourceTab::Source,
                        "Browse piece and library .mz source files",
                    )
                    .on_press(|st: &mut DeskState| st.source_tab = SourceTab::Source),
                )
                .child(
                    compact_toggle(
                        "src-mode-changes",
                        "Source changes",
                        s.source_tab == SourceTab::Changes,
                        "Preview pending source changes and diffs",
                    )
                    .on_press(|st: &mut DeskState| st.source_tab = SourceTab::Changes),
                )
                .child(
                    compact_toggle(
                        "src-follow-playhead",
                        "Follow playback",
                        s.source_follow_playhead,
                        "Highlight active section during playback",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.source_follow_playhead = !st.source_follow_playhead;
                    }),
                )
                .child(
                    close_button("source-close-btn", "Return to Arrangement")
                        .on_press(|st: &mut DeskState| st.toggle_source()),
                ),
        );

    let main_content = match s.source_tab {
        SourceTab::Source => {
            let tree_w = if compact { 200.0 } else { 260.0 };
            let code_w = (inner_w - tree_w - 8.0).max(200.0);
            row()
                .size(inner_w, body_h)
                .gap(8.0)
                .clip_rounded(0.0)
                .child(source_file_tree(s, tree_w, body_h))
                .child(source_code_viewport(s, code_w, body_h))
        }
        SourceTab::Changes => source_changes_panel(s, inner_w, body_h, compact),
    };

    let source_panel = col()
        .key("source-panel")
        .size(w, main_h)
        .padding(pad)
        .gap(6.0)
        .radius(8.0)
        .fill(theme::panel())
        .border(1.0, theme::line())
        .clip_rounded(8.0)
        .child(header)
        .child(main_content);

    col()
        .key("source-stage")
        .size(w, h)
        .gap(gap)
        .clip_rounded(0.0)
        .child(compact_song_map_bar(s, w, map_h))
        .child(source_panel)
}

fn source_file_tree(s: &DeskState, w: f32, h: f32) -> El {
    let groups = s.source_tree_groups();
    let active_path = s.active_source_entry().map(|(p, _)| p.clone());
    let inner_w = (w - 12.0).max(140.0);

    let mut tree_col = col().w(inner_w).gap(4.0);
    for grp in groups {
        let collapsed = s.collapsed_source_groups.contains(grp.id);
        let gid = grp.id;
        tree_col = tree_col.child(
            row()
                .key(format!("src-grp-{gid}"))
                .w(inner_w)
                .h(26.0)
                .px(6.0)
                .gap(6.0)
                .items_center()
                .justify_between()
                .radius(5.0)
                .fill(theme::surface())
                .hover(theme::hover())
                .press(theme::press())
                .cursor(Cursor::Default)
                .help(if collapsed {
                    format!("Expand {} ({} files)", grp.title, grp.files.len())
                } else {
                    format!("Collapse {}", grp.title)
                })
                .on_press(move |st: &mut DeskState| st.toggle_source_group(gid))
                .child(
                    row()
                        .items_center()
                        .gap(6.0)
                        .min_w(0.0)
                        .child(meta_bold(if collapsed { "▸" } else { "▾" }, theme::dim()))
                        .child(meta_bold(grp.title, theme::text()).truncate()),
                )
                .child(meta_mono(format!("{}", grp.files.len()), theme::faint())),
        );

        if !collapsed {
            for (fi, file) in grp.files.iter().enumerate() {
                let is_active = active_path.as_ref() == Some(&file.path);
                let path_clone = file.path.clone();
                let rel_tip = file.rel_path.clone();
                tree_col = tree_col.child(
                    row()
                        .key(format!("src-file-{gid}-{fi}"))
                        .w(inner_w)
                        .h(28.0)
                        .pl(14.0)
                        .pr(8.0)
                        .gap(6.0)
                        .items_center()
                        .justify_between()
                        .radius(5.0)
                        .fill(if is_active {
                            theme::focus_card()
                        } else {
                            theme::bg()
                        })
                        .border(
                            1.0,
                            if is_active {
                                theme::accent()
                            } else {
                                theme::shade(0.0)
                            },
                        )
                        .hover(theme::hover())
                        .press(theme::press())
                        .cursor(Cursor::Default)
                        .help(format!("Open {rel_tip}"))
                        .on_press(move |st: &mut DeskState| {
                            st.select_source_file(path_clone.clone())
                        })
                        .child(
                            row()
                                .items_center()
                                .gap(6.0)
                                .min_w(0.0)
                                .grow(1.0)
                                .children(is_active.then(|| dot(6.0, theme::accent())))
                                .child(
                                    control_text(
                                        &file.display_name,
                                        if is_active {
                                            theme::text()
                                        } else {
                                            theme::dim()
                                        },
                                    )
                                    .min_w(0.0)
                                    .truncate()
                                    .help_when_truncated(&file.rel_path),
                                ),
                        )
                        .children(file.is_entry.then(|| meta_text("entry", theme::accent()))),
                );
            }
        }
    }

    el().key("src-tree-scroll")
        .size(w, h)
        .padding(6.0)
        .radius(6.0)
        .fill(theme::bg())
        .border(1.0, theme::line())
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(6.0)
        .child(tree_col)
}

fn source_code_viewport(s: &DeskState, w: f32, h: f32) -> El {
    let active_path = s.active_source_entry().map(|(p, _)| p.clone());
    let (lines_count, max_chars) = s
        .active_source_entry()
        .map(|(_, src)| {
            let mut count = 0usize;
            let mut max_c = 40usize;
            for l in src.lines() {
                count += 1;
                max_c = max_c.max(l.chars().count());
            }
            (count, max_c)
        })
        .unwrap_or((0, 40));

    let row_h = theme::CODE_ROW_H;
    // Compute content width so long lines scroll cleanly horizontally in `.scroll_xy()`
    let content_w = ((max_chars as f32 * 8.2) + 84.0).max(w - 16.0);
    let focus_line = s.source_focus_line;
    let ver = (lines_count as u64)
        .wrapping_mul(37)
        .wrapping_add(s.revision.wrapping_mul(13))
        .wrapping_add(
            active_path
                .as_ref()
                .map(|p| p.as_os_str().len() as u64)
                .unwrap_or(0),
        );

    let code_view = col()
        .key("mz-source-rows")
        .w(content_w)
        .growth(GrowthSpec::default())
        .virtual_rows_version(ver)
        .virtual_rows(
            lines_count,
            row_h,
            |_st: &DeskState, row_i| format!("src-line-{row_i}").into(),
            move |st: &DeskState, row_i| {
                let line = active_path
                    .as_ref()
                    .and_then(|p| st.workspace.sources.get(p))
                    .and_then(|src| src.lines().nth(row_i))
                    .unwrap_or("");
                let is_focused = focus_line == Some(row_i);
                row()
                    .w(content_w)
                    .h(row_h)
                    .px(6.0)
                    .gap(12.0)
                    .items_center()
                    .fill(if is_focused {
                        theme::focus_card()
                    } else {
                        theme::shade(0.0)
                    })
                    .child(meta_mono(format!("{:>4}", row_i + 1), theme::faint()).w(36.0))
                    .child(styled_text(line, theme::type_code(), mz_line_color(line)))
            },
        );

    el().key("mz-source-scroll")
        .size(w, h)
        .padding(6.0)
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .scroll_xy()
        .clip_rounded(6.0)
        .cursor(Cursor::Text)
        .child(code_view)
}

pub fn mz_line_color(line: &str) -> rune::Color {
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
