//! Studio dark palette and typography tokens for `mz desk`, built on `rune::oklch`
//! with strict WCAG contrast and an enforced `11.0px` typography floor.

use muz_types::LensKind;
use rune::{Color, HelpLook, TextStyle, oklch, oklcha};

/// Absolute minimum text size anywhere in `mz desk` (logical px).
pub const MIN_FONT_SIZE: f32 = 11.0;

/// Row height for `type_code()` (`13px` mono source lines).
pub const CODE_ROW_H: f32 = 20.0;

// ---- Surfaces ----

pub fn bg() -> Color {
    oklch(0.155, 0.008, 260.0)
}
pub fn panel() -> Color {
    oklch(0.195, 0.009, 260.0)
}
pub fn surface() -> Color {
    oklch(0.23, 0.010, 260.0)
}
pub fn raised() -> Color {
    oklch(0.275, 0.012, 260.0)
}
/// Selected row/card fill darker than `raised()` so child controls remain clearly elevated.
pub fn focus_card() -> Color {
    oklch(0.22, 0.028, 250.0)
}
pub fn well() -> Color {
    oklch(0.13, 0.007, 260.0)
}
pub fn line() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.10)
}
pub fn line_strong() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.20)
}

// ---- Ink ----

pub fn text() -> Color {
    oklch(0.94, 0.005, 260.0)
}
pub fn dim() -> Color {
    oklch(0.81, 0.012, 260.0)
}
pub fn faint() -> Color {
    oklch(0.71, 0.014, 260.0)
}

// ---- Semantic Roles ----

/// Selection and active state (accent blue).
pub fn accent() -> Color {
    oklch(0.72, 0.14, 250.0)
}
pub fn accent_fill() -> Color {
    oklch(0.295, 0.09, 250.0)
}
/// Playhead and loop indicator (amber — reserved for playhead/loop).
pub fn playhead() -> Color {
    oklch(0.84, 0.16, 72.0)
}
/// Success and active playback (green).
pub fn ok() -> Color {
    oklch(0.75, 0.14, 152.0)
}
pub fn ok_fill() -> Color {
    oklch(0.285, 0.075, 152.0)
}
/// Solo indicator (distinct yellow).
pub fn solo() -> Color {
    oklch(0.84, 0.16, 92.0)
}
pub fn solo_fill() -> Color {
    oklch(0.295, 0.08, 92.0)
}
/// Warning / attention / needs user answer (orange CTA).
pub fn warn() -> Color {
    oklch(0.78, 0.16, 55.0)
}
pub fn warn_fill() -> Color {
    oklch(0.295, 0.085, 55.0)
}
/// Alias for CTA orange (unanswered requests / pending revision).
pub fn cta() -> Color {
    warn()
}
pub fn cta_fill() -> Color {
    warn_fill()
}
/// Mute and error (red).
pub fn bad() -> Color {
    oklch(0.66, 0.19, 25.0)
}
pub fn bad_fill() -> Color {
    oklch(0.295, 0.095, 25.0)
}
/// Frozen / cached neutral-cool tint.
pub fn frozen() -> Color {
    oklch(0.78, 0.10, 215.0)
}
pub fn frozen_fill() -> Color {
    oklch(0.285, 0.065, 215.0)
}
pub fn silent_pill() -> Color {
    oklch(0.31, 0.07, 205.0)
}
pub fn silent_ink() -> Color {
    oklch(0.84, 0.10, 205.0)
}

pub fn hover() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.10)
}
pub fn hover_subtle() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.05)
}
pub fn press() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.18)
}
pub fn wash(alpha: f32) -> Color {
    oklcha(1.0, 0.0, 0.0, alpha)
}
pub fn shade(alpha: f32) -> Color {
    oklcha(0.0, 0.0, 0.0, alpha)
}

// ---- Typography Scale (Hard Floor = 11.0px) ----

/// Bar:beat transport clock (`22px` bold mono).
pub fn type_clock() -> TextStyle {
    TextStyle::new(22.0, 700.0).mono()
}
/// Piece title (`17px` semibold sans).
pub fn type_title() -> TextStyle {
    TextStyle::new(17.0, 650.0)
}
/// Panel & section headings in sentence case (`14px` semibold sans).
pub fn type_heading() -> TextStyle {
    TextStyle::new(14.0, 600.0)
}
/// Primary body prose, track names, notes, list rows (`13px` sans).
pub fn type_body() -> TextStyle {
    TextStyle::new(13.0, 450.0)
}
/// Emphasized body / selected track name (`13px` semibold sans).
pub fn type_body_bold() -> TextStyle {
    TextStyle::new(13.0, 600.0)
}
/// Buttons, tabs, toggles, M/S (`12px` semibold sans).
pub fn type_control() -> TextStyle {
    TextStyle::new(12.0, 600.0)
}
/// Strong control text such as M/S (`12px` bold sans).
pub fn type_control_bold() -> TextStyle {
    TextStyle::new(12.0, 700.0)
}
/// Numeric control / readout text (`12px` semibold mono).
pub fn type_control_mono() -> TextStyle {
    TextStyle::new(12.0, 600.0).mono()
}
/// Secondary metadata — hard typography floor (`11px` sans).
pub fn type_meta() -> TextStyle {
    TextStyle::new(MIN_FONT_SIZE, 500.0)
}
/// Emphasized metadata (`11px` semibold sans).
pub fn type_meta_bold() -> TextStyle {
    TextStyle::new(MIN_FONT_SIZE, 620.0)
}
/// Numeric metadata (dB, Hz, CPU %, line numbers) — hard floor (`11px` mono).
pub fn type_meta_mono() -> TextStyle {
    TextStyle::new(MIN_FONT_SIZE, 540.0).mono()
}
/// Source code viewport (`13px` mono, paired with `CODE_ROW_H = 20.0`).
pub fn type_code() -> TextStyle {
    TextStyle::new(13.0, 480.0).mono()
}

