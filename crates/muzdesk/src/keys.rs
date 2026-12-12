//! Global keyboard routing (`AppSpec::on_key` + root `on_key_up`) for `mz desk`.
//!
//! Routing priority:
//! 1. `Ctrl+K` toggles Piece Switcher; `Ctrl+B` toggles Library sidebar; `Ctrl+\`` switches
//!    to the previous piece/sibling mix.
//! 2. When a `TextEdit` is focused (`tx.focused().is_some()`), let text editing run (`Esc` blurs).
//! 3. `Esc` follows the capped Esc ladder (one step per press): close popup -> disarm Keys ->
//!    clear Sketch/Arrangement selection (never closing Library, docks, or side rails).
//! 4. `Space` always toggles Play/Pause; `Ctrl+1`..`6` and `Shift+K` always toggle panels/Keys
//!    even when QWERTY keyboard audition is armed.
//! 5. When QWERTY noodling (`s.qwerty_armed`) is enabled, physical keys drive `muz_kb`.
//! 6. Studio shortcuts: `1` Listen, `2` Mix, `3` Flow, `4` Sketch, `K` Keys, `5` Source,
//!    `6` Review, `G` Go to source, `L` Loop, `F` Follow playhead, `A` Automation (or `A`/`B`/`X`
//!    strictly when A/B/X clips are loaded/active), `D` Sketch draw mode, `Delete`/`Backspace`,
//!    `[`/`]` sections, `Home`/`End`, `←`/`→`, `Shift+←`/`→`, `+`/`-`/`0` zoom, `?` shortcuts.

use crate::library_tree::{
    LIBRARY_FILTER_KEY, LIBRARY_TREE_KEY, TreeActivate, open_library_target, row_key_for_path,
};
use crate::state::{AbxSide, DeskState, Dock, FlowDrill, FlowMode, Stage};
use muz_kb::handle_code;
use rune::{Key, KeyEvent, PhysicalKeyCode as Code, Tx};

/// Single source of truth for active keyboard shortcuts rendered in the `?` reference modal.
pub const SHORTCUT_ENTRIES: &[(&str, &str)] = &[
    ("Space", "Play / Pause"),
    ("Home / End", "Jump to bar 1 / End of piece"),
    ("← / →", "Step 1 bar back / forward"),
    ("Shift+← / →", "Step 4 bars back / forward"),
    ("[ / ]", "Previous / Next section"),
    ("+ / − / 0", "Zoom timeline in / out / fit"),
    ("L", "Toggle loop on selection or section"),
    ("F", "Toggle Follow playhead during playback"),
    ("A", "Toggle automation & expression curves"),
    ("A / B / X", "Switch A/B/X candidate (when A/B/X loaded)"),
    ("D", "Toggle Sketch draw / select mode"),
    (
        "Delete / Backspace",
        "Delete selected Sketch notes (Backspace drills up in Flow)",
    ),
    ("Ctrl+Z / Ctrl+Shift+Z", "Undo / Redo Sketch edit"),
    ("Ctrl+A", "Select all notes in Sketch"),
    ("Ctrl+B", "Toggle Library sidebar"),
    ("Ctrl+K", "Open Piece Switcher"),
    ("Ctrl+`", "Toggle previous piece / sibling mix"),
    (
        "Ctrl+1..6",
        "Toggle Mix, Flow, Sketch, Keys, Source, Review",
    ),
    (
        "1 / 2..6 / K / Shift+K",
        "Listen / panels / toggle Keys (Shift+K when armed)",
    ),
    ("G", "Go to source or next origin"),
    ("↑ / ↓ / ← / → / Enter", "Navigate focused Library tree"),
    ("Shift + drag", "Fine drag on faders, pans, and knobs"),
    (
        "Alt + drag",
        "Unsnapped drag on timeline, loop handles, and Sketch",
    ),
    ("?", "Show or hide keyboard shortcuts"),
    ("Esc", "Close popup -> disarm Keys -> clear selection"),
];

