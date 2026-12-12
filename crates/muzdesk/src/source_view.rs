//! Piece-first full-stage vertical Source viewer (`Stage::Source`).
//!
//! Layout:
//! - Compact `56px` Song Map strip at top for musical orientation while reading `.mz`.
//! - Left `260px` (`200px` compact) scrollable vertical file tree grouped into
//!   `This piece` (expanded, entry file first), `Project modules`, `Standard library`
//!   (collapsed), and `Sample packs` (collapsed) — ZERO horizontal pill overflow!
//! - Right code viewport: `13px` mono (`20px` row height) inside `.scroll_xy()` +
//!   `virtual_rows` with token-level `.mz` syntax highlighting, shaded line-number
//!   gutter, click-to-focus lines, and live `Follow playback` section tracking.

use crate::collab_view::source_changes_panel;
use crate::lanes_view::compact_song_map_bar;
use crate::state::{DeskState, SourceTab};
use crate::theme;
use crate::widgets::{
    body_bold, close_button, compact_toggle, control_text, dot, heading_text, meta_bold, meta_mono,
    meta_text, styled_text,
};
use rune::{Color, Cursor, El, GrowthSpec, ScrollSpec, Tx, col, el, row};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// Lexical token classification for `.mz` source syntax highlighting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MzTokenKind {
    Whitespace,
    Keyword,
    Builtin,
    String,
    Comment,
    Number,
    Operator,
    Ident,
    Punct,
}

const MZ_KEYWORDS: &[&str] = &[
    "piece", "meter", "tempo", "key", "form", "harmony", "part", "track", "bus", "patch", "node",
    "out", "let", "fn", "use", "as", "import", "in", "if", "else", "automate", "mute", "during",
    "check", "gate", "override", "score", "drums", "true", "false",
];

const MZ_BUILTINS: &[&str] = &[
    "osc",
    "filter",
    "env",
    "fx",
    "sampler",
    "lfo",
    "kit",
    "rack",
    "curve",
    "seq",
    "stack",
    "note",
    "rest",
    "section",
    "sections",
    "at",
    "stereo",
    "wavetable",
    "shape",
    "delay",
    "delay_line",
    "bowed",
    "resonator",
];

const MZ_UNIT_SUFFIXES: &[&str] = &[
    "beats", "beat", "bars", "bar", "cents", "bpm", "kHz", "khz", "Hz", "hz", "dB", "db", "ms",
    "st", "s", "%",
];

