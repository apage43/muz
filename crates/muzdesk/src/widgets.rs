//! Shared visual grammar and reusable controls for `mz desk`.
//!
//! Enforces four distinct visual kinds so interactive controls, toggles, readouts,
//! and navigation links are never visually confused:
//! 1. `button` — raised fill + `1px` strong border + clear hover/press + `Cursor::Default` + `.help(...)`.
//! 2. `toggle` — same geometry; solid fill + high-contrast ink when active (`M` red, `S` yellow, others accent).
//! 3. `label` / `status` — flat borderless text with optional dot, NO fill, NO border, NO hover, `Cursor::Default`.
//! 4. `link` — accent text with hover treatment and `Cursor::Pointer` (the ONLY hand cursor).
//!
//! All text uses `theme::type_*()` tokens (`>= 11.0px` hard floor).

use crate::theme;
use rune::{Color, Cursor, El, TextStyle, col, el, row, text};

/// Render text using an explicit `theme::type_*()` token.
#[inline]
pub fn styled_text(s: impl Into<String>, style: TextStyle, color: Color) -> El {
    text(s.into()).font(style).color(color)
}

#[inline]
pub fn heading_text(s: impl Into<String>) -> El {
    styled_text(s, theme::type_heading(), theme::text())
}

#[inline]
pub fn body_text(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_body(), color)
}

#[inline]
pub fn body_bold(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_body_bold(), color)
}

#[inline]
pub fn control_text(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_control(), color)
}

#[inline]
pub fn control_mono(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_control_mono(), color)
}

#[inline]
pub fn meta_text(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_meta(), color)
}

#[inline]
pub fn meta_bold(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_meta_bold(), color)
}

#[inline]
pub fn meta_mono(s: impl Into<String>, color: Color) -> El {
    styled_text(s, theme::type_meta_mono(), color)
}

#[inline]
pub fn dot(size: f32, color: Color) -> El {
    el().size(size, size).radius(size * 0.5).fill(color)
}

// ============================================================================
// Kind 1: Buttons (raised fill + 1px strong border + hover + press + tooltip)
// ============================================================================

