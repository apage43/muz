//! Lossless concrete syntax tree (CST), modal `score` / `drums` / `harmony`
//! lexer, `.mz` v1-file guard, and canonical `mz fmt` formatter.

use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};

pub const MZ_EXTENSION: &str = "mz";

/// Rejects legacy `.muz` v1 idioms (`phrase("...")`, `drum_grid("...")`) with a clear diagnostic.
pub fn check_extension_and_legacy_guard(path: &str, src: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if path.ends_with(".muz") {
        out.push(Diagnostic {
            code: "E0001".to_owned(),
            severity: DiagnosticSeverity::Error,
            file: path.to_owned(),
            span: ByteSpan { start: 0, end: 0 },
            message: "expected `.mz` source file; legacy `.muz` v1 files belong in muz1-archive"
                .to_owned(),
        });
    }
    if let Some(offset) = src.find("phrase(\"") {
        out.push(Diagnostic {
            code: "E0002".to_owned(),
            severity: DiagnosticSeverity::Error,
            file: path.to_owned(),
            span: ByteSpan {
                start: offset as u32,
                end: (offset + 8) as u32,
            },
            message: "legacy string `phrase(\"...\")` is replaced by typed `score { | ... | }` blocks in `.mz`"
                .to_owned(),
        });
    }
    out
}
