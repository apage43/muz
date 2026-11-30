//! Global keyboard routing (`AppSpec::on_key` + root `on_key_up`) for `mz desk`.
//!
//! Routing priority:
//! 1. `Ctrl+K` toggles the Piece Switcher modal.
//! 2. When a `TextEdit` is focused (`tx.focused().is_some()`), let text editing run (`Esc` blurs/closes).
//! 3. `Esc` panics live audition (`AllNotesOff`), disarms QWERTY noodling, closes modals/popovers.
//! 4. When QWERTY noodling (`s.qwerty_armed`) is enabled and nothing is focused:
//!    physical key down/up drives `muz_kb::handle_code`, keeping `Space` free for Play/Pause.
//! 5. Global transport, loop, A/B/X, section navigation, zoom, and sketch shortcuts.

use crate::state::{AbxSide, DeskState};
use muz_kb::handle_code;
use rune::{Key, KeyEvent, PhysicalKeyCode as Code, Tx};

/// Main `AppSpec::on_key` handler. Returns `true` when the key was consumed.
pub fn on_key(s: &mut DeskState, e: &KeyEvent, tx: &mut Tx) -> bool {
    let repeat = tx.key_repeat();

    // 1. Ctrl+K toggles Piece Switcher modal globally
    if matches!(e.key, Key::Command('k' | 'K')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            s.library.toggle_picker();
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
                }
                return true;
            }
            Key::Up => {
                if let Some(p) = s.library.picker.as_mut() {
                    p.step(false);
                }
                return true;
            }
            Key::Enter => {
                if !repeat
                    && let Some(idx) = s.library.picker.as_ref().and_then(|p| p.chosen_entry_index())
                    && let Some(entry) = s.library.entries.get(idx).cloned()
                {
                    s.library.close_picker();
                    s.open_piece_path(&entry.path);
                }
                return true;
            }
            _ => return false,
        }
    }

    // 2. If any TextEdit has focus (note draft, answer comment), only intercept Escape to blur
    if tx.focused().is_some() {
        if matches!(e.key, Key::Escape) {
            tx.blur();
            return true;
        }
        return false;
    }

    // 3. Escape panics audition voices, disarms QWERTY keyboard, closes drawers
    if matches!(e.key, Key::Escape) {
        if !repeat {
            s.panic_audition();
            s.qwerty_armed = false;
            s.library.drawer_open = false;
            s.selected_flow_node = None;
            s.last_status = "All notes off · QWERTY disarmed".into();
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

    // 4. QWERTY live noodling via muz-kb when armed (physical key layout independent)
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

    // 5. Global transport, A/B/X, section, zoom, and sketch editing shortcuts
    // Ctrl+Z / Ctrl+Shift+Z for sketch undo / redo
    if matches!(e.key, Key::Command('z' | 'Z')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            if e.mods.shift {
                if s.sketch.redo() {
                    s.last_status = "Sketch redo".into();
                }
            } else if s.sketch.undo() {
                s.last_status = "Sketch undo".into();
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
        Key::Left => {
            s.step_bars(-1);
            true
        }
        Key::Right => {
            s.step_bars(1);
            true
        }
        Key::Delete | Key::Backspace => {
            if !repeat {
                let removed = s.sketch.delete_selected();
                if removed > 0 {
                    s.last_status = format!("Deleted {removed} sketch note(s)");
                }
            }
            true
        }
        Key::Text(t) if !e.mods.ctrl && !e.mods.cmd && !e.mods.alt => match t.as_str() {
            "l" | "L" => {
                if !repeat {
                    s.toggle_loop();
                }
                true
            }
            "1" => {
                if !repeat {
                    s.switch_abx(AbxSide::A);
                }
                true
            }
            "2" => {
                if !repeat {
                    s.switch_abx(AbxSide::B);
                }
                true
            }
            "3" => {
                if !repeat {
                    s.switch_abx(AbxSide::X);
                }
                true
            }
            "a" | "A" if s.abx.compare_active => {
                if !repeat {
                    s.switch_abx(AbxSide::A);
                }
                true
            }
            "b" | "B" if s.abx.compare_active => {
                if !repeat {
                    s.switch_abx(AbxSide::B);
                }
                true
            }
            "x" | "X" if s.abx.compare_active => {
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
                s.zoom_arrangement(1.25, 0.5);
                true
            }
            "-" | "_" => {
                s.zoom_arrangement(0.8, 0.5);
                true
            }
            "0" => {
                if !repeat {
                    s.reset_arrangement_zoom();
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
    if tx.focused().is_some() || s.library.picker.is_some() {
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
