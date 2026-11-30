//! Canonical lossless CST formatter (`mz fmt`).
//!
//! Normalizes indentation and token spacing deterministically while preserving
//! 100% of line comments (`//`) and block comments (`/* ... */`).

use crate::cst::{SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken};
use crate::parser::parse;
use muz_types::Diagnostic;

#[derive(Clone)]
struct FlatTok<'a> {
    tok: &'a SyntaxToken,
    parent: SyntaxKind,
}

/// Formats `.mz` source code canonically. Returns `Err(diagnostics)` if syntax errors exist.
pub fn format_source(path: &str, src: &str) -> Result<String, Vec<Diagnostic>> {
    let parsed = parse(path, src);
    if !parsed.diagnostics.is_empty() {
        return Err(parsed.diagnostics);
    }
    Ok(format_cst(&parsed.cst))
}

/// Formats a parsed lossless CST into canonical `.mz` source text while preserving all comments.
pub fn format_cst(root: &SyntaxNode) -> String {
    let mut flat = Vec::new();
    flatten(root, root.kind, &mut flat);

    // Split flat tokens into logical lines separated by `Newline`.
    let mut lines: Vec<Vec<FlatTok<'_>>> = Vec::new();
    let mut current: Vec<FlatTok<'_>> = Vec::new();
    for item in flat {
        if item.tok.kind == SyntaxKind::Newline {
            lines.push(std::mem::take(&mut current));
        } else if item.tok.kind != SyntaxKind::Whitespace {
            current.push(item);
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }

    let mut out = String::new();
    let mut brace_depth: usize = 0;
    let mut blank_pending = false;
    let mut emitted_any = false;

    for line in &lines {
        if line.is_empty() {
            if emitted_any {
                blank_pending = true;
            }
            continue;
        }

        // Count leading closing braces on this line (excluding comments) to compute indent.
        let first_code = line.iter().find(|t| !t.tok.kind.is_comment());
        let starts_with_rbrace = first_code.is_some_and(|t| t.tok.kind == SyntaxKind::RBrace);
        let starts_with_arrow = first_code.is_some_and(|t| t.tok.kind == SyntaxKind::Arrow);

        if blank_pending && !starts_with_rbrace {
            out.push('\n');
        }
        blank_pending = false;

        let indent_level = if starts_with_rbrace {
            brace_depth.saturating_sub(1)
        } else if starts_with_arrow {
            brace_depth + 1
        } else {
            brace_depth
        };

        for _ in 0..(indent_level * 2) {
            out.push(' ');
        }

        let mut prev_code: Option<SyntaxKind> = None;
        let mut prev_prev_code: Option<SyntaxKind> = None;
        for (i, item) in line.iter().enumerate() {
            if i > 0 {
                let prev = &line[i - 1];
                if needs_space(prev, item, prev_prev_code) {
                    out.push(' ');
                }
            }
            out.push_str(&item.tok.text);
            if !item.tok.kind.is_comment() {
                prev_prev_code = prev_code;
                prev_code = Some(item.tok.kind);
            }
        }
        out.push('\n');
        emitted_any = true;

        // Update brace depth from all `{` / `}` (ignoring `#{` interpolations which close with `}` inside same node).
        for item in line {
            match item.tok.kind {
                SyntaxKind::LBrace => brace_depth += 1,
                SyntaxKind::RBrace if item.parent != SyntaxKind::Interpolation => {
                    brace_depth = brace_depth.saturating_sub(1);
                }
                _ => {}
            }
        }
    }

    out
}

fn flatten<'a>(node: &'a SyntaxNode, _parent: SyntaxKind, out: &mut Vec<FlatTok<'a>>) {
    for child in &node.children {
        match child {
            SyntaxElement::Token(tok) => out.push(FlatTok {
                tok,
                parent: node.kind,
            }),
            SyntaxElement::Node(sub) => flatten(sub, node.kind, out),
        }
    }
}

