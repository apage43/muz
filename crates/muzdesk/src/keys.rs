//! Global keyboard routing (`AppSpec::on_key` + root `on_key_up`) for `mz desk`.
//!
//! Routing priority:
//! 1. `Ctrl+K` toggles Piece Switcher modal; `Ctrl+B` toggles Library sidebar.
//! 2. When a `TextEdit` is focused (`tx.focused().is_some()`), let text editing run (`Esc` blurs).
//! 3. `Esc` panics live audition (`AllNotesOff`), disarms QWERTY keyboard, closes modals/popovers.
//! 4. `Space` always toggles Play/Pause (even when QWERTY piano is armed).
//! 5. When `Keys` / QWERTY noodling (`s.qwerty_armed`) is enabled, physical keys drive `muz_kb`.
//! 6. Studio drawer shortcuts (`1` Listen-only, `2` Mix, `3` Sketch, `4` Keys, `5` Source, `6` Review),
//!    transport, loop (`L`), section nav (`[`/`]`, `Home`), zoom (`+`/`-`/`0`), A/B/X (`a`/`b`/`x`),
//!    and sketch undo/redo/delete.

use crate::state::{AbxSide, DeskState};
use muz_kb::handle_code;
use rune::{Key, KeyEvent, PhysicalKeyCode as Code, Tx};

/// Main `AppSpec::on_key` handler. Returns `true` when the key was consumed.
pub fn on_key(s: &mut DeskState, e: &KeyEvent, tx: &mut Tx) -> bool {
    let repeat = tx.key_repeat();

    // 1. Ctrl+K toggles Piece Switcher modal globally; Ctrl+B toggles Library drawer
    if matches!(e.key, Key::Command('k' | 'K')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            s.library.toggle_picker();
        }
        return true;
    }
    if matches!(e.key, Key::Command('b' | 'B')) && (e.mods.ctrl || e.mods.cmd) && !e.mods.alt {
        if !repeat {
            s.toggle_library_drawer();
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

    // 3. Escape panics audition voices, disarms QWERTY keyboard, closes drawers/inspectors
    if matches!(e.key, Key::Escape) {
        if !repeat {
            s.panic_audition();
            s.qwerty_armed = false;
            s.library.drawer_open = false;
            s.selected_flow_node = None;
            s.sync_live_bindings();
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

    // 5. Global transport, progressive-disclosure panel toggles, A/B/X, section, zoom, and sketch shortcuts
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
        Key::Delete | Key::Backspace if s.panels.sketch => {
            if !repeat {
                let removed = s.sketch.delete_selected();
                if removed > 0 {
                    s.last_status = format!("Deleted {removed} sketch note(s)");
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
                    s.toggle_sketch();
                }
                true
            }
            "4" => {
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
            "l" | "L" => {
                if !repeat {
                    s.toggle_loop();
                }
                true
            }
            "a" | "A" if s.abx.compare_active || s.panels.review => {
                if !repeat {
                    s.switch_abx(AbxSide::A);
                }
                true
            }
            "b" | "B" if s.abx.compare_active || s.panels.review => {
                if !repeat {
                    s.switch_abx(AbxSide::B);
                }
                true
            }
            "x" | "X" if s.abx.compare_active || s.panels.review => {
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