/// Fast, UTF-8-safe per-token `.mz` line lexer.
/// Concatenating all returned slices ALWAYS reproduces `line` verbatim.
pub fn tokenize_mz_line(line: &str) -> Vec<(&str, MzTokenKind)> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut prev_non_ws: Option<MzTokenKind> = None;

    while i < len {
        let ch = line[i..].chars().next().unwrap();

        // 1. Whitespace run (preserved verbatim)
        if ch.is_whitespace() {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let c = line[i..].chars().next().unwrap();
                if c.is_whitespace() {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push((&line[start..i], MzTokenKind::Whitespace));
            continue;
        }

        // 2. Line comment `//...` (full-line or inline trailing comment)
        if ch == '/' && i + 1 < len && bytes[i + 1] == b'/' {
            out.push((&line[i..], MzTokenKind::Comment));
            break;
        }

        // 3. String literal `"..."` with `\"` / `\\` escapes
        if ch == '"' {
            let start = i;
            i += 1;
            let mut escaped = false;
            while i < len {
                let c = line[i..].chars().next().unwrap();
                i += c.len_utf8();
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    break;
                }
            }
            out.push((&line[start..i], MzTokenKind::String));
            prev_non_ws = Some(MzTokenKind::String);
            continue;
        }

        // 4. Operators (`->`, `=>`, `@`, `|`)
        if (ch == '-' || ch == '=') && i + 1 < len && bytes[i + 1] == b'>' {
            out.push((&line[i..i + 2], MzTokenKind::Operator));
            i += 2;
            prev_non_ws = Some(MzTokenKind::Operator);
            continue;
        }
        if ch == '@' || ch == '|' {
            out.push((&line[i..i + 1], MzTokenKind::Operator));
            i += 1;
            prev_non_ws = Some(MzTokenKind::Operator);
            continue;
        }

        // 5. Numbers & typed units (`174bpm`, `-3.5dB`, `240Hz`, `12.5ms`, `0.75beats`, `65%`, `0.25s`)
        let unary_minus_ok = ch == '-'
            && i + 1 < len
            && bytes[i + 1].is_ascii_digit()
            && !matches!(
                prev_non_ws,
                Some(MzTokenKind::Ident | MzTokenKind::Number | MzTokenKind::String)
            );
        if ch.is_ascii_digit() || unary_minus_ok {
            let start = i;
            if ch == '-' {
                i += 1;
            }
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < len && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            // Optional typed unit suffix (checked longest-first with word boundary for alpha units)
            let rem = &line[i..];
            for &unit in MZ_UNIT_SUFFIXES {
                if let Some(after) = rem.strip_prefix(unit) {
                    let is_alpha = unit.bytes().all(|b| b.is_ascii_alphabetic());
                    let boundary_ok = !is_alpha
                        || after
                            .chars()
                            .next()
                            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
                    if boundary_ok {
                        i += unit.len();
                        break;
                    }
                }
            }
            out.push((&line[start..i], MzTokenKind::Number));
            prev_non_ws = Some(MzTokenKind::Number);
            continue;
        }

        // 6. Identifiers, keywords, and DSP/language builtins
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let kind = if MZ_KEYWORDS.contains(&word) {
                MzTokenKind::Keyword
            } else if MZ_BUILTINS.contains(&word) {
                MzTokenKind::Builtin
            } else {
                MzTokenKind::Ident
            };
            out.push((word, kind));
            prev_non_ws = Some(kind);
            continue;
        }

        // 7. Punctuation / non-ASCII symbols (advance safely by full UTF-8 char width)
        let start = i;
        i += ch.len_utf8();
        out.push((&line[start..i], MzTokenKind::Punct));
        prev_non_ws = Some(MzTokenKind::Punct);
    }

    out
}

pub fn token_color(kind: MzTokenKind) -> Color {
    match kind {
        MzTokenKind::Whitespace => theme::code_ident(),
        MzTokenKind::Keyword => theme::code_keyword(),
        MzTokenKind::Builtin => theme::code_builtin(),
        MzTokenKind::String => theme::code_string(),
        MzTokenKind::Comment => theme::code_comment(),
        MzTokenKind::Number => theme::code_number(),
        MzTokenKind::Operator => theme::code_op(),
        MzTokenKind::Ident => theme::code_ident(),
        MzTokenKind::Punct => theme::code_punct(),
    }
}

/// Deterministic `virtual_rows` cache version hashing the FULL active file path
/// (never `.len()`!), line count, revision, source generation, rendered content width,
/// focused line, active playback line, and active source provenance version.
#[allow(clippy::too_many_arguments)]
pub fn source_view_version(
    active_path: Option<&Path>,
    lines_count: usize,
    revision: u64,
    source_generation: u64,
    content_w: f32,
    focus_line: Option<usize>,
    playback_line: Option<usize>,
    provenance_version: u64,
) -> u64 {
    let mut h = DefaultHasher::new();
    active_path.map(|p| p.to_string_lossy()).hash(&mut h);
    lines_count.hash(&mut h);
    revision.hash(&mut h);
    source_generation.hash(&mut h);
    content_w.to_bits().hash(&mut h);
    focus_line.hash(&mut h);
    playback_line.hash(&mut h);
    provenance_version.hash(&mut h);
    h.finish()
}