/// Keyboard handler for the focused Library tree (`LIBRARY_TREE_KEY`).
///
/// Captures arrows, Home/End, Enter, and Escape while focused; preserves `Space`
/// for Play/Pause and leaves text shortcuts (`1`–`6`, `L`, `F`, `K`, etc.) and
/// modifier chords (`Ctrl+K`, `Ctrl+B`) untouched so global shortcuts still work.
pub fn on_library_tree_key(s: &mut DeskState, e: &KeyEvent, tx: &mut Tx) -> bool {
    if !s.library.drawer_open
        || s.library.picker.is_some()
        || s.shell.show_shortcuts_popup
        || s.shell.show_engine_popover
        || s.shell.show_diagnostics_popover
    {
        return false;
    }
    if e.mods.ctrl || e.mods.cmd || e.mods.alt {
        return false;
    }
    let repeat = tx.key_repeat();

    // Handle Space directly before Rune's `focus_key` can consume it as a control press.
    if matches!(&e.key, Key::Text(t) if t == " ") {
        if !repeat {
            s.toggle_play();
        }
        return true;
    }

    let loading = s.is_piece_loading();
    match &e.key {
        Key::Down => {
            if let Some(row_key) = s.library.tree.move_focus(1).map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::Up => {
            if let Some(row_key) = s.library.tree.move_focus(-1).map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::Right => {
            if let Some(row_key) = s.library.tree.handle_right().map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::Left => {
            if let Some(row_key) = s.library.tree.handle_left().map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::Home => {
            if let Some(row_key) = s.library.tree.focus_first().map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::End => {
            if let Some(row_key) = s.library.tree.focus_last().map(|r| r.row_key.clone()) {
                if loading {
                    s.library.cursor_moved_during_switch = true;
                }
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key);
            }
            true
        }
        Key::Enter => {
            if !repeat {
                match s.library.tree.activate_focused() {
                    TreeActivate::Open(path) => {
                        tx.blur();
                        s.library.tree_focused = false;
                        open_library_target(s, &path);
                    }
                    TreeActivate::Toggled(_, _) | TreeActivate::None => {}
                }
            }
            true
        }
        Key::Escape => {
            if !repeat {
                tx.blur();
                s.library.tree_focused = false;
            }
            true
        }
        _ => false,
    }
}

/// Key handler for the inline Library filter `TextEdit` (`LIBRARY_FILTER_KEY`).
pub fn on_library_filter_key(s: &mut DeskState, e: &KeyEvent, tx: &mut Tx) -> bool {
    if e.mods.ctrl || e.mods.cmd || e.mods.alt {
        return false;
    }
    let repeat = tx.key_repeat();
    match &e.key {
        Key::Down => {
            if !s.library.tree.visible_rows().is_empty() {
                if s.library.tree.focused_row().is_none() {
                    s.library.tree.focus_first();
                }
                if let Some(row) = s.library.tree.focused_row() {
                    tx.scroll_into_view_in(LIBRARY_TREE_KEY, row.row_key.clone());
                }
                s.library.tree_focused = true;
                tx.focus(LIBRARY_TREE_KEY, true);
                return true;
            }
            false
        }
        Key::Escape => {
            if !repeat {
                if s.library.tree.is_filtering() {
                    s.library.tree.clear_filter();
                } else {
                    tx.blur();
                    s.library.tree_focused = false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Submit handler (`Enter`) for the inline Library filter `TextEdit`.
pub fn submit_library_filter(s: &mut DeskState, tx: &mut Tx) {
    match s.library.tree.activate_focused() {
        TreeActivate::Open(path) => {
            tx.blur();
            s.library.tree_focused = false;
            tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key_for_path(&path));
            open_library_target(s, &path);
        }
        TreeActivate::Toggled(_, _) => {
            if let Some(row) = s.library.tree.focused_row() {
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row.row_key.clone());
            }
            s.library.tree_focused = true;
            tx.focus(LIBRARY_TREE_KEY, true);
        }
        TreeActivate::None => {}
    }
}

/// Main `AppSpec::on_key` handler. Returns `true` when the key was consumed.
pub fn on_key(s: &mut DeskState, e: &KeyEvent, tx: &mut Tx) -> bool {
    let repeat = tx.key_repeat();
    s.library.tree_focused = tx.focused() == Some(LIBRARY_TREE_KEY);

    // 1. Global Ctrl/Cmd chords: Ctrl+K switcher, Ctrl+B Library drawer, Ctrl+` previous target
    if matches!(e.key, Key::Command('k' | 'K')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            s.library.toggle_picker();
        }
        return true;
    }
    if matches!(e.key, Key::Command('b' | 'B')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            s.toggle_library_drawer();
            if s.library.drawer_open {
                s.library.tree_focused = true;
                tx.focus_when_shown(LIBRARY_TREE_KEY, true);
                if let Some(row) = s.library.tree.focused_row() {
                    tx.scroll_into_view_in(LIBRARY_TREE_KEY, row.row_key.clone());
                }
            } else {
                if matches!(tx.focused(), Some(LIBRARY_TREE_KEY | LIBRARY_FILTER_KEY)) {
                    tx.blur();
                }
                s.library.tree_focused = false;
            }
        }
        return true;
    }
    if (matches!(e.key, Key::Command('`' | '~'))
        || matches!(&e.key, Key::Text(t) if t == "`" || t == "~"))
        && (e.mods.ctrl || e.mods.cmd)
        && !e.mods.alt
    {
        if !repeat {
            s.switch_to_previous_target();
            if let Some(target) = s.pending_switch_target.clone() {
                tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key_for_path(&target));
            }
        }
        return true;
    }

    // If Piece Switcher modal is open, let its TextEdit handle typing; handle Escape / Up / Down / Enter
    if s.library.picker.is_some() {
        match &e.key {
            Key::Escape => {
                if !repeat {
                    s.library.close_picker();
                }
                return true;
            }
            Key::Down => {
                if let Some(p) = s.library.picker.as_mut() {
                    p.step(true);
                    if let Some(idx) = p.chosen_entry_index() {
                        tx.scroll_into_view_in("switcher-scroll", format!("switcher-row-{idx}"));
                    }
                }
                return true;
            }
            Key::Up => {
                if let Some(p) = s.library.picker.as_mut() {
                    p.step(false);
                    if let Some(idx) = p.chosen_entry_index() {
                        tx.scroll_into_view_in("switcher-scroll", format!("switcher-row-{idx}"));
                    }
                }
                return true;
            }
            Key::Enter => {
                if !repeat
                    && let Some(idx) = s
                        .library
                        .picker
                        .as_ref()
                        .and_then(|p| p.chosen_entry_index())
                    && let Some(entry) = s.library.entries.get(idx).cloned()
                {
                    s.library.close_picker();
                    s.library.tree_focused = false;
                    tx.blur();
                    tx.scroll_into_view_in(LIBRARY_TREE_KEY, row_key_for_path(&entry.path));
                    open_library_target(s, &entry.path);
                }
                return true;
            }
            _ => return false,
        }
    }

    // 2. If the Library tree has focus, capture tree navigation keys while letting Space &
    //    text shortcuts fall through. If any TextEdit has focus, only intercept Escape.
    if let Some(focused) = tx.focused() {
        if focused == LIBRARY_TREE_KEY {
            if on_library_tree_key(s, e, tx) {
                return true;
            }
        } else {
            if matches!(e.key, Key::Escape) {
                if focused == LIBRARY_FILTER_KEY && s.library.tree.is_filtering() {
                    s.library.tree.clear_filter();
                } else {
                    tx.blur();
                }
                return true;
            }
            return false;
        }
    }

    // 3. Esc ladder (one step per press, capped at clearing selection)
    if matches!(e.key, Key::Escape) {
        if !repeat {
            s.handle_escape_step();
        }
        return true;
    }

    // Always keep Space free for Play/Pause even when QWERTY keyboard is armed!
    if matches!(&e.key, Key::Text(t) if t == " ") && !e.mods.ctrl && !e.mods.alt && !e.mods.cmd {
        if !repeat {
            s.toggle_play();
        }
        return true;
    }

    // Global Ctrl+1..6 panel toggles (always work even when QWERTY audition is armed!)
    if (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        let cmd_digit = match &e.key {
            Key::Command(c @ '1'..='6') => Some(*c),
            Key::Text(t) if t.len() == 1 => t.chars().next().filter(|c| ('1'..='6').contains(c)),
            _ => None,
        };
        if let Some(digit) = cmd_digit {
            if !repeat {
                match digit {
                    '1' => s.toggle_mix(),
                    '2' => s.toggle_flow(),
                    '3' => s.toggle_sketch(),
                    '4' => s.toggle_keys(),
                    '5' => s.toggle_source(),
                    '6' => s.toggle_review(),
                    _ => {}
                }
            }
            return true;
        }
    }

    // Shift+K always toggles Keys reliably even when QWERTY audition is armed!
    if e.mods.shift
        && !e.mods.ctrl
        && !e.mods.cmd
        && !e.mods.alt
        && (matches!(&e.key, Key::Text(t) if t.eq_ignore_ascii_case("k"))
            || tx.physical_key() == Some(Code::KeyK))
    {
        if !repeat {
            s.toggle_keys();
        }
        return true;
    }

    // 4. QWERTY live noodling via muz-kb when armed
    if s.qwerty_armed
        && !e.mods.ctrl
        && !e.mods.cmd
        && !e.mods.alt
        && let Some(code) = tx.physical_key()
        && code != Code::Space
    {
        let out = handle_code(&mut s.keyboard, code, true, repeat);
        if out.handled {
            for ev in out.events {
                s.handle_kb_event(ev);
            }
            return true;
        }
    }

    // 5. Ctrl+Z / Ctrl+Shift+Z for sketch undo / redo, Ctrl+A for sketch select all
    if matches!(e.key, Key::Command('a' | 'A'))
        && (e.mods.ctrl || e.mods.cmd)
        && !e.mods.alt
        && s.shell.dock == Some(Dock::Sketch)
    {
        if !repeat {
            let count = s.sketch.select_all();
            s.set_status(format!("Selected {count} sketch note(s)"));
        }
        return true;
    }
    if matches!(e.key, Key::Command('z' | 'Z')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            if e.mods.shift {
                s.redo_sketch_edit();
            } else {
                s.undo_sketch_edit();
            }
        }
        return true;
    }

    match &e.key {
        Key::Home => {
            if !repeat {
                s.jump_home();
            }
            true
        }
        Key::End => {
            if !repeat {
                s.jump_end();
            }
            true
        }
        Key::Left => {
            s.step_bars(if e.mods.shift { -4 } else { -1 });
            true
        }
        Key::Right => {
            s.step_bars(if e.mods.shift { 4 } else { 1 });
            true
        }
        Key::Backspace
            if s.shell.dock == Some(Dock::Flow) && s.shell.flow_mode == FlowMode::Graph =>
        {
            if !repeat {
                match &s.shell.flow_drill {
                    FlowDrill::Device(_) => {
                        s.shell.flow_drill = FlowDrill::Track(s.selection.track);
                    }
                    FlowDrill::Track(ti) => {
                        if let Some(tr) = s.document.topology.tracks.get(*ti) {
                            s.shell.flow_drill = FlowDrill::Bus(tr.output_bus.clone());
                        } else {
                            s.shell.flow_drill = FlowDrill::Piece;
                        }
                    }
                    FlowDrill::Bus(_) | FlowDrill::Piece => {
                        s.shell.flow_drill = FlowDrill::Piece;
                    }
                }
            }
            true
        }
        Key::Delete | Key::Backspace if s.shell.dock == Some(Dock::Sketch) => {
            if !repeat {
                let removed = s.sketch.delete_selected();
                if removed > 0 {
                    s.sync_sketch_draft();
                    s.set_status(format!("Deleted {removed} sketch note(s)"));
                }
            }
            true
        }
        Key::Text(t) if !e.mods.ctrl && !e.mods.cmd && !e.mods.alt => match t.as_str() {
            "1" => {
                if !repeat {
                    s.enter_listen_mode();
                }
                true
            }
            "2" => {
                if !repeat {
                    s.toggle_mix();
                }
                true
            }
            "3" => {
                if !repeat {
                    s.toggle_flow();
                }
                true
            }
            "4" => {
                if !repeat {
                    s.toggle_sketch();
                }
                true
            }
            "k" | "K" => {
                if !repeat {
                    s.toggle_keys();
                }
                true
            }
            "5" => {
                if !repeat {
                    s.toggle_source();
                }
                true
            }
            "6" => {
                if !repeat {
                    s.toggle_review();
                }
                true
            }
            "g" | "G" => {
                if !repeat {
                    if s.shell.stage == Stage::Source && s.shell.trail.multiple() {
                        s.step_origin(1, tx);
                    } else {
                        let id = s
                            .selection
                            .device
                            .and_then(|node| {
                                s.strips.iter().find(|strip| {
                                    strip.node_id == node || strip.chain_nodes.contains(&node)
                                })
                            })
                            .map(|strip| strip.id.clone())
                            .unwrap_or_else(|| s.selected_track_name().to_owned());
                        s.jump_to_source_for_id(&id, tx);
                    }
                }
                true
            }
            "d" | "D" if s.shell.dock == Some(Dock::Sketch) => {
                if !repeat {
                    s.sketch_view.draw_mode = !s.sketch_view.draw_mode;
                    s.set_status(if s.sketch_view.draw_mode {
                        "Sketch draw mode on"
                    } else {
                        "Sketch select mode"
                    });
                }
                true
            }
            "l" | "L" => {
                if !repeat {
                    s.toggle_loop();
                }
                true
            }
            "f" | "F" => {
                if !repeat {
                    s.toggle_follow_playhead();
                }
                true
            }
            "a" | "A" if s.abx.compare_active || s.abx.clips_loaded() => {
                if !repeat {
                    s.switch_abx(AbxSide::A);
                }
                true
            }
            "a" | "A" => {
                if !repeat {
                    s.toggle_all_automation();
                }
                true
            }
            "b" | "B" if s.abx.compare_active || s.abx.clips_loaded() => {
                if !repeat {
                    s.switch_abx(AbxSide::B);
                }
                true
            }
            "x" | "X" if s.abx.compare_active || s.abx.clips_loaded() => {
                if !repeat {
                    s.switch_abx(AbxSide::X);
                }
                true
            }
            "[" => {
                if !repeat {
                    s.jump_section(-1);
                }
                true
            }
            "]" => {
                if !repeat {
                    s.jump_section(1);
                }
                true
            }
            "+" | "=" => {
                s.zoom_arrangement_keyboard(1.25);
                true
            }
            "-" | "_" => {
                s.zoom_arrangement_keyboard(0.8);
                true
            }
            "0" => {
                if !repeat {
                    s.reset_arrangement_zoom();
                }
                true
            }
            "?" => {
                if !repeat {
                    s.shell.show_shortcuts_popup = !s.shell.show_shortcuts_popup;
                }
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Root `.on_key_up` handler releasing held `muz-kb` QWERTY notes cleanly.
pub fn on_key_up(s: &mut DeskState, _e: &KeyEvent, tx: &mut Tx) -> bool {
    if tx.focused().is_some_and(|k| k != LIBRARY_TREE_KEY) || s.library.picker.is_some() {
        return false;
    }
    if s.qwerty_armed
        && let Some(code) = tx.physical_key()
        && code != Code::Space
    {
        let out = handle_code(&mut s.keyboard, code, false, false);
        if out.handled {
            for ev in out.events {
                s.handle_kb_event(ev);
            }
            return true;
        }
    }
    false
}
