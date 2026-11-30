//! Studio dark palette for `mz desk`, built on `rune::oklch` with WCAG contrast
//! discipline across panels, badges, lens grades, and render horizons.

use muz_types::{LensKind, RenderHorizon};
use rune::{Color, oklch, oklcha};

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
    oklch(0.27, 0.012, 260.0)
}
pub fn well() -> Color {
    oklch(0.13, 0.007, 260.0)
}
pub fn line() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.09)
}
pub fn line_strong() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.16)
}

pub fn text() -> Color {
    oklch(0.94, 0.005, 260.0)
}
pub fn dim() -> Color {
    oklch(0.78, 0.012, 260.0)
}
pub fn faint() -> Color {
    oklch(0.64, 0.014, 260.0)
}

pub fn accent() -> Color {
    oklch(0.72, 0.14, 250.0)
}
pub fn accent_fill() -> Color {
    oklch(0.38, 0.10, 250.0)
}
pub fn playhead() -> Color {
    oklch(0.84, 0.16, 72.0)
}
pub fn ok() -> Color {
    oklch(0.74, 0.14, 152.0)
}
pub fn ok_fill() -> Color {
    oklch(0.32, 0.08, 152.0)
}
pub fn warn() -> Color {
    oklch(0.80, 0.15, 78.0)
}
pub fn warn_fill() -> Color {
    oklch(0.34, 0.08, 75.0)
}
pub fn bad() -> Color {
    oklch(0.68, 0.18, 25.0)
}
pub fn bad_fill() -> Color {
    oklch(0.34, 0.10, 25.0)
}
pub fn silent_pill() -> Color {
    oklch(0.33, 0.08, 205.0)
}
pub fn silent_ink() -> Color {
    oklch(0.84, 0.10, 205.0)
}

pub fn hover() -> Color {
    oklcha(1.0, 0.0, 0.0, 0.06)
}
pub fn wash(alpha: f32) -> Color {
    oklcha(1.0, 0.0, 0.0, alpha)
}
pub fn shade(alpha: f32) -> Color {
    oklcha(0.0, 0.0, 0.0, alpha)
}

/// Golden-angle distributed track hues so neighboring lanes stay visually distinct.
pub fn track(index: usize) -> Color {
    const HUES: [f32; 8] = [210.0, 152.0, 42.0, 290.0, 18.0, 185.0, 95.0, 330.0];
    let hue = HUES[index % HUES.len()];
    oklch(0.74, 0.13, hue)
}

pub fn track_dim(index: usize) -> Color {
    const HUES: [f32; 8] = [210.0, 152.0, 42.0, 290.0, 18.0, 185.0, 95.0, 330.0];
    let hue = HUES[index % HUES.len()];
    oklch(0.32, 0.07, hue)
}

pub fn lens_colors(kind: LensKind) -> (Color, Color, &'static str) {
    match kind {
        LensKind::Iso => (oklch(0.30, 0.08, 152.0), oklch(0.82, 0.13, 152.0), "Iso"),
        LensKind::Proj => (oklch(0.31, 0.09, 250.0), oklch(0.83, 0.12, 250.0), "Proj"),
        LensKind::Opaque => (oklch(0.34, 0.09, 68.0), oklch(0.86, 0.14, 72.0), "Opaque"),
    }
}

pub fn horizon_colors(horizon: &RenderHorizon) -> (Color, Color, &'static str) {
    match horizon {
        RenderHorizon::ExactCheckpoint { .. } => (
            oklch(0.28, 0.07, 155.0),
            oklch(0.80, 0.12, 155.0),
            "Checkpoint",
        ),
        RenderHorizon::OpaqueCachedStem { .. } => (
            oklch(0.32, 0.08, 295.0),
            oklch(0.83, 0.12, 295.0),
            "CachedStem",
        ),
        RenderHorizon::ExactFiniteHistory { .. } => (
            oklch(0.29, 0.07, 220.0),
            oklch(0.81, 0.11, 220.0),
            "FiniteHist",
        ),
        RenderHorizon::ApproximateAudition { .. } => (
            oklch(0.34, 0.08, 65.0),
            oklch(0.85, 0.13, 68.0),
            "Preview",
        ),
    }
}

pub fn code_keyword() -> Color {
    oklch(0.76, 0.13, 300.0)
}
pub fn code_ident() -> Color {
    oklch(0.84, 0.10, 220.0)
}
pub fn code_number() -> Color {
    oklch(0.82, 0.12, 65.0)
}
pub fn code_string() -> Color {
    oklch(0.80, 0.12, 145.0)
}
pub fn code_comment() -> Color {
    oklch(0.64, 0.02, 260.0)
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

    #[test]
    fn text_tiers_meet_wcag_contrast_on_dark_surfaces() {
        for (surface_col, name) in [(bg(), "bg"), (panel(), "panel"), (surface(), "surface")] {
            assert!(
                contrast(faint(), surface_col) >= 4.0,
                "faint on {name}: {:.2}",
                contrast(faint(), surface_col)
            );
            assert!(
                contrast(dim(), surface_col) >= 7.0,
                "dim on {name}: {:.2}",
                contrast(dim(), surface_col)
            );
            assert!(
                contrast(text(), surface_col) >= 12.0,
                "text on {name}: {:.2}",
                contrast(text(), surface_col)
            );
        }
    }
}