/// Studio-dark tooltip theme applied once on `Cx::help_look`.
pub fn help_look() -> HelpLook {
    HelpLook::system(true)
        .fill(raised())
        .ink(text())
        .ring(1.0, line_strong())
        .radius(6.0)
        .padding(9.0, 6.0)
        .font(type_control())
        .keycaps(surface(), dim(), type_meta_mono(), false)
        .max_width(Some(320.0))
        .delay(0.32)
}

/// Track/bus identity hues with restrained studio chroma (`0.095`) and clear OKLCH
/// separation from reserved status roles (`ok`, `bad`, `warn`, `frozen`, `solo`, `playhead`).
pub fn bus_hue(index: usize) -> Color {
    const HUES: [f32; 8] = [262.0, 176.0, 310.0, 125.0, 345.0, 232.0, 285.0, 196.0];
    let hue = HUES[index % HUES.len()];
    oklch(0.66, 0.095, hue)
}

pub fn bus_hue_dim(index: usize) -> Color {
    const HUES: [f32; 8] = [262.0, 176.0, 310.0, 125.0, 345.0, 232.0, 285.0, 196.0];
    let hue = HUES[index % HUES.len()];
    oklch(0.32, 0.055, hue)
}

/// Track bar/note hue: tracks share the bus palette.
pub fn track(index: usize) -> Color {
    bus_hue(index)
}

pub fn track_dim(index: usize) -> Color {
    bus_hue_dim(index)
}

// ---- Drum Percussion Band Accents ----

/// Kick / Sub / Low percussion band (warm punchy amber/coral).
pub fn drum_kick() -> Color {
    oklch(0.76, 0.17, 36.0)
}
/// Snare / Clap / Tom mid percussion band (crisp bright warm-white/gold).
pub fn drum_snare() -> Color {
    oklch(0.92, 0.09, 86.0)
}
/// Hats / Ride / Crash / Shaker high percussion band (cool cyan/ice).
pub fn drum_hat() -> Color {
    oklch(0.82, 0.12, 205.0)
}

// ---- Signal Flow Graph Connector Accents ----

/// Main audio bus routing arrow.
pub fn flow_main() -> Color {
    oklch(0.78, 0.05, 250.0)
}
/// Aux send routing arrow (distinct muted violet-cyan).
pub fn flow_aux() -> Color {
    oklch(0.74, 0.13, 295.0)
}
/// Sidechain key routing arrow (crisp studio amber).
pub fn flow_sidechain() -> Color {
    oklch(0.80, 0.16, 58.0)
}

/// Plain musician wording for staged change edit grades (no `Iso`/`Proj`/`Opaque` jargon).
pub fn lens_colors(kind: LensKind) -> (Color, Color, &'static str) {
    match kind {
        LensKind::Iso => (
            oklch(0.30, 0.08, 152.0),
            oklch(0.82, 0.13, 152.0),
            "Value edit",
        ),
        LensKind::Proj => (
            oklch(0.31, 0.09, 250.0),
            oklch(0.83, 0.12, 250.0),
            "Passage rewrite",
        ),
        LensKind::Opaque => (oklch(0.34, 0.09, 55.0), oklch(0.86, 0.14, 55.0), "Pinned"),
    }
}

/// Humanize internal section identifiers (`intro_ignition#1` -> `"Intro ignition"`,
/// `chorus#2` -> `"Chorus (2)"` when repeated).
pub fn humanize_section_id(raw: &str, total_occurrences: usize) -> String {
    let (base, occ) = match raw.rsplit_once('#') {
        Some((b, n)) => (b, n.parse::<usize>().ok()),
        None => (raw, None),
    };
    let mut words = String::with_capacity(base.len() + 6);
    let mut first = true;
    for part in base.split(['_', '-']).filter(|s| !s.is_empty()) {
        if !first {
            words.push(' ');
        }
        let mut chars = part.chars();
        if let Some(c) = chars.next() {
            if first {
                for up in c.to_uppercase() {
                    words.push(up);
                }
            } else {
                words.push(c);
            }
            words.push_str(chars.as_str());
        }
        first = false;
    }
    if words.is_empty() {
        words.push_str(raw);
    }
    if total_occurrences > 1
        && let Some(n) = occ
        && n > 1
    {
        words.push_str(&format!(" ({n})"));
    }
    words
}