fn needs_space(prev: &FlatTok<'_>, curr: &FlatTok<'_>, before_prev: Option<SyntaxKind>) -> bool {
    let pk = prev.tok.kind;
    let ck = curr.tok.kind;

    // Comments
    if ck.is_comment() {
        return true;
    }
    if pk == SyntaxKind::BlockComment {
        return !matches!(
            ck,
            SyntaxKind::Comma | SyntaxKind::RParen | SyntaxKind::RBracket | SyntaxKind::Semi
        );
    }

    // Interpolation `#{expr}`
    if pk == SyntaxKind::HashLBrace {
        return false;
    }
    if ck == SyntaxKind::RBrace && curr.parent == SyntaxKind::Interpolation {
        return false;
    }

    // Duration always attaches directly to its preceding note/chord/rest (`r:q`, `e5:h.`, `[^1]:e.`)
    if ck == SyntaxKind::DurationLit {
        return false;
    }

    // Inside score notes/chords
    if matches!(
        curr.parent,
        SyntaxKind::ScoreNote | SyntaxKind::ScoreChord
    ) || matches!(
        prev.parent,
        SyntaxKind::ScoreNote | SyntaxKind::ScoreChord
    ) {
        if ck == SyntaxKind::DurationLit {
            return false;
        }
        if pk == SyntaxKind::TildeArrow
            || ck == SyntaxKind::TildeArrow
            || pk == SyntaxKind::Tilde
            || ck == SyntaxKind::Tilde
        {
            return false;
        }
        if pk == SyntaxKind::LBracket || ck == SyntaxKind::RBracket {
            return false;
        }
        if ck == SyntaxKind::At && curr.parent == prev.parent {
            return false;
        }
        if pk == SyntaxKind::At && matches!(prev.parent, SyntaxKind::ScoreNote | SyntaxKind::ScoreChord)
        {
            return false;
        }
        if ck == SyntaxKind::LParen
            && matches!(
                pk,
                SyntaxKind::DurationLit
                    | SyntaxKind::PitchLit
                    | SyntaxKind::DegreeLit
                    | SyntaxKind::RBracket
                    | SyntaxKind::Ident
            )
        {
            return false;
        }
        if ck == SyntaxKind::RParen {
            return false;
        }
        if pk == SyntaxKind::LParen && prev.parent == SyntaxKind::ScoreNote {
            return true;
        }
    }

    // Standard tight delimiters
    if matches!(
        ck,
        SyntaxKind::Comma
            | SyntaxKind::Semi
            | SyntaxKind::RParen
            | SyntaxKind::RBracket
            | SyntaxKind::Dot
            | SyntaxKind::Hash
    ) {
        return false;
    }
    if matches!(
        pk,
        SyntaxKind::LParen
            | SyntaxKind::LBracket
            | SyntaxKind::Dot
            | SyntaxKind::DotDotDot
            | SyntaxKind::Hash
            | SyntaxKind::Bang
    ) {
        return false;
    }

    // Function / constructor calls: `ident(`, `ramp(`, `Vocal(`, `fn(`
    if ck == SyntaxKind::LParen
        && matches!(
            pk,
            SyntaxKind::Ident
                | SyntaxKind::KwRamp
                | SyntaxKind::KwGate
                | SyntaxKind::KwCheck
                | SyntaxKind::KwMeter
                | SyntaxKind::KwTempo
                | SyntaxKind::KwDrums
                | SyntaxKind::KwScore
                | SyntaxKind::KwFn
        )
    {
        return false;
    }

    // Colons
    if ck == SyntaxKind::Colon {
        // Space before `:` in `patch foo(...) : Instrument` and `part foo in bar : Poly`
        return matches!(
            curr.parent,
            SyntaxKind::PatchDecl | SyntaxKind::PartDecl
        );
    }
    if pk == SyntaxKind::Colon {
        // Tight `intro:4` in `form`
        if prev.parent == SyntaxKind::FormDecl {
            return false;
        }
        return true;
    }

    // Slash: tight in `4/4` meter, spaced in `override chorus#2 / gtr_rhythm` and arithmetic
    if pk == SyntaxKind::Slash || ck == SyntaxKind::Slash {
        if prev.parent == SyntaxKind::MeterDecl || curr.parent == SyntaxKind::MeterDecl {
            return false;
        }
        if prev.parent == SyntaxKind::Block && matches!(pk, SyntaxKind::IntLit | SyntaxKind::Slash)
            && matches!(ck, SyntaxKind::IntLit | SyntaxKind::Slash)
        {
            return false;
        }
        return true;
    }

    // Range `..`: tight for `7..9`, `G3..F5`, spaced for `-10.5LUFS .. -8.5LUFS`
    if ck == SyntaxKind::DotDot {
        return pk == SyntaxKind::UnitLit;
    }
    if pk == SyntaxKind::DotDot {
        return ck == SyntaxKind::Minus || ck == SyntaxKind::UnitLit;
    }

    // Unary `+` / `-` vs binary `+` / `-`
    if matches!(pk, SyntaxKind::Minus | SyntaxKind::Plus) {
        let is_unary = matches!(
            before_prev,
            None | Some(
                SyntaxKind::LParen
                    | SyntaxKind::LBracket
                    | SyntaxKind::Comma
                    | SyntaxKind::Eq
                    | SyntaxKind::Colon
                    | SyntaxKind::At
                    | SyntaxKind::Arrow
                    | SyntaxKind::DotDot
                    | SyntaxKind::Lt
                    | SyntaxKind::LtEq
                    | SyntaxKind::Gt
                    | SyntaxKind::GtEq
                    | SyntaxKind::Plus
                    | SyntaxKind::Minus
                    | SyntaxKind::Star
                    | SyntaxKind::Slash
                    | SyntaxKind::KwOut
                    | SyntaxKind::KwReturn
            )
        );
        if is_unary {
            return false;
        }
    }

    // Default: separate adjacent tokens with a single space.
    true
}