/// Standard `28px` raised button with strong hover/press feedback and tooltip.
pub fn button(key: impl Into<String>, label: impl Into<String>, help: impl Into<String>) -> El {
    row()
        .key(key)
        .h(28.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .radius(6.0)
        .fill(theme::raised())
        .border(1.0, theme::line_strong())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(control_text(label, theme::text()))
}

/// Slightly tighter `24px` button for dense toolbars/rows (still >= 24px hit height).
pub fn compact_button(
    key: impl Into<String>,
    label: impl Into<String>,
    help: impl Into<String>,
) -> El {
    compact_button_with_content(key, control_text(label, theme::text()), help)
}

pub(crate) fn compact_button_with_content(
    key: impl Into<String>,
    content: El,
    help: impl Into<String>,
) -> El {
    row()
        .key(key)
        .h(24.0)
        .px(8.0)
        .gap(5.0)
        .items_center()
        .justify_center()
        .radius(5.0)
        .fill(theme::raised())
        .border(1.0, theme::line_strong())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(content)
}

/// Positive / confirm action button (e.g. Apply to source, Send answer).
/// Uses high-contrast `theme::text()` ink (`>= 7:1`, consistent with `button_cta`).
pub fn button_ok(key: impl Into<String>, label: impl Into<String>, help: impl Into<String>) -> El {
    row()
        .key(key)
        .h(26.0)
        .px(10.0)
        .gap(5.0)
        .items_center()
        .justify_center()
        .radius(6.0)
        .fill(theme::ok_fill())
        .border(1.0, theme::ok())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(control_text(label, theme::text()))
}

/// Attention / CTA action button (e.g. Switch to ready revision).
pub fn button_cta(key: impl Into<String>, label: impl Into<String>, help: impl Into<String>) -> El {
    row()
        .key(key)
        .h(28.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .radius(6.0)
        .fill(theme::cta_fill())
        .border(1.0, theme::cta())
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(dot(6.0, theme::cta()))
        .child(control_text(label, theme::text()))
}

/// Disabled button with 42% opacity, `Cursor::NotAllowed`, and an explanatory tooltip.
pub fn button_disabled(
    key: impl Into<String>,
    label: impl Into<String>,
    reason: impl Into<String>,
) -> El {
    row()
        .key(key)
        .h(26.0)
        .px(10.0)
        .gap(5.0)
        .items_center()
        .justify_center()
        .radius(6.0)
        .fill(theme::raised())
        .border(1.0, theme::line())
        .opacity(0.42)
        .cursor(Cursor::NotAllowed)
        .help(reason)
        .child(control_text(label, theme::dim()))
}

/// Crisp `26×24px` panel close button with hover isolation.
pub fn close_button(key: impl Into<String>, help: impl Into<String>) -> El {
    el().key(key)
        .size(26.0, 24.0)
        .radius(5.0)
        .center()
        .fill(theme::raised())
        .border(1.0, theme::line_strong())
        .hover(theme::hover())
        .press(theme::press())
        .hover_alone()
        .cursor(Cursor::Default)
        .help(help)
        .child(styled_text("×", theme::type_control_bold(), theme::dim()))
}

// ============================================================================
// Kind 2: Toggles (solid fill + high-contrast ink when active)
// ============================================================================

/// Stateful toggle button (`28px` height). Solid fill + dark ink when active.
pub fn toggle(
    key: impl Into<String>,
    label: impl Into<String>,
    active: bool,
    active_fill: Color,
    active_fg: Color,
    help: impl Into<String>,
) -> El {
    row()
        .key(key)
        .h(28.0)
        .px(10.0)
        .gap(6.0)
        .items_center()
        .justify_center()
        .radius(6.0)
        .fill(if active { active_fill } else { theme::raised() })
        .border(
            1.0,
            if active {
                active_fill
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(control_text(
            label,
            if active { active_fg } else { theme::dim() },
        ))
}

/// Compact `24px` toggle (e.g. segmented control inside panel headers).
pub fn compact_toggle(
    key: impl Into<String>,
    label: impl Into<String>,
    active: bool,
    help: impl Into<String>,
) -> El {
    row()
        .key(key)
        .h(24.0)
        .px(9.0)
        .gap(5.0)
        .items_center()
        .justify_center()
        .radius(5.0)
        .fill(if active {
            theme::accent()
        } else {
            theme::raised()
        })
        .border(
            1.0,
            if active {
                theme::accent()
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::hover())
        .press(theme::press())
        .cursor(Cursor::Default)
        .help(help)
        .child(control_text(
            label,
            if active { theme::well() } else { theme::dim() },
        ))
}

/// Unmistakable `26×24px` Mute (`M`) or Solo (`S`) toggle (`12px` bold sans, `.hover_alone()`).
pub fn ms_toggle(key: impl Into<String>, is_mute: bool, active: bool, target_name: &str) -> El {
    let lbl = if is_mute { "M" } else { "S" };
    let active_fill = if is_mute { theme::bad() } else { theme::solo() };
    let help = if is_mute {
        if active {
            format!("Unmute {target_name}")
        } else {
            format!("Mute {target_name}")
        }
    } else if active {
        format!("Unsolo {target_name}")
    } else {
        format!("Solo {target_name}")
    };
    el().key(key)
        .size(26.0, 24.0)
        .radius(5.0)
        .center()
        .fill(if active { active_fill } else { theme::raised() })
        .border(
            1.0,
            if active {
                active_fill
            } else {
                theme::line_strong()
            },
        )
        .hover(theme::wash(0.12))
        .press(theme::press())
        .hover_alone()
        .cursor(Cursor::Default)
        .help(help)
        .child(styled_text(
            lbl,
            theme::type_control_bold(),
            if active { theme::well() } else { theme::dim() },
        ))
}

/// Active-underline tab control (distinct from raised buttons).
pub fn tab(
    key: impl Into<String>,
    label: impl Into<String>,
    active: bool,
    attention: bool,
    help: impl Into<String>,
) -> El {
    let fg = if active {
        theme::text()
    } else if attention {
        theme::cta()
    } else {
        theme::dim()
    };
    let bar_col = if active {
        theme::accent()
    } else if attention {
        theme::cta()
    } else {
        theme::shade(0.0)
    };
    col()
        .key(key)
        .h(28.0)
        .px(8.0)
        .justify_between()
        .items_center()
        .radius(4.0)
        .hover(theme::hover_subtle())
        .press(theme::hover())
        .cursor(Cursor::Default)
        .help(help)
        .child(el().h(2.0))
        .child(
            row()
                .items_center()
                .gap(5.0)
                .children(attention.then(|| dot(6.0, theme::cta())))
                .child(control_text(label, fg)),
        )
        .child(el().w_full().h(2.0).radius(1.0).fill(bar_col))
}

// ============================================================================
// Kind 3: Labels, Status, & Recessed Readouts (NO hover, NO button border)
// ============================================================================

/// Flat borderless status indicator with optional leading dot and tooltip.
pub fn status_label(
    dot_color: Option<Color>,
    text_str: impl Into<String>,
    ink: Color,
    tooltip: Option<String>,
) -> El {
    let mut r = row()
        .items_center()
        .gap(5.0)
        .cursor(Cursor::Default)
        .children(dot_color.map(|c| dot(6.0, c)))
        .child(meta_text(text_str, ink));
    if let Some(tip) = tooltip {
        r = r.help(tip);
    }
    r
}

/// Subtle non-interactive tag for metadata (e.g. `Value edit`, `Frozen`, `Recommended`).
/// Uses soft tinted background with NO border and NO hover so it never reads as a button.
pub fn tag(label: impl Into<String>, fill: Color, fg: Color) -> El {
    el().px(6.0)
        .py(2.0)
        .radius(4.0)
        .fill(fill)
        .cursor(Cursor::Default)
        .child(meta_bold(label, fg))
}

/// Recessed display well for non-interactive readouts (clock, meter/BPM, live meters).
pub fn readout_well() -> El {
    row()
        .h(28.0)
        .px(9.0)
        .gap(7.0)
        .items_center()
        .radius(6.0)
        .fill(theme::well())
        .border(1.0, theme::line())
        .cursor(Cursor::Default)
}

// ============================================================================
// Kind 4: Links (accent ink, subtle underline, Cursor::Pointer — ONLY hand cursor)
// ============================================================================

/// Clickable navigation or jump link (`→ drum bus`, `Go to bar 17`, `↗ file:line`).
/// Uses `Cursor::Pointer` — the ONLY element kind with a hand cursor.
pub fn link(key: impl Into<String>, label: impl Into<String>, help: impl Into<String>) -> El {
    col()
        .key(key)
        .px(4.0)
        .py(2.0)
        .radius(4.0)
        .hover(theme::hover_subtle())
        .press(theme::hover())
        .hover_alone()
        .cursor(Cursor::Pointer)
        .help(help)
        .child(meta_bold(label, theme::accent()))
        .child(el().w_full().h(1.0).fill(theme::accent_fill()))
}

/// A name in the arrangement, Mix or Flow. Its full accessible name survives
/// abbreviation. A focused name opens on Return, leaving Space for transport.
pub(crate) fn name_button(
    el: El,
    label: String,
    activate: impl Fn(&mut crate::DeskState) + Clone + 'static,
) -> El {
    el.role("button")
        .label(label)
        .focusable(true)
        .focus_ring(1.5, 0.0, theme::accent())
        .on_press(activate.clone())
        .on_key(
            move |st: &mut crate::DeskState, event: &rune::KeyEvent, tx: &mut rune::Tx| {
                if event.mods != rune::Mods::default() {
                    return false;
                }
                match &event.key {
                    rune::Key::Enter => {
                        if !tx.key_repeat() {
                            activate(st);
                        }
                        true
                    }
                    rune::Key::Text(t) if t == " " => {
                        if !tx.key_repeat() {
                            st.toggle_play();
                        }
                        true
                    }
                    _ => false,
                }
            },
        )
}