/// Humanize a bus or track identifier lightly when shown as a group title (`drum_bus` -> `"Drum bus"`).
pub fn humanize_bus_name(raw: &str) -> String {
    humanize_section_id(raw, 1)
}

/// Never leak full OS filesystem paths (like `/home/...`) into visible UI status chrome.
pub fn sanitize_status_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (i, token) in raw.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        if token.starts_with('/') && token.len() > 1 {
            let p = std::path::Path::new(token);
            let short = p.file_name().and_then(|n| n.to_str()).unwrap_or(token);
            out.push_str(short);
        } else {
            out.push_str(token);
        }
    }
    out
}

pub fn code_keyword() -> Color {
    oklch(0.76, 0.14, 302.0)
}
pub fn code_builtin() -> Color {
    oklch(0.80, 0.12, 200.0)
}
pub fn code_op() -> Color {
    oklch(0.76, 0.14, 248.0)
}
pub fn code_ident() -> Color {
    oklch(0.92, 0.012, 255.0)
}
pub fn code_punct() -> Color {
    oklch(0.77, 0.015, 255.0)
}
pub fn code_number() -> Color {
    oklch(0.84, 0.14, 72.0)
}
pub fn code_string() -> Color {
    oklch(0.80, 0.13, 148.0)
}
pub fn code_comment() -> Color {
    oklch(0.64, 0.02, 255.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Color, b: Color) -> f32 {
        let y = |c: Color| {
            0.2126 * c.r.clamp(0.0, 1.0)
                + 0.7152 * c.g.clamp(0.0, 1.0)
                + 0.0722 * c.b.clamp(0.0, 1.0)
        };
        let (x, z) = (y(a), y(b));
        (x.max(z) + 0.05) / (x.min(z) + 0.05)
    }

    fn oklab_distance(a: Color, b: Color) -> f32 {
        let [l1, a1, b1, _] = a.to_oklab();
        let [l2, a2, b2, _] = b.to_oklab();
        ((l1 - l2).powi(2) + (a1 - a2).powi(2) + (b1 - b2).powi(2)).sqrt()
    }

    #[test]
    fn text_tiers_meet_wcag_aa_contrast_on_all_surfaces_and_semantic_fills() {
        let surfaces = [
            (bg(), "bg"),
            (panel(), "panel"),
            (surface(), "surface"),
            (raised(), "raised"),
            (well(), "well"),
            (focus_card(), "focus_card"),
            (ok_fill(), "ok_fill"),
            (warn_fill(), "warn_fill"),
            (bad_fill(), "bad_fill"),
            (accent_fill(), "accent_fill"),
            (frozen_fill(), "frozen_fill"),
            (solo_fill(), "solo_fill"),
        ];
        for (surface_col, name) in surfaces {
            let c_faint = contrast(faint(), surface_col);
            let c_dim = contrast(dim(), surface_col);
            let c_text = contrast(text(), surface_col);
            assert!(
                c_faint >= 4.5,
                "faint on {name} must meet WCAG AA >= 4.5:1, got {c_faint:.2}"
            );
            assert!(
                c_dim >= 4.5,
                "dim on {name} must meet WCAG AA >= 4.5:1, got {c_dim:.2}"
            );
            assert!(
                c_text >= 7.0,
                "text on {name} must meet WCAG AAA >= 7.0:1, got {c_text:.2}"
            );
        }

        // High-contrast confirmation/CTA buttons (`button_ok` and `button_cta`)
        assert!(
            contrast(text(), ok_fill()) >= 7.0,
            "button_ok text on ok_fill must be >= 7.0:1, got {:.2}",
            contrast(text(), ok_fill())
        );
        assert!(
            contrast(text(), cta_fill()) >= 7.0,
            "button_cta text on cta_fill must be >= 7.0:1, got {:.2}",
            contrast(text(), cta_fill())
        );
    }

    #[test]
    fn bus_hues_maintain_oklch_perceptual_separation_from_status_roles() {
        let status_roles = [
            (ok(), "ok"),
            (bad(), "bad"),
            (warn(), "warn"),
            (frozen(), "frozen"),
            (solo(), "solo"),
            (playhead(), "playhead"),
        ];
        for i in 0..8 {
            let bh = bus_hue(i);
            for (sc, name) in status_roles {
                let d = oklab_distance(bh, sc);
                assert!(
                    d >= 0.10,
                    "bus_hue({i}) too close to reserved status `{name}` in Oklab: {d:.4} < 0.10"
                );
            }
        }
    }

    #[test]
    fn section_humanizer_and_path_sanitizer_work() {
        assert_eq!(humanize_section_id("intro_ignition#1", 1), "Intro ignition");
        assert_eq!(humanize_section_id("chorus#1", 2), "Chorus");
        assert_eq!(humanize_section_id("chorus#2", 2), "Chorus (2)");
        assert_eq!(
            sanitize_status_text("Loaded /var/tmp/demo/piece.mz cleanly"),
            "Loaded piece.mz cleanly"
        );
    }
}