fn contains_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(word) {
        let start = offset + pos;
        let end = start + word.len();
        let before_ok = start == 0
            || !haystack[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// Locate the most relevant line for `section_id` (e.g. `"chorus#1"`) inside a `.mz` source file
/// for `Follow playback` highlighting.
/// Priority: `harmony <sec>` > `part ... in <sec>` > `section <sec>` / `form ... <sec>:` > `during <sec>`.
pub fn find_section_line_in_source(src: &str, section_id: &str) -> Option<usize> {
    let base = section_id
        .rsplit_once('#')
        .map(|(b, _)| b)
        .unwrap_or(section_id)
        .trim();
    if base.is_empty() {
        return None;
    }
    let mut best: Option<(u8, usize)> = None;
    for (li, line) in src.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("//") {
            continue;
        }
        // Strip trailing inline comment before matching
        let code = t.split("//").next().unwrap_or(t);
        let rank = if let Some(rest) = code.strip_prefix("harmony")
            && rest.starts_with(char::is_whitespace)
            && contains_word(rest, base)
        {
            Some(0u8)
        } else if code.starts_with("part ")
            && code.contains(" in ")
            && contains_word(code.split(" in ").nth(1).unwrap_or(""), base)
        {
            Some(1u8)
        } else if (code.starts_with("section ") || code.starts_with("form "))
            && contains_word(code, base)
        {
            Some(2u8)
        } else if (code.starts_with("during ") || code.starts_with("override "))
            && contains_word(code, base)
        {
            Some(3u8)
        } else {
            None
        };
        if let Some(r) = rank
            && best.is_none_or(|(br, _)| r < br)
        {
            best = Some((r, li));
            if r == 0 {
                break;
            }
        }
    }
    best.map(|(_, li)| li)
}

/// Key of the code viewport's scroll container.
pub const SOURCE_SCROLL_KEY: &str = "mz-source-scroll";

/// Key of the code viewport's virtual row for zero-based line `line`.
pub fn source_line_key(line: usize) -> String {
    format!("src-line-{line}")
}

/// Scroll the code viewport so zero-based line `line` sits in its vertical centre, mounting the
/// row first when it has never been built.
pub fn reveal_source_line(tx: &mut Tx, line: usize) {
    tx.scroll_center_in(SOURCE_SCROLL_KEY, source_line_key(line));
}

pub fn source_stage_view(s: &DeskState, w: f32, h: f32, compact: bool) -> El {
    let map_h = 56.0_f32.min((h * 0.25).floor());
    let gap = if compact { 6.0 } else { 8.0 };
    let main_h = (h - map_h - gap).max(120.0);

    let pad = 8.0_f32;
    let header_h = 30.0_f32;
    let inner_w = (w - pad * 2.0).max(160.0);
    let trail = s
        .shell
        .trail
        .label()
        .filter(|_| s.shell.source_tab == SourceTab::Source);
    let trail_h = if trail.is_some() { 28.0 } else { 0.0 };
    let body_h = (main_h - pad * 2.0 - header_h - 6.0 - trail_h).max(60.0);
    let tight = inner_w < 660.0;

    let active_rel = s.active_source_rel_path();
    let active_lines = s
        .active_source_entry()
        .map(|(_, src)| src.lines().count())
        .unwrap_or(0);
    let provenance_badge =
        (s.transport.playing && !s.active_provenance_lines.is_empty()).then(|| {
            let lbl = if s.provenance_exact {
                "Live notes"
            } else {
                "Live declaration"
            };
            let tip = if s.provenance_exact {
                "Highlighting exact sounding note lines at the playhead"
            } else {
                "Highlighting active part declarations at the playhead"
            };
            row()
                .key("src-provenance-badge")
                .h(22.0)
                .px(7.0)
                .gap(5.0)
                .items_center()
                .radius(5.0)
                .fill(theme::well())
                .border(1.0, theme::playhead().alpha(0.65))
                .cursor(Cursor::Default)
                .help(tip)
                .child(dot(6.0, theme::playhead()))
                .child(meta_bold(lbl, theme::playhead()))
        });

    let header = row()
        .size(inner_w, header_h)
        .items_center()
        .justify_between()
        .gap(8.0)
        .child(
            row()
                .items_center()
                .gap(8.0)
                .grow(1.0)
                .min_w(0.0)
                .clip_rounded(0.0)
                .child(heading_text("Source"))
                .child(
                    body_bold(&active_rel, theme::dim())
                        .min_w(0.0)
                        .truncate()
                        .help_when_truncated(&active_rel),
                )
                .children(
                    (!tight).then(|| meta_mono(format!("{active_lines} lines"), theme::faint())),
                )
                .children(provenance_badge),
        )
        .child(
            row()
                .items_center()
                .gap(if tight { 4.0 } else { 6.0 })
                .child(
                    compact_toggle(
                        "src-mode-files",
                        if tight { "Files" } else { ".mz files" },
                        s.shell.source_tab == SourceTab::Source,
                        "Browse piece and library .mz source files",
                    )
                    .px(if tight { 6.0 } else { 9.0 })
                    .on_press(|st: &mut DeskState| st.shell.source_tab = SourceTab::Source),
                )
                .child(
                    compact_toggle(
                        "src-mode-changes",
                        if tight { "Changes" } else { "Source changes" },
                        s.shell.source_tab == SourceTab::Changes,
                        "Preview pending source changes and diffs",
                    )
                    .px(if tight { 6.0 } else { 9.0 })
                    .on_press(|st: &mut DeskState| st.shell.source_tab = SourceTab::Changes),
                )
                .child(
                    compact_toggle(
                        "src-follow-playhead",
                        if tight { "Follow" } else { "Follow playback" },
                        s.shell.source_follow_playhead,
                        "Highlight active section during playback",
                    )
                    .px(if tight { 6.0 } else { 9.0 })
                    .on_press(|st: &mut DeskState| {
                        st.shell.source_follow_playhead = !st.shell.source_follow_playhead;
                    }),
                )
                .child(
                    close_button("source-close-btn", "Return to Arrangement")
                        .on_press(|st: &mut DeskState| st.toggle_source()),
                ),
        );

    let main_content = match s.shell.source_tab {
        SourceTab::Source => {
            let tree_w = if inner_w < 540.0 {
                156.0
            } else if compact {
                200.0
            } else {
                260.0
            };
            let code_w = (inner_w - tree_w - 8.0).max(140.0);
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
        .children(trail.map(|label| {
            use crate::widgets::link;
            let multiple = s.shell.trail.multiple();
            row()
                .key("source-trail")
                .size(inner_w, 22.0)
                .items_center()
                .gap(6.0)
                .children(multiple.then(|| {
                    link("source-prev", "‹ Prev", "Previous source location")
                        .on_press_tx(|st: &mut DeskState, tx: &mut Tx| st.step_origin(-1, tx))
                }))
                .child(
                    meta_bold(&label, theme::accent())
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate()
                        .help_when_truncated(&label),
                )
                .children(multiple.then(|| {
                    link("source-next", "Next ›", "Next source location")
                        .on_press_tx(|st: &mut DeskState, tx: &mut Tx| st.step_origin(1, tx))
                }))
        }))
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
        let collapsed = s.shell.collapsed_source_groups.contains(grp.id);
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

    col()
        .key("src-tree-scroll")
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

fn render_highlighted_mz_line(line: &str) -> El {
    let tokens = tokenize_mz_line(line);
    let mut r = row().items_center().gap(0.0);
    for (slice, kind) in tokens {
        if kind == MzTokenKind::Whitespace {
            // Map ASCII spaces/tabs to non-breaking spaces so flex rows preserve exact indentation & spacing
            let mut nb = String::with_capacity(slice.len() * 2);
            for ch in slice.chars() {
                if ch == '\t' {
                    nb.push_str("\u{00A0}\u{00A0}\u{00A0}\u{00A0}");
                } else {
                    nb.push('\u{00A0}');
                }
            }
            r = r.child(styled_text(nb, theme::type_code(), theme::code_ident()));
        } else {
            r = r.child(styled_text(slice, theme::type_code(), token_color(kind)));
        }
    }
    r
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
    let gutter_w = 54.0_f32;
    let content_w = ((max_chars as f32 * 8.4) + gutter_w + 36.0).max(w - 4.0);
    let focus_line = s.shell.source_focus_line;
    let playback_line = s.active_source_playback_line();
    let ver = source_view_version(
        active_path.as_deref(),
        lines_count,
        s.document.revision,
        s.document.source_generation,
        content_w,
        focus_line,
        playback_line,
        s.provenance_version ^ s.shell.trail.preview_hash(),
    );

    let code_view = col()
        .key("mz-source-rows")
        .w(content_w)
        .growth(GrowthSpec::default())
        .virtual_rows_version(ver)
        .virtual_rows(
            lines_count,
            row_h,
            |_st: &DeskState, row_i| source_line_key(row_i).into(),
            move |st: &DeskState, row_i| {
                let line = st
                    .active_source_entry()
                    .and_then(|(_, src)| src.lines().nth(row_i))
                    .unwrap_or("");
                let line_1based = row_i + 1;
                let is_now_playing = !st.shell.trail.is_preview()
                    && active_path
                        .as_ref()
                        .and_then(|p| st.active_provenance_lines.get(p))
                        .is_some_and(|lines| lines.binary_search(&line_1based).is_ok());
                let is_focused = focus_line == Some(row_i);
                let is_playback = playback_line == Some(row_i);
                let bar_col = if is_now_playing {
                    theme::playhead()
                } else if is_focused {
                    theme::accent()
                } else if is_playback {
                    theme::playhead().alpha(0.65)
                } else {
                    theme::shade(0.0)
                };
                let row_bg = if is_focused {
                    theme::focus_card()
                } else if is_now_playing {
                    theme::playhead().alpha(0.11)
                } else if is_playback {
                    theme::playhead().alpha(0.07)
                } else {
                    theme::shade(0.0)
                };
                let gutter_bg = if is_now_playing {
                    theme::playhead().alpha(0.20)
                } else if is_focused {
                    theme::focus_card()
                } else if is_playback {
                    theme::playhead().alpha(0.12)
                } else {
                    theme::surface().alpha(0.55)
                };
                let ln_color = if is_now_playing {
                    theme::playhead()
                } else if is_focused {
                    theme::text()
                } else if is_playback {
                    theme::playhead()
                } else {
                    theme::faint()
                };

                let mut gutter_bar = el().size(3.0, row_h).fill(bar_col);
                if is_now_playing {
                    gutter_bar = gutter_bar.key(format!("src-now-playing-{row_i}")).help(
                        if st.provenance_exact {
                            "Now playing (exact note)"
                        } else {
                            "Now playing (part declaration)"
                        },
                    );
                }

                row()
                    .w(content_w)
                    .h(row_h)
                    .items_center()
                    .fill(row_bg)
                    .hover(theme::hover_subtle())
                    .cursor(Cursor::Text)
                    .on_press(move |state: &mut DeskState| {
                        state.focus_source_line(row_i);
                    })
                    .child(
                        row()
                            .size(gutter_w, row_h)
                            .items_center()
                            .justify_between()
                            .fill(gutter_bg)
                            .child(gutter_bar)
                            .child(
                                row()
                                    .grow(1.0)
                                    .h(row_h)
                                    .pr(8.0)
                                    .items_center()
                                    .justify_end()
                                    .child(meta_mono(format!("{:>4}", row_i + 1), ln_color)),
                            )
                            .child(el().size(1.0, row_h).fill(theme::line())),
                    )
                    .child(
                        row()
                            .grow(1.0)
                            .h(row_h)
                            .pl(12.0)
                            .pr(12.0)
                            .items_center()
                            .child(render_highlighted_mz_line(line)),
                    )
            },
        );

    col()
        .key(SOURCE_SCROLL_KEY)
        .size(w, h)
        .items_start()
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .scroll_xy()
        .clip_rounded(6.0)
        .cursor(Cursor::Text)
        .child(code_view)
}

/// The colour of a line's first token, for one-colour previews of `.mz` lines.
pub fn mz_line_color(line: &str) -> rune::Color {
    tokenize_mz_line(line)
        .into_iter()
        .find(|(_, k)| *k != MzTokenKind::Whitespace)
        .map(|(_, k)| token_color(k))
        .unwrap_or_else(theme::dim)
}
