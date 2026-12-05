//! Human rendering of compiler diagnostics: `level[code]: message`, the
//! `file:line:col` pointer, and the source line with its span underlined.

use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};

/// Where a byte offset falls in a source file.
pub(crate) struct SourcePoint {
    /// 1-based line.
    pub line: usize,
    /// 1-based column, in characters.
    pub col: usize,
    /// The whole line holding the offset, when the file could be read.
    pub text: Option<String>,
    /// Characters of `span` on that line (at least one, so an empty span
    /// still gets a caret).
    pub width: usize,
}

/// Renders each diagnostic once, underlining `span.start..span.end` on the
/// source line where it starts (to the end of that line when the span runs
/// on).
pub fn render_diagnostics(diags: &[Diagnostic]) -> String {
    render_diagnostics_with(diags, |_| None)
}

/// [`render_diagnostics`], taking the text of a file from `source` when it
/// gives one (an expression that is in no file) and from disk otherwise.
pub(crate) fn render_diagnostics_with(
    diags: &[Diagnostic],
    source: impl Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::new();
    for d in diags {
        let level = match d.severity {
            DiagnosticSeverity::Error => "error",
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Note => "note",
        };
        out.push_str(&format!("{level}[{}]: {}\n", d.code, d.message));
        let point = match source(&d.file) {
            Some(src) => locate_in(&src, d.span),
            None => locate(&d.file, d.span),
        };
        out.push_str(&render_point(&d.file, point));
    }
    out.trim_end().to_owned()
}

/// The `--> file:line:col` pointer and the underlined source line of `span`.
pub(crate) fn render_location(file: &str, span: ByteSpan) -> String {
    render_point(file, locate(file, span))
}

fn render_point(file: &str, point: SourcePoint) -> String {
    let mut out = format!("  --> {}:{}:{}\n", file, point.line, point.col);
    if let Some(text) = point.text {
        let gutter = point.line.to_string().len().max(2);
        let blank = " ".repeat(gutter);
        // Keep tabs so the carets line up under the span.
        let pad: String = text
            .chars()
            .take(point.col - 1)
            .map(|c| if c == '\t' { '\t' } else { ' ' })
            .collect();
        let carets = "^".repeat(point.width);
        out.push_str(&format!(
            "{blank} |\n{:>gutter$} | {text}\n{blank} | {pad}{carets}\n",
            point.line
        ));
    }
    out
}

/// Line, column and the source line of byte `byte_offset` in `file`.
pub(crate) fn source_location(file: &str, byte_offset: usize) -> (usize, usize, Option<String>) {
    let at = byte_offset as u32;
    let point = locate(file, ByteSpan { start: at, end: at });
    (point.line, point.col, point.text)
}

pub(crate) fn locate(file: &str, span: ByteSpan) -> SourcePoint {
    match std::fs::read_to_string(file) {
        Ok(src) => locate_in(&src, span),
        Err(_) => SourcePoint {
            line: 1,
            col: 1,
            text: None,
            width: 1,
        },
    }
}

fn floor_boundary(src: &str, mut at: usize) -> usize {
    at = at.min(src.len());
    while !src.is_char_boundary(at) {
        at -= 1;
    }
    at
}

pub(crate) fn locate_in(src: &str, span: ByteSpan) -> SourcePoint {
    let start = floor_boundary(src, span.start as usize);
    let end = floor_boundary(src, (span.end as usize).max(start));
    let prefix = &src[..start];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let line_end = src[line_start..]
        .find('\n')
        .map_or(src.len(), |rel| line_start + rel);
    let text = src[line_start..line_end].trim_end_matches('\r');
    let col = src[line_start..start].chars().count() + 1;
    let width = src[start..end.min(line_end)].chars().count().max(1);
    SourcePoint {
        line,
        col,
        text: Some(text.to_owned()),
        width,
    }
}
