//! Modal lossless lexer and recursive-descent parser for `.mz` source files.
//!
//! Guarantees exact CST losslessness: `parse(path, src).cst.text() == src` for every input.

use crate::ast::*;
use crate::chord::{parse_chord_spec, parse_key_mode, parse_pitch_class, spelled_pitch_number};
use crate::cst::{SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken};
use muz_types::DiagCode;
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity, Meter, VocalMode};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct ParseOutput {
    pub cst: SyntaxNode,
    pub file: SourceFile,
    pub diagnostics: Vec<Diagnostic>,
    /// The uppercase pitch-shaped words (`F1`, `Bb3`) the file binds as names, and so
    /// reads as names everywhere in it; pass them to [`parse_expression`] to read an
    /// expression as the file would.
    pub pitch_names: std::collections::BTreeSet<String>,
}

/// Checks `.mz` extension and rejects legacy `.muz` v1 idioms (`phrase("...")`, `drum_grid("...")`).
pub fn check_extension_and_legacy_guard(path: &str, src: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    if path.ends_with(".muz") {
        out.push(Diagnostic {
            code: DiagCode::E0001,
            severity: DiagnosticSeverity::Error,
            file: path.to_owned(),
            span: ByteSpan { start: 0, end: 0 },
            message: "`mz` reads `.mz` source files; the earlier `.muz` format is not supported"
                .to_owned(),
        });
    }
    // Lexing the whole file again is a large share of a parse; skip it when neither name
    // occurs in the text at all.
    if !src.contains("phrase") && !src.contains("drum_grid") {
        return out;
    }
    // Work on the token stream so comments, string contents and user functions whose names
    // merely end in `phrase` are never flagged.
    let lexer = Parser::new(path, src);
    let mut toks: Vec<(SyntaxKind, &str, usize, usize)> = Vec::new();
    let mut pos = 0;
    loop {
        let start = lexer.peek_non_trivia_from(pos);
        let Some(tok) = lexer.scan_normal_at(start) else {
            break;
        };
        pos = tok.3;
        toks.push(tok);
    }
    // A file that defines its own `phrase` or `drum_grid` is calling that, not the v1 idiom.
    let defined_here = |name: &str| {
        toks.windows(2)
            .any(|w| matches!(w[0].0, SyntaxKind::KwFn | SyntaxKind::KwLet) && w[1].1 == name)
    };
    for (i, &(kind, text, start, _)) in toks.iter().enumerate() {
        let msg = match text {
            "phrase" => {
                "`phrase(\"...\")` is not supported in `.mz`; use a `score { | ... | }` block instead"
            }
            "drum_grid" => {
                "`drum_grid(\"...\")` is not supported in `.mz`; use a `drums { | ... | }` block instead"
            }
            _ => continue,
        };
        let after_dot = i > 0 && toks[i - 1].0 == SyntaxKind::Dot;
        let is_legacy_call = kind == SyntaxKind::Ident
            && !after_dot
            && toks.get(i + 1).is_some_and(|t| t.0 == SyntaxKind::LParen)
            && toks
                .get(i + 2)
                .is_some_and(|t| t.0 == SyntaxKind::StringLit)
            && !defined_here(text);
        if is_legacy_call {
            let string_start = toks[i + 2].2;
            out.push(Diagnostic {
                code: DiagCode::E0002,
                severity: DiagnosticSeverity::Error,
                file: path.to_owned(),
                span: ByteSpan {
                    start: start as u32,
                    end: (string_start + 1) as u32,
                },
                message: msg.to_owned(),
            });
        }
    }
    out
}

/// Parses a `.mz` source file into a lossless CST, typed AST, and diagnostics.
///
/// Lexing is binding-aware: an uppercase pitch-shaped word such as `F1` or
/// `Bb3` written in a binding position (`let F1 = ...`, a parameter, a part)
/// is a name, and every other `F1` in the file's expressions is that name too
/// (an unbound one still reads as the pitch, like a lowercase `f1`). Such a
/// file is parsed twice: once to find those names, once with them.
pub fn parse(path: &str, src: &str) -> ParseOutput {
    let mut diagnostics = check_extension_and_legacy_guard(path, src);
    let mut parser = Parser::new(path, src);
    let mut file = parser.parse_source_file();
    if !parser.pitch_shaped_bindings.is_empty() {
        let names = std::mem::take(&mut parser.pitch_shaped_bindings);
        parser = Parser::new(path, src);
        parser.name_words = names;
        file = parser.parse_source_file();
    }
    diagnostics.extend(std::mem::take(&mut parser.diagnostics));
    let pitch_names = std::mem::take(&mut parser.name_words);
    let cst = parser.finish_root();
    ParseOutput {
        cst,
        file,
        diagnostics,
        pitch_names,
    }
}

/// Parses `src` as exactly one expression, such as the `EXPR` of `mz eval FILE EXPR`.
///
/// `names` are the uppercase pitch-shaped words (`F1`, `Bb3`) bound as names where the
/// expression is evaluated: they lex as identifiers there, as in a file that binds them
/// (see [`parse`]); every other such word is a pitch. Diagnostic spans are offsets into
/// `src`.
pub fn parse_expression(
    path: &str,
    src: &str,
    names: &std::collections::BTreeSet<String>,
) -> Result<Expr, Vec<Diagnostic>> {
    let mut parser = Parser::new(path, src);
    parser.name_words = names.clone();
    let expr = parser.parse_expr();
    parser.consume_trivia();
    if let Some((_, text, start, end)) = parser.peek_normal().filter(|_| expr.is_some()) {
        parser.error(
            DiagCode::E0102,
            ByteSpan {
                start: start as u32,
                end: end as u32,
            },
            format!("unexpected `{text}` after the expression; expected one expression"),
        );
    }
    match expr {
        Some(expr) if parser.diagnostics.is_empty() => Ok(expr),
        _ if parser.diagnostics.is_empty() => Err(vec![Diagnostic {
            code: DiagCode::E0114,
            severity: DiagnosticSeverity::Error,
            file: path.to_owned(),
            span: ByteSpan {
                start: 0,
                end: src.len() as u32,
            },
            message: "expected one expression".to_owned(),
        }]),
        _ => Err(parser.diagnostics),
    }
}

struct NodeBuilder {
    kind: SyntaxKind,
    start: u32,
    children: Vec<SyntaxElement>,
}

struct Parser<'a> {
    file: &'a str,
    src: &'a str,
    pos: usize,
    stack: Vec<NodeBuilder>,
    diagnostics: Vec<Diagnostic>,
    /// True in statement context (top level, `{ }` blocks, part bodies), where a line break
    /// before an infix operator ends the expression. False inside `( )`, `[ ]`, record
    /// literals and `#{ }`, where line breaks are insignificant.
    nl_ends_expr: bool,
    /// Current expression nesting depth, bounded by `MAX_EXPR_DEPTH`.
    expr_depth: u32,
    /// Depth of the expression tree parsed most recently, counted from its root; the
    /// chain loops use it to bound the depth a long flat chain (`1 + 1 + ...`,
    /// `a.f().g()...`) gives the AST, which nesting alone does not.
    tree_depth: u32,
    /// Set once the nesting limit is hit: further diagnostics are suppressed until the
    /// top level resynchronises, so one runaway nest reports once.
    too_deep: bool,
    /// Set just before parsing a check rule's argument list, where prefix comparators are
    /// allowed; consumed by that list so nested calls do not inherit it.
    allow_prefix_cmp: bool,
    /// Diagnostics still allowed in the current `score` / `drums` block. Text that is not
    /// music (for example code swallowed by a stray `drums {`) would otherwise give one
    /// error per word.
    modal_errors_left: u32,
    /// An end-of-file error has been reported (see `eof_error_already_reported`).
    eof_reported: bool,
    /// Uppercase pitch-shaped words (`F1`, `Bb3`) this file binds as names; they lex as
    /// identifiers in normal mode. Score, drums and harmony text is not affected.
    name_words: std::collections::BTreeSet<String>,
    /// Uppercase pitch-shaped words met in a binding position during this pass.
    pitch_shaped_bindings: std::collections::BTreeSet<String>,
}

/// Maximum diagnostics reported from one `score` or `drums` block.
const MODAL_ERROR_LIMIT: u32 = 3;

/// Maximum expression nesting. Deeper input is a diagnostic instead of a stack overflow in
/// the parser or in the recursive passes that walk the AST.
const MAX_EXPR_DEPTH: u32 = 100;

/// Maximum depth of one expression's syntax tree. A flat chain of binary operators or
/// postfix calls builds a tree as deep as it is long, and every pass over the tree
/// (formatting, hashing, analysis, evaluation) recurses on it.
const MAX_TREE_DEPTH: u32 = 1_000;

impl<'a> Parser<'a> {
    fn new(file: &'a str, src: &'a str) -> Self {
        Self {
            file,
            src,
            pos: 0,
            stack: vec![NodeBuilder {
                kind: SyntaxKind::SourceFile,
                start: 0,
                children: Vec::new(),
            }],
            diagnostics: Vec::new(),
            nl_ends_expr: true,
            expr_depth: 0,
            tree_depth: 0,
            too_deep: false,
            allow_prefix_cmp: false,
            modal_errors_left: u32::MAX,
            eof_reported: false,
            name_words: Default::default(),
            pitch_shaped_bindings: Default::default(),
        }
    }

    /// Reports a diagnostic from inside a `score` / `drums` block, within that block's budget.
    fn modal_error(&mut self, code: DiagCode, span: ByteSpan, msg: impl Into<String>) {
        if self.modal_errors_left > 0 {
            self.modal_errors_left -= 1;
            self.error(code, span, msg);
        }
    }

    /// Runs `f` with line breaks significant (`true`) or insignificant (`false`).
    fn with_nl<T>(&mut self, significant: bool, f: impl FnOnce(&mut Self) -> T) -> T {
        let saved = std::mem::replace(&mut self.nl_ends_expr, significant);
        let out = f(self);
        self.nl_ends_expr = saved;
        out
    }

    /// Peeks the next token as a candidate infix operator. In statement context an operator
    /// at the start of a new line does not continue the previous expression (`.` and `->`
    /// continuation lines are handled by their own parsers and are unaffected).
    fn peek_infix_kind(&self) -> Option<SyntaxKind> {
        if self.nl_ends_expr && self.peek_is_newline_before_token() {
            return None;
        }
        self.peek_normal_kind()
    }

    fn eat_infix(&mut self, kind: SyntaxKind) -> bool {
        if self.peek_infix_kind() == Some(kind) {
            self.bump_normal();
            true
        } else {
            false
        }
    }

    fn finish_root(mut self) -> SyntaxNode {
        // Consume any trailing bytes as error tokens so losslessness always holds.
        if self.pos < self.src.len() {
            self.consume_trivia();
            if self.pos < self.src.len() {
                let start = self.pos;
                self.pos = self.src.len();
                self.push_token(SyntaxKind::ErrorToken, start, self.pos);
            }
        }
        while self.stack.len() > 1 {
            self.finish_node();
        }
        let root = self.stack.pop().unwrap();
        SyntaxNode::new(root.kind, root.start, self.pos as u32, root.children)
    }

    fn start_node(&mut self, kind: SyntaxKind) {
        self.stack.push(NodeBuilder {
            kind,
            start: self.pos as u32,
            children: Vec::new(),
        });
    }

    fn finish_node(&mut self) -> ByteSpan {
        let nb = self.stack.pop().expect("balanced CST node stack");
        let end = self.pos as u32;
        let span = ByteSpan {
            start: nb.start,
            end,
        };
        let node = SyntaxNode::new(nb.kind, nb.start, end, nb.children);
        self.stack
            .last_mut()
            .expect("root node exists")
            .children
            .push(SyntaxElement::Node(node));
        span
    }

    fn push_token(&mut self, kind: SyntaxKind, start: usize, end: usize) -> SyntaxToken {
        if kind == SyntaxKind::StringLit && !string_lit_terminated(&self.src[start..end]) {
            let text = &self.src[start..end];
            let msg = if text.starts_with("\"\"\"") {
                "unterminated multi-line string literal; close it with `\"\"\"`"
            } else if raw_string_hashes(text).is_some() {
                "unterminated raw string literal"
            } else {
                "unterminated string literal; close it with `\"` before the end of the line"
            };
            self.error(
                DiagCode::E0130,
                ByteSpan {
                    start: start as u32,
                    end: end as u32,
                },
                msg,
            );
        }
        let tok = SyntaxToken {
            kind,
            text: self.src[start..end].to_owned(),
            span: ByteSpan {
                start: start as u32,
                end: end as u32,
            },
        };
        self.stack
            .last_mut()
            .expect("root node exists")
            .children
            .push(SyntaxElement::Token(tok.clone()));
        tok
    }

    fn error(&mut self, code: DiagCode, span: ByteSpan, msg: impl Into<String>) {
        if self.too_deep {
            return;
        }
        // Enclosing constructs that fail at the same token report the same error again
        // (each unclosed `(` of `f(g(a b))` stops at `b`); the first report stands.
        if self
            .diagnostics
            .last()
            .is_some_and(|d| d.code == code && d.span == span)
        {
            return;
        }
        self.diagnostics.push(Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: self.file.to_owned(),
            span,
            message: msg.into(),
        });
    }

    fn remaining(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    /// Consumes whitespace, newlines, and `//` / `/* */` comments into the current CST node.
    fn consume_trivia(&mut self) {
        loop {
            let rem = self.remaining();
            if rem.is_empty() {
                break;
            }
            if rem.starts_with("\r\n") {
                let s = self.pos;
                self.pos += 2;
                self.push_token(SyntaxKind::Newline, s, self.pos);
            } else if rem.starts_with('\n') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::Newline, s, self.pos);
            } else if rem.starts_with([' ', '\t', '\r']) {
                let s = self.pos;
                while let Some(b) = self.src.as_bytes().get(self.pos) {
                    if matches!(b, b' ' | b'\t' | b'\r') {
                        if *b == b'\r' && self.src.as_bytes().get(self.pos + 1) == Some(&b'\n') {
                            break;
                        }
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.push_token(SyntaxKind::Whitespace, s, self.pos);
            } else if rem.starts_with("//") {
                let s = self.pos;
                while let Some(b) = self.src.as_bytes().get(self.pos) {
                    if *b == b'\n' || *b == b'\r' {
                        break;
                    }
                    self.pos += 1;
                }
                self.push_token(SyntaxKind::LineComment, s, self.pos);
            } else if rem.starts_with("/*") {
                self.lex_block_comment();
            } else {
                break;
            }
        }
    }

    /// Lexes a (nestable) `/* ... */` comment at the cursor, reporting E0100 at the opener
    /// when it runs to end of file.
    fn lex_block_comment(&mut self) {
        let s = self.pos;
        self.pos += 2;
        let mut depth = 1usize;
        while self.pos < self.src.len() && depth > 0 {
            if self.remaining().starts_with("/*") {
                depth += 1;
                self.pos += 2;
            } else if self.remaining().starts_with("*/") {
                depth -= 1;
                self.pos += 2;
            } else {
                self.pos += self.remaining().chars().next().unwrap().len_utf8();
            }
        }
        if depth > 0 {
            self.error(
                DiagCode::E0100,
                ByteSpan {
                    start: s as u32,
                    end: (s + 2) as u32,
                },
                "unterminated block comment `/*`; close it with `*/`",
            );
        }
        self.push_token(SyntaxKind::BlockComment, s, self.pos);
    }

    /// Consumes horizontal whitespace and comments, stopping before newlines.
    fn consume_inline_trivia(&mut self) {
        loop {
            let rem = self.remaining();
            if rem.is_empty() {
                break;
            }
            if rem.starts_with([' ', '\t']) {
                let s = self.pos;
                while let Some(b) = self.src.as_bytes().get(self.pos) {
                    if matches!(b, b' ' | b'\t') {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                self.push_token(SyntaxKind::Whitespace, s, self.pos);
            } else if rem.starts_with("//") {
                let s = self.pos;
                while let Some(b) = self.src.as_bytes().get(self.pos) {
                    if *b == b'\n' || *b == b'\r' {
                        break;
                    }
                    self.pos += 1;
                }
                self.push_token(SyntaxKind::LineComment, s, self.pos);
            } else if rem.starts_with("/*") {
                self.lex_block_comment();
            } else {
                break;
            }
        }
    }

    /// Peeks the next non-trivia byte offset without consuming trivia.
    fn peek_non_trivia_pos(&self) -> usize {
        let mut p = self.pos;
        let bytes = self.src.as_bytes();
        while p < bytes.len() {
            match bytes[p] {
                b' ' | b'\t' | b'\r' | b'\n' => p += 1,
                b'/' if bytes.get(p + 1) == Some(&b'/') => {
                    p += 2;
                    while p < bytes.len() && bytes[p] != b'\n' {
                        p += 1;
                    }
                }
                b'/' if bytes.get(p + 1) == Some(&b'*') => {
                    p += 2;
                    let mut depth = 1;
                    while p < bytes.len() && depth > 0 {
                        if bytes[p] == b'/' && bytes.get(p + 1) == Some(&b'*') {
                            depth += 1;
                            p += 2;
                        } else if bytes[p] == b'*' && bytes.get(p + 1) == Some(&b'/') {
                            depth -= 1;
                            p += 2;
                        } else {
                            p += 1;
                        }
                    }
                }
                _ => break,
            }
        }
        p
    }

    fn peek_normal(&self) -> Option<(SyntaxKind, &'a str, usize, usize)> {
        let start = self.peek_non_trivia_pos();
        self.scan_normal_at(start)
    }

    fn peek_normal_kind(&self) -> Option<SyntaxKind> {
        self.peek_normal().map(|(k, _, _, _)| k)
    }

    fn peek_is_newline_before_token(&self) -> bool {
        let target = self.peek_non_trivia_pos();
        self.src[self.pos..target].contains('\n')
    }

    fn scan_normal_at(&self, start: usize) -> Option<(SyntaxKind, &'a str, usize, usize)> {
        let rem = &self.src[start..];
        if rem.is_empty() {
            return None;
        }
        let bytes = rem.as_bytes();
        // Multi-char punctuation
        if rem.starts_with("...") {
            return Some((SyntaxKind::DotDotDot, "...", start, start + 3));
        }
        if rem.starts_with("->") {
            return Some((SyntaxKind::Arrow, "->", start, start + 2));
        }
        if rem.starts_with("=>") {
            return Some((SyntaxKind::FatArrow, "=>", start, start + 2));
        }
        if rem.starts_with("~>") {
            return Some((SyntaxKind::TildeArrow, "~>", start, start + 2));
        }
        if rem.starts_with("..") {
            return Some((SyntaxKind::DotDot, "..", start, start + 2));
        }
        if rem.starts_with("#{") {
            return Some((SyntaxKind::HashLBrace, "#{", start, start + 2));
        }
        if rem.starts_with("==") {
            return Some((SyntaxKind::EqEq, "==", start, start + 2));
        }
        if rem.starts_with("!=") {
            return Some((SyntaxKind::NotEq, "!=", start, start + 2));
        }
        if rem.starts_with("<=") {
            return Some((SyntaxKind::LtEq, "<=", start, start + 2));
        }
        if rem.starts_with(">=") {
            return Some((SyntaxKind::GtEq, ">=", start, start + 2));
        }
        if rem.starts_with("&&") {
            return Some((SyntaxKind::AmpAmp, "&&", start, start + 2));
        }
        if rem.starts_with("||") {
            return Some((SyntaxKind::PipePipe, "||", start, start + 2));
        }

        // Raw string literal: `r"..."`, `r#"..."#`, `r##"..."##`, etc.
        // May span lines; no escape sequences or dedent are processed.
        if bytes[0] == b'r' {
            let mut hashes = 0usize;
            while 1 + hashes < bytes.len() && bytes[1 + hashes] == b'#' {
                hashes += 1;
            }
            if bytes.get(1 + hashes) == Some(&b'"') {
                let mut i = 1 + hashes + 1;
                while i < bytes.len() {
                    if bytes[i] == b'"'
                        && i + 1 + hashes <= bytes.len()
                        && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
                return Some((SyntaxKind::StringLit, &rem[..i], start, start + i));
            }
        }

        // Triple-quoted multi-line string literal: `"""..."""`.
        // May span lines; supports standard escapes and dedents block literals.
        if rem.starts_with("\"\"\"") {
            let mut i = 3;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if i + 3 <= bytes.len() && &bytes[i..i + 3] == b"\"\"\"" {
                    // Allow up to 2 trailing literal quotes immediately before the closing `"""`.
                    let mut extra = 0usize;
                    while extra < 2 && i + 3 + extra < bytes.len() && bytes[i + 3 + extra] == b'"' {
                        extra += 1;
                    }
                    i += extra + 3;
                    break;
                } else {
                    i += 1;
                }
            }
            return Some((SyntaxKind::StringLit, &rem[..i], start, start + i));
        }

        // String literal. A string cannot span lines: an unterminated literal ends at the end
        // of its line (reported as E0130 when the token is pushed) so it cannot swallow the file.
        if bytes[0] == b'"' {
            let mut i = 1;
            while i < bytes.len() {
                if matches!(bytes[i], b'\n' | b'\r') {
                    break;
                }
                if bytes[i] == b'\\'
                    && i + 1 < bytes.len()
                    && !matches!(bytes[i + 1], b'\n' | b'\r')
                {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            return Some((SyntaxKind::StringLit, &rem[..i], start, start + i));
        }

        // Number (or rational `N/D<unit>` like `1/32beats`, `1/2beats`) + optional unit suffix
        if bytes[0].is_ascii_digit() {
            let mut i = 0;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            let mut is_float = false;
            if i < bytes.len()
                && bytes[i] == b'.'
                && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit())
            {
                is_float = true;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            // Scientific notation: `1e3`, `2.5E-4`, `1e3Hz`
            if matches!(bytes.get(i), Some(b'e' | b'E')) {
                let mut j = i + 1;
                if matches!(bytes.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if bytes.get(j).is_some_and(|b| b.is_ascii_digit()) {
                    while bytes.get(j).is_some_and(|b| b.is_ascii_digit()) {
                        j += 1;
                    }
                    is_float = true;
                    i = j;
                }
            }
            // Check rational literal with unit suffix: `1/32beats`, `3/4beats`, `1/2s`
            if !is_float
                && bytes.get(i) == Some(&b'/')
                && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit())
            {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'_') {
                    j += 1;
                }
                let rat_unit_len = scan_unit_suffix(&rem[j..]);
                if rat_unit_len > 0 {
                    let end = start + j + rat_unit_len;
                    return Some((SyntaxKind::UnitLit, &rem[..j + rat_unit_len], start, end));
                }
            }
            // Check unit suffix attached immediately to the number
            let unit_len = scan_unit_suffix(&rem[i..]);
            if unit_len > 0 {
                let end = start + i + unit_len;
                return Some((SyntaxKind::UnitLit, &rem[..i + unit_len], start, end));
            }
            let kind = if is_float {
                SyntaxKind::FloatLit
            } else {
                SyntaxKind::IntLit
            };
            return Some((kind, &rem[..i], start, start + i));
        }

        // Uppercase scientific pitch literal in normal mode (e.g. `G3`, `F5`, `F#4`, `Bb3`)
        if matches!(bytes[0], b'A'..=b'G')
            && let Some(len) = scan_uppercase_pitch_lit(rem)
            && !self.name_words.contains(&rem[..len])
        {
            return Some((SyntaxKind::PitchLit, &rem[..len], start, start + len));
        }

        // Identifier / keyword
        if is_ident_start(bytes[0]) {
            let mut i = 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let text = &rem[..i];
            let kind = keyword_kind(text).unwrap_or(SyntaxKind::Ident);
            return Some((kind, text, start, start + i));
        }

        // Single-char punctuation
        let kind = match bytes[0] {
            b'{' => SyntaxKind::LBrace,
            b'}' => SyntaxKind::RBrace,
            b'[' => SyntaxKind::LBracket,
            b']' => SyntaxKind::RBracket,
            b'(' => SyntaxKind::LParen,
            b')' => SyntaxKind::RParen,
            b'|' => SyntaxKind::Pipe,
            b',' => SyntaxKind::Comma,
            b':' => SyntaxKind::Colon,
            b';' => SyntaxKind::Semi,
            b'.' => SyntaxKind::Dot,
            b'=' => SyntaxKind::Eq,
            b'<' => SyntaxKind::Lt,
            b'>' => SyntaxKind::Gt,
            b'+' => SyntaxKind::Plus,
            b'-' => SyntaxKind::Minus,
            b'*' => SyntaxKind::Star,
            b'/' => SyntaxKind::Slash,
            b'%' => SyntaxKind::Percent,
            b'@' => SyntaxKind::At,
            b'#' => SyntaxKind::Hash,
            b'~' => SyntaxKind::Tilde,
            b'!' => SyntaxKind::Bang,
            _ => {
                let ch_len = rem.chars().next().unwrap().len_utf8();
                return Some((
                    SyntaxKind::ErrorToken,
                    &rem[..ch_len],
                    start,
                    start + ch_len,
                ));
            }
        };
        Some((kind, &rem[..1], start, start + 1))
    }

    fn bump_normal(&mut self) -> Option<SyntaxToken> {
        self.consume_trivia();
        let (kind, _, start, end) = self.scan_normal_at(self.pos)?;
        self.pos = end;
        Some(self.push_token(kind, start, end))
    }

    fn eat_normal(&mut self, expected: SyntaxKind) -> Option<SyntaxToken> {
        if self.peek_normal_kind() == Some(expected) {
            self.bump_normal()
        } else {
            None
        }
    }

    fn expect_normal(&mut self, expected: SyntaxKind, what: &str) -> Option<SyntaxToken> {
        if let Some(tok) = self.eat_normal(expected) {
            Some(tok)
        } else {
            if self.absorb_broken_string() || self.eof_error_already_reported() {
                return None;
            }
            let p = self.peek_non_trivia_pos() as u32;
            let (found, end) = match self.peek_normal() {
                Some((SyntaxKind::PitchLit, t, _, e)) => (format!("pitch literal `{t}`"), e),
                Some((_, t, _, e)) => (format!("`{t}`"), e),
                None => ("end of file".to_owned(), p as usize),
            };
            self.error(
                DiagCode::E0101,
                ByteSpan {
                    start: p,
                    end: end as u32,
                },
                format!("expected {what}, found {found}"),
            );
            None
        }
    }

    /// When the next token is an unterminated string, consumes it (reporting E0130 once)
    /// instead of piling an "expected ..., found `\"...`" error on top of it.
    fn absorb_broken_string(&mut self) -> bool {
        match self.peek_normal() {
            Some((SyntaxKind::StringLit, text, _, _)) if !string_lit_terminated(text) => {
                self.bump_normal();
                true
            }
            _ => false,
        }
    }

    /// At end of file only the innermost missing piece is reported; the enclosing
    /// constructs that are consequently unclosed add nothing new.
    fn eof_error_already_reported(&mut self) -> bool {
        if self.peek_normal().is_some() {
            return false;
        }
        std::mem::replace(&mut self.eof_reported, true)
    }

    /// Expects the closer matching `open`. When it is missing at end of file, or the parser
    /// has reached a line that starts a new top-level declaration, the diagnostic (E0131)
    /// cites the opener; otherwise it points at the unexpected token.
    fn expect_closer(&mut self, close: SyntaxKind, open: &SyntaxToken) -> Option<SyntaxToken> {
        if let Some(tok) = self.eat_normal(close) {
            return Some(tok);
        }
        self.report_unclosed(close, open);
        None
    }

    fn report_unclosed(&mut self, close: SyntaxKind, open: &SyntaxToken) {
        if self.absorb_broken_string() || self.eof_error_already_reported() {
            return;
        }
        let closer = match close {
            SyntaxKind::RBrace => "}",
            SyntaxKind::RParen => ")",
            SyntaxKind::RBracket => "]",
            SyntaxKind::Pipe => "|",
            _ => "closing delimiter",
        };
        let opener_line = self.line_of(open.span.start as usize);
        match self.peek_normal() {
            None => self.error(
                DiagCode::E0131,
                open.span,
                format!(
                    "unclosed `{}` from line {opener_line}: expected `{closer}` before end of file",
                    open.text
                ),
            ),
            Some((kind, text, start, end)) => {
                if self.starts_top_level_decl(kind, text, start) {
                    let line = self.line_of(start);
                    self.error(
                        DiagCode::E0131,
                        open.span,
                        format!(
                            "unclosed `{}` from line {opener_line}: expected `{closer}` before `{text}` on line {line}",
                            open.text
                        ),
                    );
                } else {
                    self.error(
                        DiagCode::E0101,
                        ByteSpan {
                            start: start as u32,
                            end: end as u32,
                        },
                        format!(
                            "expected `{closer}` to close `{}` from line {opener_line}, found `{text}`",
                            open.text
                        ),
                    );
                }
            }
        }
    }

    fn line_of(&self, offset: usize) -> usize {
        self.src.as_bytes()[..offset.min(self.src.len())]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    }

    /// True when only horizontal whitespace precedes `start` on its line.
    fn token_starts_line(&self, start: usize) -> bool {
        self.src.as_bytes()[..start]
            .iter()
            .rev()
            .take_while(|&&b| b != b'\n')
            .all(|&b| matches!(b, b' ' | b'\t' | b'\r'))
    }

    /// A token at the start of a line that can only continue an expression (`* 2`, `+ b`,
    /// `&& c`) is reported as E0141: a line break ends the expression on the line above, so
    /// the operator does not join it. Returns whether it reported.
    fn report_leading_operator(
        &mut self,
        kind: SyntaxKind,
        text: &str,
        start: usize,
        end: usize,
    ) -> bool {
        let continues = is_infix_only(kind) || matches!(kind, SyntaxKind::Plus | SyntaxKind::Minus);
        if !continues || !self.token_starts_line(start) {
            return false;
        }
        self.error(
            DiagCode::E0141,
            ByteSpan {
                start: start as u32,
                end: end as u32,
            },
            format!(
                "line break ends the previous expression before `{text}`; move `{text}` to the end of the previous line or wrap the expression in parentheses"
            ),
        );
        true
    }

    /// E0141 for a statement line that begins with `+` or `-` and so does not continue the
    /// expression on the line above.
    fn report_discarded_sign_line(&mut self, expr: &Expr) {
        let sign = &self.src[expr.span.start as usize..][..1];
        self.error(
            DiagCode::E0141,
            expr.span,
            format!(
                "line starting with `{sign}` is parsed as a separate statement and discarded; move `{sign}` to the end of the previous line or wrap the expression in parentheses"
            ),
        );
    }

    /// When the source just before `start` is a number with a `%` suffix (`10% 3`), a hint
    /// that `%` there was read as a percentage, not the remainder operator.
    fn percent_hint(&self, start: usize) -> &'static str {
        let before = self.src[..start].trim_end_matches([' ', '\t']);
        let digit_before_percent = before
            .strip_suffix('%')
            .and_then(|b| b.as_bytes().last())
            .is_some_and(|b| b.is_ascii_digit());
        if digit_before_percent {
            "; `%` directly after a number and before a space is a percentage, so for the remainder put a space before it (`a % b`)"
        } else {
            ""
        }
    }

    /// A pitch's MIDI number, reporting E0143 (and clamping) when the spelling lies outside
    /// MIDI 0..=127, for example `b#9` or `cb-1`.
    fn checked_midi(&mut self, number: i32, text: &str, span: ByteSpan) -> f64 {
        if !(0..=127).contains(&number) {
            let msg = format!(
                "pitch `{text}` is MIDI note {number}, outside the playable range `c-1` (0) to `g9` (127)"
            );
            // Outside `score` / `drums` blocks the budget is unlimited.
            self.modal_error(DiagCode::E0143, span, msg);
        }
        f64::from(number.clamp(0, 127))
    }

    /// True when the token at `start` is the first on its line and is a keyword that begins
    /// a top-level declaration.
    fn starts_top_level_decl(&self, kind: SyntaxKind, text: &str, start: usize) -> bool {
        is_top_level_decl_keyword(kind, text) && self.token_starts_line(start)
    }

    /// Inside a construct that should have been closed already: a declaration keyword in
    /// column 0, followed on the same line by a name or literal, means the opener was never
    /// closed. Block contents stop there so the declaration is parsed at top level.
    fn at_column0_decl(&self, in_statement_block: bool) -> bool {
        let Some((kind, text, start, end)) = self.peek_normal() else {
            return false;
        };
        let column0 = start == 0 || self.src.as_bytes()[start - 1] == b'\n';
        if !column0 || !is_top_level_decl_keyword(kind, text) {
            return false;
        }
        // `let` may start a statement in a `{ }` block even when unindented.
        if in_statement_block && kind == SyntaxKind::KwLet {
            return false;
        }
        let next = self.peek_non_trivia_from(end);
        if self.src[end..next].contains('\n') {
            return false;
        }
        match self.scan_normal_at(next) {
            Some((k, _, _, _)) => {
                k == SyntaxKind::Ident
                    || k.is_keyword()
                    || matches!(
                        k,
                        SyntaxKind::StringLit
                            | SyntaxKind::IntLit
                            | SyntaxKind::FloatLit
                            | SyntaxKind::UnitLit
                            | SyntaxKind::PitchLit
                    )
            }
            None => false,
        }
    }

    fn expect_ident_or_kw(&mut self, what: &str) -> Option<Ident> {
        self.consume_trivia();
        let (kind, _, start, end) = match self.scan_normal_at(self.pos) {
            Some(v) => v,
            None => {
                let p = self.pos as u32;
                self.error(
                    DiagCode::E0101,
                    ByteSpan { start: p, end: p },
                    format!("expected {what}, found end of file"),
                );
                return None;
            }
        };
        if kind == SyntaxKind::Ident || kind.is_keyword() {
            self.pos = end;
            let tok = self.push_token(kind, start, end);
            Some(Ident {
                name: tok.text,
                span: tok.span,
            })
        } else {
            self.error(
                DiagCode::E0101,
                ByteSpan {
                    start: start as u32,
                    end: end as u32,
                },
                if kind == SyntaxKind::PitchLit {
                    format!(
                        "expected {what}, found pitch literal `{}`",
                        &self.src[start..end]
                    )
                } else {
                    format!("expected {what}, found `{}`", &self.src[start..end])
                },
            );
            None
        }
    }

    /// Expects a name in a binding position (let, fn, parameter, part, track, bus, asset,
    /// patch, node, section, alias). Contextual keywords are accepted, and so is an
    /// identifier-shaped uppercase pitch word such as `F1` or `Bb3`: it is a name, and the
    /// file is reparsed so its uses are names too (see [`parse`]). Reserved keywords and
    /// pitch spellings that are not identifiers (`F#1`) get one diagnostic and are still
    /// consumed as the name so the declaration parses on without a cascade.
    fn expect_binding_name(&mut self, what: &str) -> Option<Ident> {
        self.consume_trivia();
        let Some((kind, text, start, end)) = self.scan_normal_at(self.pos) else {
            return self.expect_ident_or_kw(what);
        };
        let span = ByteSpan {
            start: start as u32,
            end: end as u32,
        };
        if kind == SyntaxKind::PitchLit && text.bytes().all(is_ident_continue) {
            self.pitch_shaped_bindings.insert(text.to_owned());
        } else if kind == SyntaxKind::PitchLit {
            self.error(
                DiagCode::E0132,
                span,
                format!(
                    "`{text}` is reserved as a pitch literal and cannot be used as a {what}; choose a name that does not read as a note, for example `{}`",
                    name_for_pitch_shaped(text)
                ),
            );
        } else if is_reserved_keyword(kind) {
            self.error(
                DiagCode::E0133,
                span,
                format!("`{text}` is a reserved word and cannot be used as a {what}"),
            );
        } else {
            return self.expect_ident_or_kw(what);
        }
        self.pos = end;
        let tok = self.push_token(SyntaxKind::Ident, start, end);
        Some(Ident {
            name: tok.text,
            span: tok.span,
        })
    }

    /// Expects a label: a field name, record key, named argument or rule name. Every keyword
    /// and pitch-shaped word such as `C1` is a valid label.
    fn expect_label(&mut self, what: &str) -> Option<Ident> {
        if self.peek_normal_kind() == Some(SyntaxKind::PitchLit) {
            let tok = self.bump_normal()?;
            return Some(Ident {
                name: tok.text,
                span: tok.span,
            });
        }
        self.expect_ident_or_kw(what)
    }

    fn expect_string_lit(&mut self) -> Option<(String, ByteSpan)> {
        let tok = self.expect_normal(SyntaxKind::StringLit, "string literal")?;
        Some((unquote_string(&tok.text), tok.span))
    }

    // ========================================================================
    // Top-level SourceFile
    // ========================================================================

    fn parse_source_file(&mut self) -> SourceFile {
        let mut items = Vec::new();
        loop {
            self.consume_trivia();
            if self.is_eof() {
                break;
            }
            let Some((kind, text, start, end)) = self.peek_normal() else {
                break;
            };
            let before = self.pos;
            let diags_before = self.diagnostics.len();
            let stack_depth = self.stack.len();
            let item = match kind {
                SyntaxKind::KwPiece => self.parse_piece_decl().map(Item::Piece),
                SyntaxKind::KwUse => self.parse_use_decl().map(Item::Use),
                SyntaxKind::KwPub => self.parse_pub_item(),
                SyntaxKind::KwAsset => self.parse_asset_decl(false).map(Item::Asset),
                SyntaxKind::KwLet => self.parse_let_decl(false).map(Item::Let),
                SyntaxKind::KwFn => self.parse_fn_decl(false).map(Item::Fn),
                SyntaxKind::KwPickup => self.parse_pickup_decl().map(Item::Pickup),
                SyntaxKind::Ident if text == "tail" => self.parse_tail_decl().map(Item::Tail),
                SyntaxKind::KwMeter => self.parse_meter_decl().map(Item::Meter),
                SyntaxKind::KwTempo => self.parse_tempo_decl().map(Item::Tempo),
                SyntaxKind::KwKey => self.parse_key_decl().map(Item::Key),
                SyntaxKind::KwForm => self.parse_form_decl().map(Item::Form),
                SyntaxKind::KwHarmony => self.parse_harmony_decl().map(Item::Harmony),
                SyntaxKind::KwPatch => self.parse_patch_decl(false).map(Item::Patch),
                SyntaxKind::KwPart => self.parse_part_decl(false).map(Item::Part),
                SyntaxKind::KwOverride => self.parse_override_decl().map(Item::Override),
                SyntaxKind::KwTrack => self.parse_track_decl(false).map(Item::Track),
                SyntaxKind::KwBus => self.parse_bus_decl(false).map(Item::Bus),
                SyntaxKind::KwAutomate => self.parse_automate_decl().map(Item::Automate),
                SyntaxKind::KwMute => self.parse_mute_decl().map(Item::Mute),
                SyntaxKind::KwCheck => self.parse_check_decl().map(Item::Check),
                SyntaxKind::KwGate => self.parse_legacy_gate_decl().map(Item::Check),
                SyntaxKind::Semi => {
                    self.bump_normal();
                    None
                }
                _ => {
                    if !items.is_empty() && self.report_leading_operator(kind, text, start, end) {
                        // Reported as a line that tried to continue the previous one.
                    } else if !items.is_empty() && !self.token_starts_line(start) {
                        let hint = self.percent_hint(start);
                        self.error(
                            DiagCode::E0102,
                            ByteSpan {
                                start: start as u32,
                                end: end as u32,
                            },
                            format!(
                                "unexpected token `{text}` after declaration on this line{hint}"
                            ),
                        );
                    } else {
                        let suggestion = nearest_decl_keyword(text)
                            .map(|k| format!("; did you mean `{k}`?"))
                            .unwrap_or_default();
                        self.error(
                            DiagCode::E0102,
                            ByteSpan {
                                start: start as u32,
                                end: end as u32,
                            },
                            format!("unexpected token `{text}` at top level{suggestion}"),
                        );
                    }
                    None
                }
            };
            // A failed declaration may have left CST nodes open; close them here so later
            // items are not nested under it.
            self.unwind_to(stack_depth);
            if let Some(it) = item {
                items.push(it);
            }
            let failed = self.diagnostics.len() > diags_before || self.too_deep;
            self.too_deep = false;
            if failed || self.pos == before {
                // Report once, then skip to the next declaration.
                self.sync_top_level(self.pos == before);
            }
        }
        SourceFile { items }
    }

    /// Error recovery at top level: skips tokens up to the next line that starts a
    /// declaration outside any brackets opened while skipping, or the next declaration
    /// keyword in column 0. With `force`, at least one token is consumed.
    fn sync_top_level(&mut self, force: bool) {
        let mut depth: i32 = 0;
        let mut first = true;
        while let Some((kind, text, start, _)) = self.peek_normal() {
            if !(first && force) && is_top_level_decl_keyword(kind, text) {
                let column0 = start == 0 || self.src.as_bytes()[start - 1] == b'\n';
                if column0 || (depth <= 0 && self.token_starts_line(start)) {
                    break;
                }
            }
            first = false;
            depth += bracket_delta(kind);
            self.bump_normal();
        }
    }

    /// Error recovery inside a statement list (blocks, part bodies): skips the rest of the
    /// broken statement, stopping at a line break or `;` outside brackets, before a `}` that
    /// closes the enclosing block, or before a column-0 declaration. With `force`, at least
    /// one token is consumed.
    fn sync_statement(&mut self, force: bool, stop_at_clause: bool) {
        let mut depth: i32 = 0;
        let mut first = true;
        while let Some((kind, _, _, _)) = self.peek_normal() {
            let forced = first && force && kind != SyntaxKind::RBrace;
            first = false;
            if !forced {
                if depth <= 0 {
                    if kind == SyntaxKind::RBrace {
                        break;
                    }
                    if kind == SyntaxKind::Semi {
                        self.bump_normal();
                        break;
                    }
                    if self.peek_is_newline_before_token() {
                        break;
                    }
                }
                if stop_at_clause && depth <= 0 && is_part_body_clause(kind) {
                    break;
                }
                if self.at_column0_decl(!stop_at_clause) {
                    break;
                }
            }
            depth = (depth + bracket_delta(kind)).max(0);
            self.bump_normal();
        }
    }

    fn parse_pub_item(&mut self) -> Option<Item> {
        self.consume_trivia();
        self.bump_normal(); // `pub`
        match self.peek_normal_kind() {
            Some(SyntaxKind::KwAsset) => self.parse_asset_decl(true).map(Item::Asset),
            Some(SyntaxKind::KwLet) => self.parse_let_decl(true).map(Item::Let),
            Some(SyntaxKind::KwFn) => self.parse_fn_decl(true).map(Item::Fn),
            Some(SyntaxKind::KwPatch) => self.parse_patch_decl(true).map(Item::Patch),
            Some(SyntaxKind::KwPart) => self.parse_part_decl(true).map(Item::Part),
            Some(SyntaxKind::KwTrack) => self.parse_track_decl(true).map(Item::Track),
            Some(SyntaxKind::KwBus) => self.parse_bus_decl(true).map(Item::Bus),
            _ => {
                let p = self.peek_non_trivia_pos() as u32;
                self.error(
                    DiagCode::E0101,
                    ByteSpan { start: p, end: p },
                    "expected `asset`, `let`, `fn`, `patch`, `part`, `track`, or `bus` after `pub`",
                );
                None
            }
        }
    }

    fn parse_piece_decl(&mut self) -> Option<PieceDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::PieceDecl);
        self.bump_normal(); // piece
        let name = self.expect_binding_name("piece name")?;
        let span = self.finish_node();
        Some(PieceDecl { name, span })
    }

    fn parse_use_decl(&mut self) -> Option<UseDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::UseDecl);
        self.bump_normal(); // use
        let (path, _) = self.expect_string_lit()?;
        let alias = if self.eat_normal(SyntaxKind::KwAs).is_some() {
            self.expect_binding_name("import alias")
        } else {
            None
        };
        let span = self.finish_node();
        Some(UseDecl { path, alias, span })
    }

    fn parse_asset_decl(&mut self, is_pub: bool) -> Option<AssetDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::AssetDecl);
        self.bump_normal(); // asset
        let name = self.expect_binding_name("asset name")?;
        self.expect_normal(SyntaxKind::Eq, "`=`")?;
        let (path, _) = self.expect_string_lit()?;
        let span = self.finish_node();
        Some(AssetDecl {
            is_pub,
            name,
            path,
            span,
        })
    }

    fn parse_let_decl(&mut self, is_pub: bool) -> Option<LetDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::LetDecl);
        self.bump_normal(); // let
        let name = self.expect_binding_name("binding name")?;
        let ty = if self.eat_normal(SyntaxKind::Colon).is_some() {
            self.parse_type_ref()
        } else {
            None
        };
        self.expect_normal(SyntaxKind::Eq, "`=`")?;
        let value = self.parse_expr()?;
        self.eat_normal(SyntaxKind::Semi);
        let span = self.finish_node();
        Some(LetDecl {
            is_pub,
            name,
            ty,
            value,
            span,
        })
    }

    fn parse_type_ref(&mut self) -> Option<TypeRef> {
        let ident = self.expect_ident_or_kw("type name")?;
        Some(TypeRef {
            name: ident.name,
            span: ident.span,
        })
    }

    fn parse_param_list(&mut self) -> Vec<ParamDecl> {
        self.with_nl(false, Self::parse_param_list_inner)
    }

    fn parse_param_list_inner(&mut self) -> Vec<ParamDecl> {
        let mut params = Vec::new();
        self.consume_trivia();
        self.start_node(SyntaxKind::ParamList);
        let Some(open) = self.expect_normal(SyntaxKind::LParen, "`(`") else {
            self.finish_node();
            return params;
        };
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RParen) || self.peek_normal().is_none() {
                break;
            }
            self.consume_trivia();
            self.start_node(SyntaxKind::Param);
            let Some(name) = self.expect_binding_name("parameter name") else {
                self.finish_node();
                break;
            };
            let ty = if self.eat_normal(SyntaxKind::Colon).is_some() {
                self.parse_type_ref()
            } else {
                None
            };
            let default = if self.eat_normal(SyntaxKind::Eq).is_some() {
                self.parse_expr()
            } else {
                None
            };
            let span = self.finish_node();
            params.push(ParamDecl {
                name,
                ty,
                default,
                span,
            });
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        self.expect_closer(SyntaxKind::RParen, &open);
        self.finish_node();
        params
    }

    fn parse_fn_decl(&mut self, is_pub: bool) -> Option<FnDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::FnDecl);
        self.bump_normal(); // fn
        let name = self.expect_binding_name("function name")?;
        let params = self.parse_param_list();
        let return_ty = if self.eat_normal(SyntaxKind::Colon).is_some()
            || self.eat_normal(SyntaxKind::Arrow).is_some()
        {
            self.parse_type_ref()
        } else {
            None
        };
        let mut body = Vec::new();
        let mut tail = None;
        if self.eat_normal(SyntaxKind::Eq).is_some() {
            tail = self.parse_expr().map(Box::new);
        } else if self.peek_normal_kind() == Some(SyntaxKind::LBrace)
            && self.looks_like_record_literal()
            && !self.brace_is_empty()
        {
            // `fn f() { a: 1 }` returns the record, the same as `fn f() = { a: 1 }`.
            tail = self.parse_record_expr().map(Box::new);
        } else if let Some(open) = self.expect_normal(SyntaxKind::LBrace, "`{`") {
            let (stmts, t) = self.parse_block_contents();
            body = stmts;
            tail = t;
            self.expect_closer(SyntaxKind::RBrace, &open);
        }
        let span = self.finish_node();
        Some(FnDecl {
            is_pub,
            name,
            params,
            return_ty,
            body,
            tail,
            span,
        })
    }

    fn parse_block_contents(&mut self) -> (Vec<Stmt>, Option<Box<Expr>>) {
        self.with_nl(true, Self::parse_block_contents_inner)
    }

    fn parse_block_contents_inner(&mut self) -> (Vec<Stmt>, Option<Box<Expr>>) {
        let mut stmts = Vec::new();
        let mut tail: Option<Box<Expr>> = None;
        let mut quiet = false;
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBrace) || self.peek_normal().is_none() {
                break;
            }
            // A declaration in column 0 means this block's `}` is missing; stop so the
            // caller reports the unclosed opener and the declaration parses at top level.
            if self.at_column0_decl(true) {
                break;
            }
            let before = self.pos;
            let diags_before = self.diagnostics.len();
            let stack_depth = self.stack.len();
            match self.peek_normal_kind() {
                Some(SyntaxKind::KwLet) => {
                    if let Some(ld) = self.parse_let_decl(false) {
                        stmts.push(Stmt::Let(ld));
                    }
                }
                Some(SyntaxKind::KwNode) => {
                    if let Some(ns) = self.parse_node_stmt() {
                        stmts.push(Stmt::Node(ns));
                    }
                }
                Some(SyntaxKind::KwOut) => {
                    // Disambiguate `out <expr>` statement vs `out` identifier as tail expression / call arg.
                    let is_out_stmt = if let Some((_, _, _, after_out)) = self.peek_normal() {
                        let next_pos = self.peek_non_trivia_from(after_out);
                        let same_line = !self.src[after_out..next_pos].contains('\n');
                        if !same_line {
                            false
                        } else if let Some((nk, _, _, _)) = self.scan_normal_at(next_pos) {
                            !matches!(
                                nk,
                                SyntaxKind::RBrace
                                    | SyntaxKind::Semi
                                    | SyntaxKind::Comma
                                    | SyntaxKind::RParen
                                    | SyntaxKind::RBracket
                                    | SyntaxKind::Dot
                                    | SyntaxKind::Plus
                                    | SyntaxKind::Minus
                                    | SyntaxKind::Star
                                    | SyntaxKind::Slash
                                    | SyntaxKind::Percent
                                    | SyntaxKind::EqEq
                                    | SyntaxKind::NotEq
                                    | SyntaxKind::Lt
                                    | SyntaxKind::LtEq
                                    | SyntaxKind::Gt
                                    | SyntaxKind::GtEq
                                    | SyntaxKind::AmpAmp
                                    | SyntaxKind::PipePipe
                                    | SyntaxKind::Arrow
                                    | SyntaxKind::At
                            )
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if is_out_stmt {
                        self.consume_trivia();
                        self.start_node(SyntaxKind::OutStmt);
                        self.bump_normal();
                        if let Some(expr) = self.parse_expr() {
                            self.eat_normal(SyntaxKind::Semi);
                            let span = self.finish_node();
                            stmts.push(Stmt::Out(expr, span));
                        } else {
                            self.finish_node();
                        }
                    } else if let Some(expr) = self.parse_expr() {
                        let has_semi = self.eat_normal(SyntaxKind::Semi).is_some();
                        if !has_semi && self.peek_normal_kind() == Some(SyntaxKind::RBrace) {
                            tail = Some(Box::new(expr));
                        } else {
                            stmts.push(Stmt::Expr(expr));
                        }
                    }
                }
                Some(SyntaxKind::KwReturn) => {
                    let tok = self.bump_normal().unwrap();
                    let val = if self.peek_normal_kind() == Some(SyntaxKind::Semi)
                        || self.peek_normal_kind() == Some(SyntaxKind::RBrace)
                    {
                        None
                    } else {
                        self.parse_expr()
                    };
                    self.eat_normal(SyntaxKind::Semi);
                    stmts.push(Stmt::Return(val, tok.span));
                }
                Some(kind)
                    if is_infix_only(kind)
                        && !stmts.is_empty()
                        && self.peek_normal().is_some_and(|(k, t, s, e)| {
                            self.report_leading_operator(k, t, s, e)
                        }) => {}
                _ => {
                    if let Some(expr) = self.parse_expr() {
                        let has_semi = self.eat_normal(SyntaxKind::Semi).is_some();
                        if !has_semi && self.peek_normal_kind() == Some(SyntaxKind::RBrace) {
                            // A closing `+ b` line after other statements is the tail on its
                            // own, not a continuation of the line above; unary plus there is
                            // never wanted, so it is the same mistake as a discarded line.
                            if !stmts.is_empty()
                                && self.src.as_bytes()[expr.span.start as usize] == b'+'
                                && self.token_starts_line(expr.span.start as usize)
                            {
                                self.report_discarded_sign_line(&expr);
                            }
                            tail = Some(Box::new(expr));
                        } else {
                            // A line break ends a statement, so `let x = a` followed by a
                            // line `- b` is two statements and the second value is dropped.
                            // That is almost always a continuation written the wrong way.
                            // The sign may sit under a binary operator (`+ b * 0.25`), so
                            // look at the statement's first character, not its top node.
                            if matches!(self.src.as_bytes()[expr.span.start as usize], b'+' | b'-')
                            {
                                self.report_discarded_sign_line(&expr);
                            }
                            stmts.push(Stmt::Expr(expr));
                        }
                    }
                }
            }
            self.unwind_to(stack_depth);
            let failed = self.diagnostics.len() > diags_before;
            if failed || self.pos == before {
                if let Some((_, text, start, end)) = self.peek_normal().filter(|_| !failed) {
                    self.error(
                        DiagCode::E0114,
                        ByteSpan {
                            start: start as u32,
                            end: end as u32,
                        },
                        format!("expected a statement or expression, found `{text}`"),
                    );
                }
                // After one failure, stay quiet until a statement parses cleanly to the end
                // of its line: text that is not code (say, a table swallowed by a stray
                // brace) otherwise reports once per line.
                if quiet {
                    self.diagnostics.truncate(diags_before);
                }
                quiet = true;
                self.sync_statement(self.pos == before, false);
            } else if self.peek_is_newline_before_token()
                || matches!(self.peek_normal_kind(), Some(SyntaxKind::RBrace) | None)
                || self.src[..self.pos].ends_with(';')
            {
                quiet = false;
            } else if let Some((_, text, start, end)) = self.peek_normal() {
                // Two statements on one line with nothing between them (`{ a b }`, or
                // `{ 16% n }` where `16%` is a percentage) would silently drop the first.
                if !quiet {
                    let hint = self.percent_hint(start);
                    self.error(
                        DiagCode::E0142,
                        ByteSpan {
                            start: start as u32,
                            end: end as u32,
                        },
                        format!(
                            "expected a line break or `;` before `{text}`; the statement before it ends here{hint}"
                        ),
                    );
                }
                quiet = true;
                self.sync_statement(false, false);
            }
        }
        (stmts, tail)
    }

    fn parse_section_ref(&mut self) -> Option<SectionRef> {
        // `A#2` lexes as a pitch literal; in section position it is occurrence 2 of `A`.
        self.consume_trivia();
        if let Some((SyntaxKind::PitchLit, text, start, end)) = self.scan_normal_at(self.pos)
            && text.len() == 3
            && text.as_bytes()[1] == b'#'
        {
            self.pos = end;
            let name_tok = self.push_token(SyntaxKind::Ident, start, start + 1);
            self.push_token(SyntaxKind::Hash, start + 1, start + 2);
            let num_tok = self.push_token(SyntaxKind::IntLit, start + 2, end);
            let occurrence = self.parse_count(&num_tok, "section occurrence");
            return Some(SectionRef {
                name: name_tok.text,
                occurrence,
                span: ByteSpan {
                    start: start as u32,
                    end: end as u32,
                },
            });
        }
        let name = self.expect_binding_name("section name")?;
        let mut end = name.span.end;
        let occurrence = if self.eat_normal(SyntaxKind::Hash).is_some() {
            let num_tok = self.expect_normal(SyntaxKind::IntLit, "section occurrence number")?;
            end = num_tok.span.end;
            self.parse_count(&num_tok, "section occurrence")
        } else {
            None
        };
        Some(SectionRef {
            name: name.name,
            occurrence,
            span: ByteSpan {
                start: name.span.start,
                end,
            },
        })
    }

    /// Parses a positive count (repeat, bar count, bar number, occurrence). Zero and values
    /// that do not fit are E0138 rather than a silent default.
    fn parse_count(&mut self, tok: &SyntaxToken, what: &str) -> Option<u32> {
        match tok.text.replace('_', "").parse::<u32>() {
            Ok(0) => {
                self.error(
                    DiagCode::E0138,
                    tok.span,
                    format!("{what} must be at least 1, found `0`"),
                );
                None
            }
            Ok(n) => Some(n),
            Err(_) => {
                self.error(
                    DiagCode::E0138,
                    tok.span,
                    format!("{what} `{}` is out of range", tok.text),
                );
                None
            }
        }
    }

    fn parse_meter_value(&mut self) -> Option<Meter> {
        let num_tok = self.expect_normal(SyntaxKind::IntLit, "meter numerator")?;
        self.expect_normal(SyntaxKind::Slash, "`/`")?;
        let den_tok = self.expect_normal(SyntaxKind::IntLit, "meter denominator")?;
        let beats = match num_tok.text.parse::<u8>() {
            Ok(b) if b > 0 => b,
            _ => {
                self.error(
                    DiagCode::E0138,
                    num_tok.span,
                    format!(
                        "meter numerator `{}` must be between 1 and 255",
                        num_tok.text
                    ),
                );
                4
            }
        };
        let unit = match den_tok.text.parse::<u8>() {
            Ok(u) if u > 0 && u.is_power_of_two() => u,
            _ => {
                self.error(
                    DiagCode::E0103,
                    den_tok.span,
                    format!(
                        "meter denominator `{}` must be a positive power of two",
                        den_tok.text
                    ),
                );
                4
            }
        };
        Some(Meter { beats, unit })
    }

    fn parse_pickup_decl(&mut self) -> Option<PickupDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::PickupDecl);
        self.bump_normal(); // pickup
        let duration = self.parse_expr()?;
        self.eat_normal(SyntaxKind::Semi);
        let span = self.finish_node();
        Some(PickupDecl { duration, span })
    }

    fn parse_tail_decl(&mut self) -> Option<TailDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::TailDecl);
        self.bump_normal(); // tail
        let duration = self.parse_expr()?;
        self.eat_normal(SyntaxKind::Semi);
        let span = self.finish_node();
        Some(TailDecl { duration, span })
    }

    fn parse_meter_decl(&mut self) -> Option<MeterDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::MeterDecl);
        self.bump_normal(); // meter
        let default = self.parse_meter_value()?;
        let mut overrides = Vec::new();
        while self.eat_normal(SyntaxKind::Comma).is_some() {
            let sec = self.parse_section_ref()?;
            let mut at_bar = None;
            let mut at_offset = None;
            if self.peek_normal_kind() == Some(SyntaxKind::LBracket) {
                self.bump_normal(); // [
                // Allow `[bar 5]` or `[bars 5]` or `[5]`
                if let Some((_, txt, _, _)) = self.peek_normal()
                    && (txt == "bar" || txt == "bars")
                {
                    self.bump_normal();
                }
                if let Some(tok) = self.expect_normal(SyntaxKind::IntLit, "bar number") {
                    at_bar = self.parse_count(&tok, "bar number");
                }
                if let Some(dots) = self.eat_normal(SyntaxKind::DotDot) {
                    let end_tok = self.expect_normal(SyntaxKind::IntLit, "end bar number");
                    let end = end_tok.map_or(dots.span.end, |t| t.span.end);
                    self.error(
                        DiagCode::E0139,
                        ByteSpan {
                            start: dots.span.start,
                            end,
                        },
                        "bar ranges are not supported in meter overrides; write `[bar N]` for the starting bar",
                    );
                }
                self.expect_normal(SyntaxKind::RBracket, "`]`");
            } else if self.eat_normal(SyntaxKind::At).is_some() {
                at_offset = self.parse_additive_expr();
            }
            self.expect_normal(SyntaxKind::Colon, "`:`")?;
            let meter = self.parse_meter_value()?;
            let span = ByteSpan {
                start: sec.span.start,
                end: self.pos as u32,
            };
            overrides.push(MeterOverride {
                section: sec,
                at_bar,
                at_offset,
                meter,
                span,
            });
        }
        let span = self.finish_node();
        Some(MeterDecl {
            default,
            overrides,
            span,
        })
    }

    fn parse_bpm_value(&mut self) -> Option<f64> {
        let tok = self.bump_normal()?;
        match tok.kind {
            SyntaxKind::UnitLit => {
                let (val, unit) = parse_number_with_unit(&tok.text);
                if unit != UnitSuffix::Bpm {
                    self.error(
                        DiagCode::E0104,
                        tok.span,
                        format!("expected `bpm` tempo literal, found `{}`", tok.text),
                    );
                }
                Some(val)
            }
            SyntaxKind::IntLit | SyntaxKind::FloatLit => {
                let val = tok.text.replace('_', "").parse::<f64>().unwrap_or(120.0);
                Some(val)
            }
            _ => {
                self.error(
                    DiagCode::E0104,
                    tok.span,
                    format!(
                        "expected tempo literal (e.g. `124bpm`), found `{}`",
                        tok.text
                    ),
                );
                None
            }
        }
    }

    fn parse_tempo_ramp_curve(&mut self) -> Option<TempoRampCurve> {
        let (kind, text, start, end) = self.peek_normal()?;
        let span = ByteSpan {
            start: start as u32,
            end: end as u32,
        };
        let mut raw = if kind == SyntaxKind::StringLit {
            self.bump_normal();
            unquote_string(text)
        } else if kind == SyntaxKind::Ident || kind.is_keyword() {
            let mut s = text.to_owned();
            self.bump_normal();
            // Allow hyphenated spellings like `ease-in`, `ease-out`, `ease-in-out`.
            while self.eat_normal(SyntaxKind::Minus).is_some() {
                if let Some((k2, t2, _, _)) = self.peek_normal()
                    && (k2 == SyntaxKind::Ident || k2.is_keyword())
                {
                    s.push('_');
                    s.push_str(t2);
                    self.bump_normal();
                } else {
                    break;
                }
            }
            s
        } else {
            self.error(
                DiagCode::E0104,
                span,
                format!(
                    "expected tempo ramp curve law (`linear`, `exp`, `ease_in`, `ease_out`, `ease_in_out`, `log`), found `{text}`"
                ),
            );
            return None;
        };
        raw.make_ascii_lowercase();
        match raw.as_str() {
            "linear" | "lin" => Some(TempoRampCurve::Linear),
            "exp" | "exponential" => Some(TempoRampCurve::Exp),
            "ease_in" | "easein" | "in" => Some(TempoRampCurve::EaseIn),
            "ease_out" | "easeout" | "out" => Some(TempoRampCurve::EaseOut),
            "ease_in_out" | "easeinout" | "smooth" | "ease" => Some(TempoRampCurve::EaseInOut),
            "log" | "logarithmic" => Some(TempoRampCurve::Log),
            other => {
                self.error(
                    DiagCode::E0104,
                    span,
                    format!(
                        "unknown tempo ramp curve `{other}`; expected `linear`, `exp`, `ease_in`, `ease_out`, `ease_in_out`, or `log`"
                    ),
                );
                None
            }
        }
    }

    fn parse_tempo_spec(&mut self) -> Option<TempoSpec> {
        if self.eat_normal(SyntaxKind::KwRamp).is_some() {
            self.expect_normal(SyntaxKind::LParen, "`(`")?;
            let start_bpm = self.parse_bpm_value()?;
            self.expect_normal(SyntaxKind::Arrow, "`->`")?;
            let end_bpm = self.parse_bpm_value()?;
            let curve = if self.eat_normal(SyntaxKind::Comma).is_some() {
                // Support optional `curve = <law>` or positional `<law>`.
                if self
                    .peek_normal()
                    .is_some_and(|(k, t, _, _)| k == SyntaxKind::Ident && t == "curve")
                {
                    self.bump_normal();
                    self.expect_normal(SyntaxKind::Eq, "`=`")?;
                }
                self.parse_tempo_ramp_curve()?
            } else {
                TempoRampCurve::Linear
            };
            self.expect_normal(SyntaxKind::RParen, "`)`")?;
            Some(TempoSpec::Ramp {
                start_bpm,
                end_bpm,
                curve,
            })
        } else if matches!(
            self.peek_normal_kind(),
            Some(SyntaxKind::UnitLit | SyntaxKind::IntLit | SyntaxKind::FloatLit)
        ) {
            let bpm = self.parse_bpm_value()?;
            Some(TempoSpec::Constant(bpm))
        } else {
            let expr = self.parse_expr()?;
            Some(TempoSpec::Curve(expr))
        }
    }

    fn parse_tempo_decl(&mut self) -> Option<TempoDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::TempoDecl);
        self.bump_normal(); // tempo
        let default = self.parse_tempo_spec()?;
        let mut overrides = Vec::new();
        while self.eat_normal(SyntaxKind::Comma).is_some() {
            let sec = self.parse_section_ref()?;
            self.expect_normal(SyntaxKind::Colon, "`:`")?;
            let tempo = self.parse_tempo_spec()?;
            let span = ByteSpan {
                start: sec.span.start,
                end: self.pos as u32,
            };
            overrides.push(TempoOverride {
                section: sec,
                tempo,
                span,
            });
        }
        let span = self.finish_node();
        Some(TempoDecl {
            default,
            overrides,
            span,
        })
    }

    fn parse_key_decl(&mut self) -> Option<KeyDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::KeyDecl);
        self.bump_normal(); // key
        // `<root> <mode>`, as the piece's key or one section's.
        let key_spec = |p: &mut Self| -> Option<(muz_types::PitchClass, muz_types::KeyMode)> {
            p.consume_trivia();
            // Scan pitch class root including optional `#` or `b`
            let root_start = p.pos;
            let rem = p.remaining();
            let Some((root, consumed)) = parse_pitch_class(rem) else {
                let at = p.pos as u32;
                p.error(
                    DiagCode::E0105,
                    ByteSpan { start: at, end: at },
                    "expected key root pitch class (e.g. `E`, `F#`, `Bb`)",
                );
                return None;
            };
            p.pos += consumed;
            p.push_token(SyntaxKind::Ident, root_start, p.pos);

            let mode_ident = p.expect_ident_or_kw("key mode (e.g. `major`, `minor`, `dorian`)")?;
            let mode = match parse_key_mode(&mode_ident.name) {
                Some(m) => m,
                None => {
                    p.error(
                        DiagCode::E0105,
                        mode_ident.span,
                        format!("unknown key mode `{}`; expected `major`, `minor`, `dorian`, `phrygian`, `lydian`, `mixolydian`, or `locrian`", mode_ident.name),
                    );
                    muz_types::KeyMode::Major
                }
            };
            Some((root, mode))
        };
        let Some((root, mode)) = key_spec(self) else {
            self.finish_node();
            return None;
        };
        // `key E minor, bridge: G major`: per-section keys, like meter and tempo.
        let mut overrides = Vec::new();
        while self.eat_normal(SyntaxKind::Comma).is_some() {
            let Some(section) = self.parse_section_ref() else {
                break;
            };
            if self.expect_normal(SyntaxKind::Colon, "`:`").is_none() {
                break;
            }
            let Some((root, mode)) = key_spec(self) else {
                break;
            };
            let span = ByteSpan {
                start: section.span.start,
                end: self.pos as u32,
            };
            overrides.push(KeyOverride {
                section,
                root,
                mode,
                span,
            });
        }
        let span = self.finish_node();
        Some(KeyDecl {
            root,
            mode,
            overrides,
            span,
        })
    }

    fn parse_form_decl(&mut self) -> Option<FormDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::FormDecl);
        self.bump_normal(); // form
        let mut entries = Vec::new();
        loop {
            // Stop at newline unless followed by `ident : int` or comma
            let has_comma = self.eat_normal(SyntaxKind::Comma).is_some();
            if !has_comma && !entries.is_empty() && self.peek_is_newline_before_token() {
                break;
            }
            // Check lookahead for `<ident> : <int>`
            let Some((kind, _, _, after_name)) = self.peek_normal() else {
                break;
            };
            if kind != SyntaxKind::Ident && kind != SyntaxKind::PitchLit && !kind.is_keyword() {
                break;
            }
            // Peek after the identifier to verify `:` follows
            let mut look = after_name;
            let bytes = self.src.as_bytes();
            while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            if bytes.get(look) != Some(&b':') {
                if entries.is_empty() {
                    self.error(
                        DiagCode::E0101,
                        ByteSpan {
                            start: look as u32,
                            end: look as u32,
                        },
                        "expected `:` and bar count in `form` declaration",
                    );
                }
                break;
            }
            let section = self.expect_binding_name("section name")?;
            self.expect_normal(SyntaxKind::Colon, "`:`")?;
            let bars_tok = self.expect_normal(SyntaxKind::IntLit, "bar count")?;
            // On an invalid count (already reported) keep the section so later references to
            // it do not cascade into unknown-section errors.
            let bars = self.parse_count(&bars_tok, "bar count").unwrap_or(1);
            let span = ByteSpan {
                start: section.span.start,
                end: bars_tok.span.end,
            };
            entries.push(FormEntry {
                section,
                bars,
                span,
            });
        }
        let span = self.finish_node();
        Some(FormDecl { entries, span })
    }

    // ========================================================================
    // Modal Harmony Parser: `harmony verse = | Em7 | Cmaj7 | G | D/F# | * 2`
    // ========================================================================

    fn parse_harmony_decl(&mut self) -> Option<HarmonyDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::HarmonyDecl);
        self.bump_normal(); // harmony
        let section = self.parse_section_ref()?;
        self.eat_normal(SyntaxKind::Eq);
        let (bars, repeat) = self.parse_harmony_bars()?;
        let span = self.finish_node();
        Some(HarmonyDecl {
            section,
            bars,
            repeat,
            span,
        })
    }

    fn parse_harmony_bars(&mut self) -> Option<(Vec<HarmonyBar>, u32)> {
        let open = self.eat_normal(SyntaxKind::LBrace);
        let braced = open.is_some();
        self.expect_normal(SyntaxKind::Pipe, "`|` to begin harmony bars")?;
        let mut bars = Vec::new();
        loop {
            self.consume_inline_trivia();
            if braced {
                self.consume_trivia();
            }
            // Check end of bar sequence
            if self.is_eof() {
                break;
            }
            if braced
                && (self.peek_normal_kind() == Some(SyntaxKind::RBrace)
                    || self.at_column0_decl(false))
            {
                break;
            }
            if !braced && self.peek_is_newline_before_token() {
                break;
            }
            if self.peek_normal_kind() == Some(SyntaxKind::Star) {
                break;
            }
            let bar_start = self.pos as u32;
            let mut atoms = Vec::new();
            loop {
                self.consume_inline_trivia();
                if braced && self.peek_normal_kind() == Some(SyntaxKind::RBrace) {
                    break;
                }
                let rem = self.remaining();
                if rem.is_empty() || rem.starts_with('\n') || rem.starts_with("\r\n") {
                    break;
                }
                if rem.starts_with('|') {
                    self.pos += 1;
                    self.push_token(SyntaxKind::Pipe, self.pos - 1, self.pos);
                    break;
                }
                if rem.starts_with("#{") {
                    if let Some(expr) = self.parse_interpolation() {
                        atoms.push(HarmonyAtom::Interpolation(expr));
                    }
                    continue;
                }
                if rem.starts_with('%') {
                    let s = self.pos;
                    self.pos += 1;
                    let tok = self.push_token(SyntaxKind::Percent, s, self.pos);
                    atoms.push(HarmonyAtom::RepeatPrev(tok.span));
                    continue;
                }
                // Scan chord symbol greedily up to whitespace, `|`, `}`, or comment. Inside
                // a parenthesized group spaces are part of it: `G7(b9, #11)`.
                let s = self.pos;
                let mut in_group = false;
                while self.pos < self.src.len() {
                    let b = self.src.as_bytes()[self.pos];
                    match b {
                        b'(' => in_group = true,
                        b')' => in_group = false,
                        b' ' | b'\t' if in_group => {}
                        b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'}' | b'*' => break,
                        _ => {}
                    }
                    if b == b'/'
                        && matches!(self.src.as_bytes().get(self.pos + 1), Some(b'/' | b'*'))
                    {
                        break;
                    }
                    self.pos += 1;
                }
                // An unclosed group does not take the spaces before the next bar line.
                while self.pos > s && matches!(self.src.as_bytes()[self.pos - 1], b' ' | b'\t') {
                    self.pos -= 1;
                }
                if self.pos == s {
                    break;
                }
                let tok = self.push_token(SyntaxKind::ChordLit, s, self.pos);
                if tok.text.eq_ignore_ascii_case("NC") || tok.text == "-" {
                    atoms.push(HarmonyAtom::NoChord(tok.span));
                } else {
                    match parse_chord_spec(&tok.text) {
                        Ok(spec) => atoms.push(HarmonyAtom::Chord(spec, tok.span)),
                        Err(msg) => self.error(DiagCode::E0106, tok.span, msg),
                    }
                }
            }
            let bar_end = self.pos as u32;
            if !atoms.is_empty() {
                bars.push(HarmonyBar {
                    atoms,
                    span: ByteSpan {
                        start: bar_start,
                        end: bar_end,
                    },
                });
            } else {
                break;
            }
            // Check if next non-inline token is `*` or another bar on same line
            self.consume_inline_trivia();
            if self.remaining().starts_with('*')
                || self.remaining().is_empty()
                || self.remaining().starts_with('\n')
                || self.remaining().starts_with("\r\n")
                || (braced && self.remaining().starts_with('}'))
            {
                if (self.remaining().starts_with('\n') || self.remaining().starts_with("\r\n"))
                    && self.peek_normal_kind() == Some(SyntaxKind::Pipe)
                {
                    self.consume_trivia();
                    if self.eat_normal(SyntaxKind::Pipe).is_some() {
                        continue;
                    }
                }
                break;
            }
        }
        let repeat = if self.eat_normal(SyntaxKind::Star).is_some() {
            let tok = self.expect_normal(SyntaxKind::IntLit, "repeat count")?;
            self.parse_count(&tok, "repeat count").unwrap_or(1)
        } else {
            1
        };
        if let Some(open) = &open {
            self.expect_closer(SyntaxKind::RBrace, open);
        }
        Some((bars, repeat))
    }

    // ========================================================================
    // Patch Declaration: `patch name(params) : Instrument | Fx { ... }`
    // ========================================================================

    fn parse_node_stmt(&mut self) -> Option<NodeStmt> {
        self.consume_trivia();
        self.start_node(SyntaxKind::NodeStmt);
        self.bump_normal(); // node
        let name = self.expect_binding_name("node name")?;
        self.expect_normal(SyntaxKind::Eq, "`=`")?;
        let value = self.parse_expr()?;
        self.eat_normal(SyntaxKind::Semi);
        let span = self.finish_node();
        Some(NodeStmt { name, value, span })
    }

    fn parse_patch_decl(&mut self, is_pub: bool) -> Option<PatchDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::PatchDecl);
        self.bump_normal(); // patch
        let name = self.expect_binding_name("patch name")?;
        let params = self.parse_param_list();
        let kind = if self.eat_normal(SyntaxKind::Colon).is_some() {
            let k_ident = self.expect_ident_or_kw("`Instrument` or `Fx`")?;
            match k_ident.name.as_str() {
                "Instrument" => PatchKind::Instrument,
                "Fx" | "FX" => PatchKind::Fx,
                other => {
                    self.error(
                        DiagCode::E0107,
                        k_ident.span,
                        format!("unknown patch kind `{other}`; expected `Instrument` or `Fx`"),
                    );
                    PatchKind::Instrument
                }
            }
        } else {
            PatchKind::Instrument
        };
        let open = self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let (mut stmts, tail) = self.parse_block_contents();
        // `out_expr` is the block's trailing expression only; `out` statements stay in
        // `stmts`, so a trailing expression after an `out` reaches sema as a second output.
        // A statement call (`oversample(2)`, `delay.write(d, x)`) on the last line is a
        // statement like anywhere else in the body, not the output.
        let out_expr = match tail {
            Some(t) if t.is_patch_statement_call() => {
                stmts.push(Stmt::Expr(*t));
                None
            }
            t => t.map(|b| *b),
        };
        self.expect_closer(SyntaxKind::RBrace, &open);
        let span = self.finish_node();
        Some(PatchDecl {
            is_pub,
            name,
            params,
            kind,
            stmts,
            out_expr,
            span,
        })
    }

    // ========================================================================
    // Part & Override Declarations
    // ========================================================================

    fn parse_part_kind(&mut self) -> Option<PartKind> {
        let ident = self.expect_ident_or_kw("part voice mode")?;
        match ident.name.as_str() {
            "Poly" => Some(PartKind::Poly),
            "Mono" => Some(PartKind::Mono),
            "MonoLegato" => Some(PartKind::MonoLegato),
            "PolyLegato" => Some(PartKind::PolyLegato),
            "Drums" => Some(PartKind::Drums),
            "Vocal" => {
                let mut voice = "default".to_owned();
                let mut mode = VocalMode::Melody;
                if self.peek_normal_kind() == Some(SyntaxKind::LParen) {
                    let args = self.parse_call_args();
                    let mut seen_voice = false;
                    let mut seen_mode = false;
                    let mut positional = 0usize;
                    for arg in args {
                        let slot = match arg.name.as_ref().map(|i| i.name.as_str()) {
                            Some("voice") => "voice",
                            Some("mode") => "mode",
                            None => {
                                positional += 1;
                                if positional == 1 {
                                    "voice"
                                } else {
                                    self.error(
                                        DiagCode::E0137,
                                        arg.span,
                                        "`Vocal(...)` takes at most one positional argument (the voice name)",
                                    );
                                    continue;
                                }
                            }
                            Some(other) => {
                                self.error(
                                    DiagCode::E0137,
                                    arg.name.as_ref().map_or(arg.span, |n| n.span),
                                    format!(
                                        "unknown `Vocal(...)` argument `{other}`; expected `voice` or `mode`"
                                    ),
                                );
                                continue;
                            }
                        };
                        let seen = if slot == "voice" {
                            &mut seen_voice
                        } else {
                            &mut seen_mode
                        };
                        if std::mem::replace(seen, true) {
                            self.error(
                                DiagCode::E0137,
                                arg.span,
                                format!("`Vocal(...)` argument `{slot}` is given more than once"),
                            );
                            continue;
                        }
                        match (slot, arg.value.kind) {
                            ("voice", ExprKind::StringLit(s)) => voice = s,
                            ("voice", _) => self.error(
                                DiagCode::E0137,
                                arg.value.span,
                                "`Vocal(...)` voice must be a string literal, for example `voice = \"alto\"`",
                            ),
                            (_, ExprKind::Ident(m)) => match m.as_str() {
                                "Melody" => mode = VocalMode::Melody,
                                "Rap" => mode = VocalMode::Rap,
                                "Spoken" => mode = VocalMode::Spoken,
                                "Choir" => mode = VocalMode::Choir,
                                other => self.error(
                                    DiagCode::E0137,
                                    arg.value.span,
                                    format!(
                                        "unknown vocal mode `{other}`; expected `Melody`, `Rap`, `Spoken`, or `Choir`"
                                    ),
                                ),
                            },
                            (_, _) => self.error(
                                DiagCode::E0137,
                                arg.value.span,
                                "vocal mode must be one of `Melody`, `Rap`, `Spoken`, or `Choir`",
                            ),
                        }
                    }
                }
                Some(PartKind::Vocal { voice, mode })
            }
            other => {
                self.error(
                    DiagCode::E0108,
                    ident.span,
                    format!("unknown part kind `{other}`; expected Poly, Mono, MonoLegato, PolyLegato, Drums, or Vocal(...)"),
                );
                Some(PartKind::Poly)
            }
        }
    }

    /// Optional `[spill]`, `[spill = 2beats]`, `[pickup = 1beats]` bracket on a `part`
    /// declaration.
    fn parse_part_boundary(&mut self) -> PartBoundary {
        let mut out = PartBoundary::default();
        if self.peek_normal_kind() != Some(SyntaxKind::LBracket) {
            return out;
        }
        let Some(_open) = self.bump_normal() else {
            return out;
        };
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBracket) {
                break;
            }
            let Some(attr) = self.expect_ident_or_kw("part boundary option") else {
                break;
            };
            match attr.name.as_str() {
                "spill" => {
                    out.spill = true;
                    if self.eat_normal(SyntaxKind::Eq).is_some() {
                        if self.peek_normal().is_some_and(|(k, t, _, _)| {
                            matches!(
                                k,
                                SyntaxKind::Ident | SyntaxKind::KwTrue | SyntaxKind::KwFalse
                            ) && (t == "true" || t == "false")
                        }) {
                            let (_, t, _, _) = self.peek_normal().unwrap();
                            out.spill = t == "true";
                            self.bump_normal();
                        } else {
                            out.spill_max = self.parse_expr();
                        }
                    }
                }
                "pickup" => {
                    if self.expect_normal(SyntaxKind::Eq, "`=`").is_some() {
                        out.pickup = self.parse_expr();
                    }
                }
                other => {
                    self.error(
                        DiagCode::E0144,
                        attr.span,
                        format!(
                            "unknown part option `{other}`; expected `spill`, `spill = <duration>`, or `pickup = <duration>`"
                        ),
                    );
                    if self.eat_normal(SyntaxKind::Eq).is_some()
                        && !matches!(
                            self.peek_normal_kind(),
                            Some(SyntaxKind::Comma | SyntaxKind::RBracket)
                        )
                    {
                        self.parse_expr();
                    }
                }
            }
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        self.expect_normal(SyntaxKind::RBracket, "`]`");
        out
    }

    fn parse_part_decl(&mut self, is_pub: bool) -> Option<PartDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::PartDecl);
        self.bump_normal(); // part
        let name = self.expect_binding_name("part name")?;
        let section = if self.eat_normal(SyntaxKind::KwIn).is_some() {
            self.parse_section_ref()
        } else {
            None
        };
        let mut boundary = self.parse_part_boundary();
        let kind = if self.eat_normal(SyntaxKind::Colon).is_some() {
            self.parse_part_kind()?
        } else {
            PartKind::Poly
        };
        if !boundary.spill
            && boundary.pickup.is_none()
            && self.peek_normal_kind() == Some(SyntaxKind::LBracket)
        {
            boundary = self.parse_part_boundary();
        }
        let (body, pattern_expr) = if self.eat_normal(SyntaxKind::Eq).is_some() {
            let expr = self.parse_expr();
            // `part lead : Vocal(...) = tune lyrics "..."`
            let (lyrics, lyrics_expr) = if self.peek_normal_kind() == Some(SyntaxKind::KwLyrics) {
                self.parse_lyrics_clause()
            } else {
                (None, None)
            };
            self.eat_normal(SyntaxKind::Semi);
            let empty_span = expr.as_ref().map_or(name.span, |e| e.span);
            (
                PartBody {
                    lyrics,
                    lyrics_expr,
                    ..PartBody::empty(empty_span)
                },
                expr,
            )
        } else if self.peek_normal_kind() == Some(SyntaxKind::KwWith) {
            // Part-wide default `with` header shorthand:
            // `part gtr : Poly with humanize(5ms), gate(88%)`
            self.consume_trivia();
            self.start_node(SyntaxKind::WithClause);
            self.bump_normal(); // with
            let mut modifiers = Vec::new();
            loop {
                if let Some(m) = self.parse_expr() {
                    modifiers.push(m);
                }
                if self.eat_normal(SyntaxKind::Comma).is_none() {
                    break;
                }
            }
            let with_span = self.finish_node();
            self.eat_normal(SyntaxKind::Semi);
            (
                PartBody {
                    local_meter: None,
                    local_harmony: None,
                    voicing: None,
                    score: None,
                    drums: None,
                    lyrics: None,
                    lyrics_expr: None,
                    modifiers,
                    span: with_span,
                },
                None,
            )
        } else {
            (self.parse_part_body()?, None)
        };
        let span = self.finish_node();
        Some(PartDecl {
            is_pub,
            name,
            section,
            boundary,
            kind,
            body,
            pattern_expr,
            span,
        })
    }

    fn parse_bar_range_brackets(&mut self) -> Option<BarRange> {
        if self.peek_normal_kind() != Some(SyntaxKind::LBracket) {
            return None;
        }
        let open = self.bump_normal()?;
        let (start_tok, end_tok) = self.parse_bar_range_tokens()?;
        let close = self.expect_normal(SyntaxKind::RBracket, "`]`")?;
        self.bar_range(&open, &start_tok, &end_tok, &close)
    }

    /// `bars a..b` (or `a..b`) inside a bracket.
    fn parse_bar_range_tokens(&mut self) -> Option<(SyntaxToken, SyntaxToken)> {
        self.eat_normal(SyntaxKind::KwBars);
        let start_tok = self.expect_normal(SyntaxKind::IntLit, "start bar number")?;
        self.expect_normal(SyntaxKind::DotDot, "`..`")?;
        let end_tok = self.expect_normal(SyntaxKind::IntLit, "end bar number")?;
        Some((start_tok, end_tok))
    }

    fn bar_range(
        &mut self,
        open: &SyntaxToken,
        start_tok: &SyntaxToken,
        end_tok: &SyntaxToken,
        close: &SyntaxToken,
    ) -> Option<BarRange> {
        let start_bar = self.parse_count(start_tok, "start bar number")?;
        let end_bar = self.parse_count(end_tok, "end bar number")?;
        Some(BarRange {
            start_bar,
            end_bar,
            span: ByteSpan {
                start: open.span.start,
                end: close.span.end,
            },
        })
    }

    fn parse_override_decl(&mut self) -> Option<OverrideDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::OverrideDecl);
        self.bump_normal(); // override
        let section = self.parse_section_ref()?;
        self.expect_normal(SyntaxKind::Slash, "`/`")?;
        let part = self.expect_binding_name("part name")?;
        let (bars, incoming) = self.parse_override_brackets();
        let body = self.parse_part_body()?;
        let span = self.finish_node();
        Some(OverrideDecl {
            section,
            part,
            bars,
            incoming,
            body,
            span,
        })
    }

    /// The bracket after an override's target: `[bars a..b]`, `[bars a..b, incoming = clip]`
    /// or `[incoming = clip]`.
    fn parse_override_brackets(&mut self) -> (Option<BarRange>, IncomingSustains) {
        let none = (None, IncomingSustains::Ring);
        if self.peek_normal_kind() != Some(SyntaxKind::LBracket) {
            return none;
        }
        let Some(open) = self.bump_normal() else {
            return none;
        };
        let attribute_first = self
            .peek_normal()
            .is_some_and(|(kind, text, _, _)| kind == SyntaxKind::Ident && text == "incoming");
        let range = if attribute_first {
            None
        } else {
            match self.parse_bar_range_tokens() {
                Some(tokens) => Some(tokens),
                None => return none,
            }
        };
        let incoming = if range.is_none() || self.eat_normal(SyntaxKind::Comma).is_some() {
            self.parse_incoming_attribute()
        } else {
            IncomingSustains::Ring
        };
        let Some(close) = self.expect_normal(SyntaxKind::RBracket, "`]`") else {
            return (None, incoming);
        };
        let bars = range.and_then(|(start, end)| self.bar_range(&open, &start, &end, &close));
        (bars, incoming)
    }

    /// `incoming = ring` or `incoming = clip` inside an override's bracket.
    fn parse_incoming_attribute(&mut self) -> IncomingSustains {
        const EXPECTED: &str = "expected `incoming = ring` or `incoming = clip`";
        let Some(name) = self.expect_ident_or_kw("override attribute") else {
            return IncomingSustains::Ring;
        };
        if name.name != "incoming" {
            self.error(
                DiagCode::E0144,
                name.span,
                format!("unknown override attribute `{}`; {EXPECTED}", name.name),
            );
            // Its value goes with it, so the bracket closes without a second error.
            if self.eat_normal(SyntaxKind::Eq).is_some()
                && self.peek_normal_kind() != Some(SyntaxKind::RBracket)
            {
                self.bump_normal();
            }
            return IncomingSustains::Ring;
        }
        if self.expect_normal(SyntaxKind::Eq, "`=`").is_none() {
            return IncomingSustains::Ring;
        }
        let Some(value) = self.expect_ident_or_kw("incoming policy") else {
            return IncomingSustains::Ring;
        };
        match value.name.as_str() {
            "ring" => IncomingSustains::Ring,
            "clip" => IncomingSustains::Clip,
            other => {
                self.error(
                    DiagCode::E0144,
                    value.span,
                    format!("unknown incoming policy `{other}`; {EXPECTED}"),
                );
                IncomingSustains::Ring
            }
        }
    }

    fn parse_part_body(&mut self) -> Option<PartBody> {
        self.with_nl(true, Self::parse_part_body_inner)
    }

    /// Parses a literal pitch or MIDI number inside a `voicing ...` clause.
    fn parse_voicing_pitch_lit(&mut self) -> Option<f64> {
        let (kind, text, start, end) = self.peek_normal()?;
        let span = ByteSpan {
            start: start as u32,
            end: end as u32,
        };
        match kind {
            SyntaxKind::PitchLit => {
                let text = text.to_owned();
                self.bump_normal();
                let n = spelled_pitch_number(&text)?;
                Some(self.checked_midi(n, &text, span))
            }
            SyntaxKind::IntLit | SyntaxKind::FloatLit => {
                let raw = text.replace('_', "");
                self.bump_normal();
                raw.parse::<f64>().ok()
            }
            _ => {
                self.error(
                    DiagCode::E0104,
                    span,
                    format!("expected a pitch literal (e.g. `C3`) or MIDI number, found `{text}`"),
                );
                None
            }
        }
    }

    /// Parses `voicing window(C3, C5)`, `voicing range(C3, C5)`, `voicing closest(C4)`,
    /// or `voicing closest(C4, C3, C5)` inside a part body.
    fn parse_voicing_clause(&mut self) -> Option<PartVoicingSpec> {
        self.bump_normal(); // `voicing`
        let mode = self.expect_ident_or_kw("voicing mode (`window` or `closest`)")?;
        self.expect_normal(SyntaxKind::LParen, "`(`")?;
        let spec = match mode.name.as_str() {
            "window" | "range" | "fold" => {
                let low = self.parse_voicing_pitch_lit()?;
                self.expect_normal(SyntaxKind::Comma, "`,`")?;
                let high = self.parse_voicing_pitch_lit()?;
                let (low, high) = if low <= high {
                    (low, high)
                } else {
                    (high, low)
                };
                Some(PartVoicingSpec::Window { low, high })
            }
            "closest" | "voice_lead" | "voicelead" => {
                let center = self.parse_voicing_pitch_lit()?;
                let (low, high) = if self.eat_normal(SyntaxKind::Comma).is_some() {
                    let a = self.parse_voicing_pitch_lit()?;
                    if self.eat_normal(SyntaxKind::Comma).is_some()
                        || self.eat_normal(SyntaxKind::DotDot).is_some()
                    {
                        let b = self.parse_voicing_pitch_lit()?;
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        (Some(lo), Some(hi))
                    } else {
                        (Some(a), None)
                    }
                } else {
                    (None, None)
                };
                Some(PartVoicingSpec::Closest { center, low, high })
            }
            other => {
                self.error(
                    DiagCode::E0109,
                    mode.span,
                    format!("unknown voicing mode `{other}`; expected `window` or `closest`"),
                );
                None
            }
        };
        self.expect_normal(SyntaxKind::RParen, "`)`");
        spec
    }

    fn parse_part_body_inner(&mut self) -> Option<PartBody> {
        self.consume_trivia();
        self.start_node(SyntaxKind::Block);
        let open = self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut local_meter = None;
        let mut local_harmony = None;
        let mut voicing = None;
        let mut score = None;
        let mut drums = None;
        let mut lyrics = None;
        let mut lyrics_expr = None;
        let mut modifiers = Vec::new();
        // First occurrence of each single-use clause, to diagnose a second one.
        let mut seen: Vec<(SyntaxKind, ByteSpan)> = Vec::new();

        while let Some((kind, text, start, end)) = self.peek_normal() {
            if kind == SyntaxKind::RBrace {
                break;
            }
            let is_voicing_clause = kind == SyntaxKind::Ident && text == "voicing";
            if !is_part_body_clause(kind) && !is_voicing_clause && self.at_column0_decl(false) {
                break;
            }
            let before = self.pos;
            let diags_before = self.diagnostics.len();
            let stack_depth = self.stack.len();
            let clause_span = ByteSpan {
                start: start as u32,
                end: end as u32,
            };
            if kind != SyntaxKind::KwWith && is_part_body_clause(kind) {
                if let Some((_, first)) = seen.iter().find(|(k, _)| *k == kind) {
                    let line = self.line_of(first.start as usize);
                    self.error(
                        DiagCode::E0136,
                        clause_span,
                        format!(
                            "duplicate `{text}` clause in part body; the first one is on line {line}"
                        ),
                    );
                } else {
                    seen.push((kind, clause_span));
                }
            }
            let first_of_kind = seen.iter().any(|(k, s)| *k == kind && *s == clause_span);
            match kind {
                SyntaxKind::KwMeter => {
                    self.bump_normal();
                    let m = self.parse_meter_value();
                    if first_of_kind {
                        local_meter = m;
                    }
                }
                SyntaxKind::KwHarmony => {
                    self.bump_normal();
                    self.eat_normal(SyntaxKind::Eq);
                    let h = self.parse_harmony_bars();
                    if first_of_kind {
                        local_harmony = h;
                    }
                }
                SyntaxKind::Ident if is_voicing_clause => {
                    let v = self.parse_voicing_clause();
                    if voicing.is_none() {
                        voicing = v;
                    }
                }
                SyntaxKind::KwScore => {
                    let s = self.parse_score_block();
                    if first_of_kind {
                        score = s;
                    }
                }
                SyntaxKind::KwDrums => {
                    let d = self.parse_drums_block();
                    if first_of_kind {
                        drums = d;
                    }
                }
                SyntaxKind::KwLyrics => {
                    let clause = self.parse_lyrics_clause();
                    if first_of_kind {
                        (lyrics, lyrics_expr) = clause;
                    }
                }
                SyntaxKind::KwWith => {
                    self.consume_trivia();
                    self.start_node(SyntaxKind::WithClause);
                    self.bump_normal();
                    loop {
                        if let Some(m) = self.parse_expr() {
                            modifiers.push(m);
                        }
                        if self.eat_normal(SyntaxKind::Comma).is_none() {
                            break;
                        }
                    }
                    self.finish_node();
                }
                _ if (!seen.is_empty() || !modifiers.is_empty() || voicing.is_some())
                    && self.report_leading_operator(kind, text, start, end) => {}
                _ => {
                    self.error(
                        DiagCode::E0109,
                        clause_span,
                        format!(
                            "unexpected `{text}` inside part body; expected `score`, `drums`, `lyrics`, `with`, `meter`, `harmony`, or `voicing`"
                        ),
                    );
                }
            }
            self.unwind_to(stack_depth);
            if self.diagnostics.len() > diags_before || self.pos == before {
                self.sync_statement(self.pos == before, true);
            }
        }
        self.expect_closer(SyntaxKind::RBrace, &open);
        let span = self.finish_node();
        Some(PartBody {
            local_meter,
            local_harmony,
            voicing,
            score,
            drums,
            lyrics,
            lyrics_expr,
            modifiers,
            span,
        })
    }

    /// `lyrics` and the string expression after it, as [`PartBody::lyrics`] and
    /// [`PartBody::lyrics_expr`]: a plain literal is kept as text so it can be aligned
    /// without evaluation.
    fn parse_lyrics_clause(&mut self) -> (Option<(String, ByteSpan)>, Option<Expr>) {
        self.consume_trivia();
        self.start_node(SyntaxKind::LyricsClause);
        self.bump_normal(); // lyrics
        let expr = match self.parse_multiline_lyrics_literal() {
            Some(lit) => Some(lit),
            None => self.parse_expr(),
        };
        self.finish_node();
        match expr {
            Some(Expr {
                kind: ExprKind::StringLit(text),
                span,
            }) => (Some((text, span)), None),
            expr => (None, expr),
        }
    }

    /// A string literal written directly after `lyrics` may span lines, so a song's text can
    /// be laid out a line per phrase. Elsewhere a string ends at its line (E0130). Returns
    /// `None`, consuming nothing, when the next token is not such a literal or the literal
    /// is never closed; the caller then parses (and reports) it as an ordinary expression.
    fn parse_multiline_lyrics_literal(&mut self) -> Option<Expr> {
        let (kind, text, start, _) = self.peek_normal()?;
        if kind != SyntaxKind::StringLit || string_lit_terminated(text) {
            return None;
        }
        let bytes = self.src.as_bytes();
        let mut i = start + 1;
        let end = loop {
            match bytes.get(i)? {
                b'\\' => i += 2,
                b'"' => break i + 1,
                _ => i += 1,
            }
        };
        self.consume_trivia();
        self.pos = end;
        let tok = self.push_token(SyntaxKind::StringLit, start, end);
        Some(Expr {
            kind: ExprKind::StringLit(unquote_string(&tok.text)),
            span: tok.span,
        })
    }

    // ========================================================================
    // Modal Score Parser: `score { | [^1 ^3 ^5 ^7]:e. [:x]:s r:e | * 8 }`
    // ========================================================================

    fn parse_score_block(&mut self) -> Option<ScoreBlock> {
        let saved = std::mem::replace(&mut self.modal_errors_left, MODAL_ERROR_LIMIT);
        let out = self.parse_score_block_inner();
        self.modal_errors_left = saved;
        out
    }

    fn parse_score_block_inner(&mut self) -> Option<ScoreBlock> {
        self.consume_trivia();
        self.start_node(SyntaxKind::ScoreBlock);
        self.bump_normal(); // score
        let open = self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut segments = Vec::new();
        loop {
            self.consume_trivia();
            if self.is_eof() || self.remaining().starts_with('}') || self.at_column0_decl(false) {
                break;
            }
            let seg_start = self.pos as u32;
            let mut bars = Vec::new();
            if self.remaining().starts_with('|') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::Pipe, s, self.pos);
            }
            loop {
                self.consume_trivia();
                if self.is_eof()
                    || self.remaining().starts_with('}')
                    || self.remaining().starts_with('*')
                    || self.at_column0_decl(false)
                {
                    break;
                }
                let bar = self.parse_score_bar();
                let had_items = !bar.items.is_empty();
                if had_items {
                    bars.push(bar);
                }
                // Check if `*` repeat follows right after the closing `|`
                self.consume_inline_trivia();
                if self.remaining().starts_with('*') {
                    break;
                }
                self.consume_trivia();
                if self.is_eof() || self.remaining().starts_with('}') {
                    break;
                }
                if self.remaining().starts_with('|') {
                    // Opening `|` on a new line
                    let s = self.pos;
                    self.pos += 1;
                    self.push_token(SyntaxKind::Pipe, s, self.pos);
                } else if !had_items {
                    // Avoid infinite loop
                    break;
                }
            }
            let repeat = if self.eat_normal(SyntaxKind::Star).is_some() {
                self.expect_normal(SyntaxKind::IntLit, "bar repeat count")
                    .and_then(|t| self.parse_count(&t, "bar repeat count"))
                    .unwrap_or(1)
            } else {
                1
            };
            let seg_end = self.pos as u32;
            if !bars.is_empty() {
                segments.push(ScoreSegment {
                    bars,
                    repeat,
                    span: ByteSpan {
                        start: seg_start,
                        end: seg_end,
                    },
                });
            }
        }
        self.expect_closer(SyntaxKind::RBrace, &open);
        let span = self.finish_node();
        self.check_score_notation(&segments);
        Some(ScoreBlock { segments, span })
    }

    /// Checks the notation of a `score` block that spans items: a grace note must
    /// be followed by a note or chord in its segment (E0145), an ending must name a
    /// pass its segment plays (E0146), and a hairpin must reach a later dynamic (E0147).
    fn check_score_notation(&mut self, segments: &[ScoreSegment]) {
        let has_level = |anns: &[NoteAnnotation]| {
            anns.iter().any(|a| {
                matches!(
                    a,
                    NoteAnnotation::Dynamic { .. } | NoteAnnotation::Velocity { .. }
                )
            })
        };
        // A grace note keeps its own level, so it neither starts nor ends a hairpin.
        fn annotations(item: &ScoreItem) -> Option<&[NoteAnnotation]> {
            match item {
                ScoreItem::Note {
                    annotations,
                    grace: false,
                    ..
                }
                | ScoreItem::Chord {
                    annotations,
                    grace: false,
                    ..
                } => Some(annotations),
                _ => None,
            }
        }
        fn grace_hairpin(item: &ScoreItem) -> Option<ByteSpan> {
            match item {
                ScoreItem::Note {
                    annotations,
                    grace: true,
                    ..
                }
                | ScoreItem::Chord {
                    annotations,
                    grace: true,
                    ..
                } => annotations.iter().find_map(|a| match a {
                    NoteAnnotation::Hairpin { span, .. } => Some(*span),
                    _ => None,
                }),
                _ => None,
            }
        }
        let all: Vec<(usize, &ScoreItem)> = segments
            .iter()
            .enumerate()
            .flat_map(|(si, seg)| {
                seg.bars
                    .iter()
                    .flat_map(move |b| b.items.iter().map(move |it| (si, it)))
            })
            .collect();
        let mut grace: Option<ByteSpan> = None;
        let mut grace_segment = 0;
        for (k, &(si, item)) in all.iter().enumerate() {
            if let Some(span) = grace
                && si != grace_segment
            {
                self.grace_without_note(span);
                grace = None;
            }
            match item {
                ScoreItem::Note {
                    grace: true, span, ..
                }
                | ScoreItem::Chord {
                    grace: true, span, ..
                } => {
                    if grace.is_none() {
                        grace = Some(*span);
                        grace_segment = si;
                    }
                }
                ScoreItem::Note { .. } | ScoreItem::Chord { .. } => grace = None,
                ScoreItem::Rest { .. } | ScoreItem::Interpolation { .. } => {
                    if let Some(span) = grace.take() {
                        self.grace_without_note(span);
                    }
                }
            }
            if let Some(span) = grace_hairpin(item) {
                self.modal_error(
                    DiagCode::E0147,
                    span,
                    "hairpin must start on a note or chord, not a grace note",
                );
            }
            for ann in annotations(item).unwrap_or(&[]) {
                let NoteAnnotation::Hairpin { span, .. } = ann else {
                    continue;
                };
                let later = all[k + 1..]
                    .iter()
                    .any(|(_, it)| annotations(it).is_some_and(has_level));
                let wraps = segments[si].repeat > 1
                    && all
                        .iter()
                        .filter(|(s, _)| *s == si)
                        .any(|(_, it)| annotations(it).is_some_and(has_level));
                if !later && !wraps {
                    self.modal_error(
                        DiagCode::E0147,
                        *span,
                        "hairpin has no dynamic to end on; mark a later note with a dynamic such as `@f` or `@vel(...)`",
                    );
                }
            }
        }
        if let Some(span) = grace {
            self.grace_without_note(span);
        }
        for seg in segments {
            for bar in &seg.bars {
                let Some(ending) = &bar.ending else {
                    continue;
                };
                let repeat = seg.repeat.max(1);
                if let Some(&pass) = ending.passes.iter().find(|p| **p > repeat) {
                    self.modal_error(
                        DiagCode::E0146,
                        ending.span,
                        format!(
                            "ending `{pass}` is never played: its bars repeat {repeat} time{}; write `* {pass}` or more after them",
                            if repeat == 1 { "" } else { "s" }
                        ),
                    );
                }
            }
        }
    }

    fn grace_without_note(&mut self, span: ByteSpan) {
        self.modal_error(
            DiagCode::E0145,
            span,
            "grace note must be followed by a note or chord",
        );
    }

    fn parse_score_bar(&mut self) -> ScoreBar {
        self.consume_trivia();
        self.start_node(SyntaxKind::ScoreBar);
        let ending = self.parse_ending_marker();
        let mut items = Vec::new();
        let mut pending_slur_open = false;

        loop {
            self.consume_inline_trivia();
            let rem = self.remaining();
            if rem.is_empty() || rem.starts_with('}') || rem.starts_with('*') {
                break;
            }
            if rem.starts_with('\n') || rem.starts_with("\r\n") {
                self.consume_trivia();
                if self.at_column0_decl(false) {
                    break;
                }
                continue;
            }
            if rem.starts_with('|') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::Pipe, s, self.pos);
                break;
            }
            if rem.starts_with('(') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::LParen, s, self.pos);
                pending_slur_open = true;
                continue;
            }
            if rem.starts_with(')') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::RParen, s, self.pos);
                if let Some(ScoreItem::Note { slur_end, .. } | ScoreItem::Chord { slur_end, .. }) =
                    items.last_mut()
                {
                    *slur_end = true;
                }
                continue;
            }
            if rem.starts_with("#{") {
                if let Some(expr) = self.parse_interpolation() {
                    let sp = expr.span;
                    items.push(ScoreItem::Interpolation { expr, span: sp });
                }
                continue;
            }
            if rem.starts_with('[') {
                if let Some(mut chord) = self.parse_score_chord() {
                    if pending_slur_open {
                        if let ScoreItem::Chord { slur_start, .. } = &mut chord {
                            *slur_start = true;
                        }
                        pending_slur_open = false;
                    }
                    items.push(chord);
                }
                continue;
            }
            // Rest: `r` followed by `:`, whitespace, `|`, `)`, `(`, or `}`
            if rem.starts_with('r')
                && rem.as_bytes().get(1).is_none_or(|b| {
                    matches!(
                        b,
                        b':' | b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'}' | b'(' | b')'
                    )
                })
            {
                let s = self.pos;
                self.pos += 1;
                let tok = self.push_token(SyntaxKind::RestLit, s, self.pos);
                let duration = self.try_parse_duration();
                let end = duration.map_or(tok.span.end, |d| d.span.end);
                items.push(ScoreItem::Rest {
                    duration,
                    span: ByteSpan {
                        start: tok.span.start,
                        end,
                    },
                });
                continue;
            }
            if self.glued_mute() {
                continue;
            }
            // Single note / chord degree / mute
            let before = self.pos;
            if let Some(mut note) = self.parse_score_note() {
                if pending_slur_open {
                    if let ScoreItem::Note { slur_start, .. } = &mut note {
                        *slur_start = true;
                    }
                    pending_slur_open = false;
                }
                items.push(note);
                continue;
            }
            if self.pos == before {
                let tok = self.consume_error_run();
                self.modal_error(
                    DiagCode::E0110,
                    tok.span,
                    format!("unexpected `{}` inside `score` block", tok.text),
                );
            }
        }
        let span = self.finish_node();
        ScoreBar {
            items,
            span,
            ending,
        }
    }

    /// The pass list of a repeat ending glued to the barline just read (`|1`, `|2`,
    /// `|1,3`). Each pass is counted from 1; zero or an unreadable number is E0138.
    fn parse_ending_marker(&mut self) -> Option<Ending> {
        if self.pos == 0
            || self.src.as_bytes()[self.pos - 1] != b'|'
            || !self.remaining().starts_with(|c: char| c.is_ascii_digit())
        {
            return None;
        }
        let s = self.pos;
        let bytes = self.src.as_bytes();
        let mut runs = Vec::new();
        loop {
            let run_start = self.pos;
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            runs.push((run_start, self.pos));
            if bytes.get(self.pos) == Some(&b',')
                && bytes.get(self.pos + 1).is_some_and(|b| b.is_ascii_digit())
            {
                self.pos += 1;
                continue;
            }
            break;
        }
        let tok = self.push_token(SyntaxKind::EndingLit, s, self.pos);
        let mut passes = Vec::new();
        for (a, b) in runs {
            match self.src[a..b].parse::<u32>() {
                Ok(n) if n >= 1 => {
                    if !passes.contains(&n) {
                        passes.push(n);
                    }
                }
                _ => self.modal_error(
                    DiagCode::E0138,
                    tok.span,
                    format!(
                        "repeat ending pass must be a positive whole number, found `{}`",
                        &self.src[a..b]
                    ),
                ),
            }
        }
        (!passes.is_empty()).then_some(Ending {
            passes,
            span: tok.span,
        })
    }

    /// Consumes one malformed word in a modal block (at least one character, then up to the
    /// next space or structural delimiter) as a single error token, so one typo gives one
    /// diagnostic instead of one per character.
    fn consume_error_run(&mut self) -> SyntaxToken {
        let s = self.pos;
        self.pos += self.remaining().chars().next().map_or(1, |c| c.len_utf8());
        while let Some(c) = self.remaining().chars().next() {
            if c.is_whitespace() || matches!(c, '|' | '}' | ']' | '[' | '(' | ')' | '"') {
                break;
            }
            self.pos += c.len_utf8();
        }
        self.push_token(SyntaxKind::ErrorToken, s, self.pos)
    }

    fn parse_score_chord(&mut self) -> Option<ScoreItem> {
        self.start_node(SyntaxKind::ScoreChord);
        let s = self.pos;
        self.pos += 1;
        self.push_token(SyntaxKind::LBracket, s, self.pos);
        let mut pitches = Vec::new();
        loop {
            self.consume_inline_trivia();
            let rem = self.remaining();
            if rem.is_empty() || rem.starts_with([']', '|', '}', '\n']) || rem.starts_with("\r\n") {
                break;
            }
            if self.glued_mute() {
                continue;
            }
            if let Some(mut gp) = self.parse_gliding_pitch() {
                while self.remaining().starts_with('@') {
                    if let Some(ann) = self.parse_note_annotation() {
                        gp.annotations.push(ann);
                    }
                }
                if !gp.tie_next
                    && gp.to.is_none()
                    && self.remaining().starts_with('~')
                    && !self.remaining().starts_with("~>")
                {
                    let ts = self.pos;
                    self.pos += 1;
                    self.push_token(SyntaxKind::Tilde, ts, self.pos);
                    gp.tie_next = true;
                }
                gp.span.end = self.pos as u32;
                pitches.push(gp);
            } else {
                let tok = self.consume_error_run();
                self.modal_error(
                    DiagCode::E0110,
                    tok.span,
                    format!("unexpected `{}` inside chord `[...]`", tok.text),
                );
            }
        }
        if self.remaining().starts_with(']') {
            let cs = self.pos;
            self.pos += 1;
            self.push_token(SyntaxKind::RBracket, cs, self.pos);
        } else {
            let p = self.pos as u32;
            self.modal_error(
                DiagCode::E0110,
                ByteSpan { start: p, end: p },
                "expected `]` to close chord",
            );
        }
        let (duration, grace) = self.parse_duration_or_grace();
        let (slur_start, slur_end, annotations) = self.parse_post_note_modifiers();
        let span = self.finish_node();
        Some(ScoreItem::Chord {
            pitches,
            duration,
            annotations,
            slur_start,
            slur_end,
            span,
            grace,
        })
    }

    fn parse_score_note(&mut self) -> Option<ScoreItem> {
        self.start_node(SyntaxKind::ScoreNote);
        let Some(pitch) = self.parse_gliding_pitch() else {
            self.finish_node();
            return None;
        };
        let (duration, grace) = self.parse_duration_or_grace();
        let (slur_start, slur_end, annotations) = self.parse_post_note_modifiers();
        let span = self.finish_node();
        Some(ScoreItem::Note {
            pitch,
            duration,
            annotations,
            slur_start,
            slur_end,
            span,
            grace,
        })
    }

    /// The duration after a note or chord, or `:g` marking it a grace note.
    fn parse_duration_or_grace(&mut self) -> (Option<DurationSpec>, bool) {
        let rem = self.remaining();
        if rem.starts_with(":g") && !rem.as_bytes().get(2).is_some_and(|b| is_ident_continue(*b)) {
            let s = self.pos;
            self.pos += 2;
            self.push_token(SyntaxKind::DurationLit, s, self.pos);
            return (None, true);
        }
        (self.try_parse_duration(), false)
    }

    /// A `:x` glued to the item before it (`c4:x`, `c4:q:x`, `[c4 e4]:x`, `r:x`) reads
    /// like a duration but would be a second, muted note: it is E0110, and consumed so no
    /// muted note is made of it. A `:x` after a space, a barline or an opening bracket is
    /// a muted note.
    fn glued_mute(&mut self) -> bool {
        let glued = self.remaining().starts_with(":x")
            && self.pos > 0
            && !matches!(
                self.src.as_bytes()[self.pos - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'(' | b'[' | b'{'
            );
        if glued {
            let s = self.pos;
            self.pos += 2;
            let tok = self.push_token(SyntaxKind::ErrorToken, s, self.pos);
            self.modal_error(
                DiagCode::E0110,
                tok.span,
                "`:x` is not a duration; separate muted notes with a space (e.g. `x:q`)",
            );
        }
        glued
    }

    fn parse_post_note_modifiers(&mut self) -> (bool, bool, Vec<NoteAnnotation>) {
        let mut slur_start = false;
        let mut slur_end = false;
        let mut annotations = Vec::new();
        loop {
            if self.remaining().starts_with('(') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::LParen, s, self.pos);
                slur_start = true;
                continue;
            }
            if self.remaining().starts_with(')') {
                let s = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::RParen, s, self.pos);
                slur_end = true;
                continue;
            }
            if self.remaining().starts_with('@') {
                if let Some(ann) = self.parse_note_annotation() {
                    annotations.push(ann);
                }
                continue;
            }
            break;
        }
        (slur_start, slur_end, annotations)
    }

    fn parse_note_annotation(&mut self) -> Option<NoteAnnotation> {
        let at_start = self.pos;
        self.pos += 1;
        self.push_token(SyntaxKind::At, at_start, self.pos);
        let hairpin = match self.remaining().as_bytes().first() {
            Some(b'<') => Some((HairpinKind::Crescendo, SyntaxKind::Lt)),
            Some(b'>') => Some((HairpinKind::Decrescendo, SyntaxKind::Gt)),
            _ => None,
        };
        if let Some((kind, tok_kind)) = hairpin {
            let s = self.pos;
            self.pos += 1;
            self.push_token(tok_kind, s, self.pos);
            return Some(NoteAnnotation::Hairpin {
                kind,
                span: ByteSpan {
                    start: at_start as u32,
                    end: self.pos as u32,
                },
            });
        }
        let name_start = self.pos;
        while self.pos < self.src.len() && is_ident_continue(self.src.as_bytes()[self.pos]) {
            self.pos += 1;
        }
        if self.pos == name_start {
            self.modal_error(
                DiagCode::E0111,
                ByteSpan {
                    start: at_start as u32,
                    end: self.pos as u32,
                },
                "expected annotation name after `@`",
            );
            return None;
        }
        let name_tok = self.push_token(SyntaxKind::Ident, name_start, self.pos);
        if self.remaining().starts_with('(') {
            let args = self.parse_call_args();
            let end = self.pos as u32;
            let span = ByteSpan {
                start: at_start as u32,
                end,
            };
            match name_tok.text.as_str() {
                "vel" | "velocity" => args.into_iter().next().map(|a| NoteAnnotation::Velocity {
                    expr: a.value,
                    span,
                }),
                "glide" => {
                    let mut time_expr: Option<Expr> = None;
                    let mut align: Option<GlideAlign> = None;
                    for a in args {
                        let is_align = a
                            .name
                            .as_ref()
                            .is_some_and(|n| matches!(n.name.as_str(), "align" | "mode"));
                        let align_word = match &a.value.kind {
                            ExprKind::Ident(s) | ExprKind::StringLit(s) => Some(s.as_str()),
                            _ => None,
                        };
                        if is_align || (time_expr.is_some() && align_word.is_some()) {
                            match align_word {
                                Some("onset") => align = Some(GlideAlign::Onset),
                                Some("split" | "midpoint" | "half") => {
                                    align = Some(GlideAlign::Split);
                                }
                                _ => {
                                    self.modal_error(
                                        DiagCode::E0110,
                                        a.value.span,
                                        "expected glide alignment `onset` or `split`",
                                    );
                                }
                            }
                        } else if time_expr.is_none() {
                            time_expr = Some(a.value);
                        }
                    }
                    time_expr.map(|expr| NoteAnnotation::Glide { expr, align, span })
                }
                _ => Some(NoteAnnotation::Articulation {
                    name: name_tok.text,
                    args,
                    span,
                }),
            }
        } else {
            let span = ByteSpan {
                start: at_start as u32,
                end: name_tok.span.end,
            };
            if let Some(vel) = dynamic_velocity(&name_tok.text) {
                Some(NoteAnnotation::Dynamic {
                    name: name_tok.text,
                    velocity: vel,
                    span,
                })
            } else {
                Some(NoteAnnotation::Articulation {
                    name: name_tok.text,
                    args: Vec::new(),
                    span,
                })
            }
        }
    }

    fn parse_gliding_pitch(&mut self) -> Option<GlidingPitch> {
        let start = self.pos as u32;
        let from = self.parse_pitch_atom()?;
        let mut to = None;
        let mut align = GlideAlign::Split;
        let mut tie_next = false;
        if self.remaining().starts_with("~>>") {
            let s = self.pos;
            self.pos += 3;
            self.push_token(SyntaxKind::TildeArrow, s, self.pos);
            align = GlideAlign::Onset;
            to = self.parse_pitch_atom();
            if to.is_none() {
                let p = self.pos as u32;
                self.modal_error(
                    DiagCode::E0110,
                    ByteSpan { start: p, end: p },
                    "expected target pitch after `~>>`",
                );
            }
        } else if self.remaining().starts_with("~>") {
            let s = self.pos;
            self.pos += 2;
            self.push_token(SyntaxKind::TildeArrow, s, self.pos);
            to = self.parse_pitch_atom();
            if to.is_none() {
                let p = self.pos as u32;
                self.modal_error(
                    DiagCode::E0110,
                    ByteSpan { start: p, end: p },
                    "expected target pitch after `~>`",
                );
            }
        } else if self.remaining().starts_with('~') {
            let s = self.pos;
            self.pos += 1;
            self.push_token(SyntaxKind::Tilde, s, self.pos);
            tie_next = true;
        }
        let end = self.pos as u32;
        Some(GlidingPitch {
            from,
            to,
            align,
            tie_next,
            annotations: Vec::new(),
            span: ByteSpan { start, end },
        })
    }

    fn parse_pitch_atom(&mut self) -> Option<PitchAtom> {
        let rem = self.remaining();
        let s = self.pos;
        // Percussive mute `:x` or `x`
        if rem.starts_with(":x") {
            self.pos += 2;
            let tok = self.push_token(SyntaxKind::MuteLit, s, self.pos);
            return Some(PitchAtom::Mute(tok.span));
        }
        if rem.starts_with('x')
            && rem.as_bytes().get(1).is_none_or(|b| {
                matches!(
                    b,
                    b':' | b' ' | b'\t' | b']' | b'|' | b')' | b'(' | b'@' | b'\n'
                )
            })
        {
            self.pos += 1;
            let tok = self.push_token(SyntaxKind::MuteLit, s, self.pos);
            return Some(PitchAtom::Mute(tok.span));
        }

        // Chord degree: `^1`, `#^4`, `b^7`, `^3_5` (optional `_octave`)
        if rem.starts_with('^') || rem.starts_with("#^") || rem.starts_with("b^") {
            let (mut i, accidental): (usize, i8) = if rem.starts_with("#^") {
                (2, 1)
            } else if rem.starts_with("b^") {
                (2, -1)
            } else {
                (1, 0)
            };
            let deg_start = i;
            if rem.as_bytes().get(i) == Some(&b'-') {
                i += 1;
            }
            while rem.as_bytes().get(i).is_some_and(|b| b.is_ascii_digit()) {
                i += 1;
            }
            if i == deg_start {
                return None;
            }
            let degree_text = &rem[deg_start..i];
            let degree = degree_text.parse::<i8>().ok();
            let mut octave: Option<i8> = Some(4);
            let mut octave_text = None;
            if rem.as_bytes().get(i) == Some(&b'_') {
                let oct_start = i + 1;
                let mut j = oct_start;
                if rem.as_bytes().get(j) == Some(&b'-') {
                    j += 1;
                }
                while rem.as_bytes().get(j).is_some_and(|b| b.is_ascii_digit()) {
                    j += 1;
                }
                if j > oct_start {
                    octave_text = Some(&rem[oct_start..j]);
                    octave = rem[oct_start..j]
                        .parse::<i8>()
                        .ok()
                        .filter(|o| (-2..=10).contains(o));
                    i = j;
                }
            }
            self.pos += i;
            let tok = self.push_token(SyntaxKind::DegreeLit, s, self.pos);
            // An unreadable degree or octave is reported rather than replaced by a default.
            if degree.is_none() {
                self.modal_error(
                    DiagCode::E0138,
                    tok.span,
                    format!("chord degree `{degree_text}` is out of range"),
                );
            }
            if let (None, Some(text)) = (octave, octave_text) {
                self.modal_error(
                    DiagCode::E0138,
                    tok.span,
                    format!("octave `{text}` is out of range; expected -2 to 10"),
                );
            }
            let (degree, octave) = (degree.unwrap_or(1), octave.unwrap_or(4));
            return Some(PitchAtom::ChordDegree {
                degree,
                accidental,
                octave,
                span: tok.span,
            });
        }

        // Scientific pitch: `[a-gA-G][#b]?-?[0-9]`
        if let Some(len) = scan_any_pitch_lit(rem) {
            let text = rem[..len].to_owned();
            if let Some(number) = spelled_pitch_number(&text) {
                self.pos += len;
                let tok = self.push_token(SyntaxKind::PitchLit, s, self.pos);
                let midi = self.checked_midi(number, &text, tok.span);
                return Some(PitchAtom::Scientific {
                    text,
                    midi,
                    span: tok.span,
                });
            }
        }
        None
    }

    fn try_parse_duration(&mut self) -> Option<DurationSpec> {
        if !self.remaining().starts_with(':') {
            return None;
        }
        let s = self.pos;
        let rem = &self.remaining()[1..];
        let mut i = 0;
        let bytes = rem.as_bytes();
        if bytes.is_empty() {
            return None;
        }
        // Digit runs (byte ranges within `rem`) still to be read as positive counts; reported
        // with E0138 when zero, missing or too large instead of silently becoming 1.
        let mut numbers: Vec<(&str, (usize, usize))> = Vec::new();
        let (mut numer, mut denom): (i64, i64) = match bytes[0] {
            b'w' => {
                i = 1;
                (4, 1)
            }
            b'h' => {
                i = 1;
                (2, 1)
            }
            b'q' => {
                i = 1;
                (1, 1)
            }
            b'e' => {
                i = 1;
                (1, 2)
            }
            b's' => {
                i = 1;
                (1, 4)
            }
            b't' => {
                i = 1;
                (1, 8)
            }
            b'0'..=b'9' => {
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let n = (0, i);
                if bytes.get(i) == Some(&b'/') {
                    i += 1;
                    let d_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    numbers.push(("duration denominator", (d_start, i)));
                }
                numbers.push(("duration", n));
                (1, 1)
            }
            _ => return None,
        };
        // Dotted durations: `.` -> *3/2, `..` -> *7/4
        if rem[i..].starts_with("..") {
            numer *= 7;
            denom *= 4;
            i += 2;
        } else if rem[i..].starts_with('.') {
            numer *= 3;
            denom *= 2;
            i += 1;
        }
        // Tuplet divisor: `/3`, `/5`, etc.
        if bytes.get(i) == Some(&b'/') {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                numbers.push(("tuplet divisor", (i + 1, j)));
                i = j;
            }
        }
        self.pos = s + 1 + i;
        let tok = self.push_token(SyntaxKind::DurationLit, s, self.pos);
        for (what, (a, b)) in numbers {
            let text = &rem[a..b];
            let value = match text.parse::<u16>() {
                Ok(0) => None,
                Ok(v) => Some(i64::from(v)),
                Err(_) => None,
            };
            match (what, value) {
                ("duration", Some(v)) => numer *= v,
                ("duration denominator" | "tuplet divisor", Some(v)) => denom *= v,
                _ => {
                    let found = if text.is_empty() { "nothing" } else { text };
                    self.modal_error(
                        DiagCode::E0138,
                        tok.span,
                        format!("{what} must be a whole number from 1 to 65535, found `{found}`"),
                    );
                }
            }
        }
        Some(DurationSpec {
            beats_numer: numer,
            beats_denom: denom,
            span: tok.span,
        })
    }

    // ========================================================================
    // Modal Drums Parser:
    // `drums { | kick: x . . . x . . . | snare: . . x . . . x . | * N }`
    // ========================================================================

    fn parse_drums_block(&mut self) -> Option<DrumsBlock> {
        let saved = std::mem::replace(&mut self.modal_errors_left, MODAL_ERROR_LIMIT);
        let out = self.parse_drums_block_inner();
        self.modal_errors_left = saved;
        out
    }

    fn parse_drums_block_inner(&mut self) -> Option<DrumsBlock> {
        self.consume_trivia();
        self.start_node(SyntaxKind::DrumsBlock);
        self.bump_normal(); // drums
        let open = self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut groups = Vec::new();
        loop {
            self.consume_trivia();
            if self.is_eof() || self.remaining().starts_with('}') || self.at_column0_decl(false) {
                break;
            }
            let group_start = self.pos as u32;
            let mut lanes = Vec::new();
            loop {
                self.consume_trivia();
                if self.is_eof()
                    || self.remaining().starts_with('}')
                    || self.remaining().starts_with('*')
                    || self.at_column0_decl(false)
                {
                    break;
                }
                if self.remaining().starts_with('|') {
                    let s = self.pos;
                    self.pos += 1;
                    self.push_token(SyntaxKind::Pipe, s, self.pos);
                    self.consume_inline_trivia();
                    // Trailing pipe before `*` or newline or `}`
                    if self.remaining().starts_with('*')
                        || self.remaining().starts_with('}')
                        || self.remaining().starts_with('\n')
                        || self.remaining().starts_with("\r\n")
                        || self.remaining().is_empty()
                    {
                        continue;
                    }
                }
                if let Some(lane) = self.parse_drum_lane() {
                    lanes.push(lane);
                } else {
                    break;
                }
            }
            let repeat = if self.eat_normal(SyntaxKind::Star).is_some() {
                self.expect_normal(SyntaxKind::IntLit, "drum repeat count")
                    .and_then(|t| self.parse_count(&t, "drum repeat count"))
                    .unwrap_or(1)
            } else {
                1
            };
            let group_end = self.pos as u32;
            if !lanes.is_empty() {
                groups.push(DrumGroup {
                    lanes,
                    repeat,
                    span: ByteSpan {
                        start: group_start,
                        end: group_end,
                    },
                });
            } else {
                break;
            }
        }
        self.expect_closer(SyntaxKind::RBrace, &open);
        let span = self.finish_node();
        for group in &groups {
            let bars = group.bar_count();
            for lane in &group.lanes {
                let own = lane.barlines.len() + 1;
                if own != bars {
                    self.modal_error(
                        DiagCode::E0148,
                        lane.span,
                        format!(
                            "drum lane `{}` has {own} bar{} but its group has {bars}; give every lane in the group the same number of bars",
                            lane.name.name,
                            if own == 1 { "" } else { "s" }
                        ),
                    );
                }
            }
        }
        Some(DrumsBlock { groups, span })
    }

    fn parse_drum_lane(&mut self) -> Option<DrumLane> {
        self.consume_inline_trivia();
        let rem = self.remaining();
        if rem.is_empty() || !is_ident_start(rem.as_bytes()[0]) {
            return None;
        }
        self.start_node(SyntaxKind::DrumLane);
        let name_s = self.pos;
        while self.pos < self.src.len() && is_ident_continue(self.src.as_bytes()[self.pos]) {
            self.pos += 1;
        }
        let name_tok = self.push_token(SyntaxKind::Ident, name_s, self.pos);
        let name = Ident {
            name: name_tok.text,
            span: name_tok.span,
        };
        self.consume_inline_trivia();
        if self.remaining().starts_with(':') {
            let cs = self.pos;
            self.pos += 1;
            self.push_token(SyntaxKind::Colon, cs, self.pos);
        } else {
            let p = self.pos as u32;
            self.modal_error(
                DiagCode::E0112,
                ByteSpan { start: p, end: p },
                "expected `:` after drum lane name",
            );
        }
        let mut steps = Vec::new();
        let mut barlines = Vec::new();
        let mut step_annotations = Vec::new();
        loop {
            self.consume_inline_trivia();
            let rem = self.remaining();
            if rem.starts_with('|') && !steps.is_empty() && self.barline_continues_lane() {
                let ps = self.pos;
                self.pos += 1;
                self.push_token(SyntaxKind::Pipe, ps, self.pos);
                if barlines.last() != Some(&steps.len()) {
                    barlines.push(steps.len());
                }
                continue;
            }
            if rem.is_empty()
                || rem.starts_with('|')
                || rem.starts_with('}')
                || rem.starts_with('*')
                || rem.starts_with('\n')
                || rem.starts_with("\r\n")
            {
                break;
            }
            let b = rem.as_bytes()[0];
            let step = match b {
                b'x' => Some(DrumStepKind::Hit),
                b'X' => Some(DrumStepKind::Accent),
                b'o' | b'O' => Some(DrumStepKind::Open),
                b'g' | b'G' => Some(DrumStepKind::Ghost),
                b'.' | b'-' => Some(DrumStepKind::Rest),
                _ => None,
            };
            if let Some(kind) = step {
                let ss = self.pos;
                let annotated = rem.as_bytes().get(1) == Some(&b'@');
                if annotated {
                    self.start_node(SyntaxKind::DrumStep);
                }
                self.pos += 1;
                let tok = self.push_token(SyntaxKind::DrumStepLit, ss, self.pos);
                if annotated {
                    let mut anns = Vec::new();
                    while self.remaining().starts_with('@') {
                        if let Some(ann) = self.parse_note_annotation() {
                            anns.push(ann);
                        }
                    }
                    self.finish_node();
                    if !anns.is_empty() {
                        step_annotations.push((steps.len(), anns));
                    }
                }
                steps.push((kind, tok.span));
            } else {
                let ss = self.pos;
                self.pos += rem.chars().next().map_or(1, |c| c.len_utf8());
                let tok = self.push_token(SyntaxKind::ErrorToken, ss, self.pos);
                self.modal_error(
                    DiagCode::E0112,
                    tok.span,
                    format!(
                        "invalid drum step `{}`; expected `x`, `X`, `o`, `g`, or `.`",
                        tok.text
                    ),
                );
            }
        }
        let span = self.finish_node();
        Some(DrumLane {
            name,
            steps,
            span,
            barlines,
            step_annotations,
        })
    }

    /// Whether the `|` at the cursor, inside a drum lane, is a barline of that lane
    /// (more steps follow on the line) rather than the end of its row (the line, the
    /// group or the block ends, or another lane `name:` starts).
    fn barline_continues_lane(&self) -> bool {
        let rest = &self.remaining()[1..];
        let rest = rest.trim_start_matches([' ', '\t']);
        let Some(&first) = rest.as_bytes().first() else {
            return false;
        };
        if !matches!(first, b'x' | b'X' | b'o' | b'O' | b'g' | b'G' | b'.' | b'-') {
            return false;
        }
        // `open_hat:` or `ghost :` starts another lane.
        let word = rest.bytes().take_while(|b| is_ident_continue(*b)).count();
        let after = rest[word..].trim_start_matches([' ', '\t']);
        !(word > 0 && after.starts_with(':'))
    }

    // ========================================================================
    // Track, Bus, Automate, Gate
    // ========================================================================

    fn parse_optional_gain_at(&mut self) -> Option<Expr> {
        self.eat_normal(SyntaxKind::At)?;
        self.parse_additive_expr()
    }

    fn parse_optional_track_bus_props(&mut self) -> (Option<Expr>, Option<Expr>) {
        let mut pan = None;
        let mut sends = None;
        loop {
            let has_comma = self.eat_normal(SyntaxKind::Comma).is_some();
            let has_with = if !has_comma {
                self.eat_normal(SyntaxKind::KwWith).is_some()
            } else {
                false
            };
            if !has_comma && !has_with && self.peek_is_newline_before_token() {
                break;
            }
            let Some((_, txt, _, after)) = self.peek_normal() else {
                break;
            };
            if txt != "pan" && txt != "sends" {
                break;
            }
            // Verify `=` follows `pan` or `sends`
            let mut p = after;
            let bytes = self.src.as_bytes();
            while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if bytes.get(p) != Some(&b'=') || bytes.get(p + 1) == Some(&b'=') {
                break;
            }
            let key = self.expect_ident_or_kw("track property").unwrap();
            self.expect_normal(SyntaxKind::Eq, "`=`");
            if let Some(val) = self.parse_expr() {
                if key.name == "pan" {
                    pan = Some(val);
                } else {
                    sends = Some(val);
                }
            }
        }
        (pan, sends)
    }

    fn parse_track_decl(&mut self, is_pub: bool) -> Option<TrackDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::TrackDecl);
        self.bump_normal(); // track
        let name = self.expect_binding_name("track name")?;
        self.expect_normal(SyntaxKind::Eq, "`=`")?;

        let mut stages = Vec::new();
        stages.push(self.parse_stage_expr()?);
        while self.eat_normal(SyntaxKind::Arrow).is_some() {
            stages.push(self.parse_stage_expr()?);
        }
        let gain_db = self.parse_optional_gain_at();
        let (pan, sends) = self.parse_optional_track_bus_props();
        let span = self.finish_node();

        if stages.len() < 2 {
            self.error(
                DiagCode::E0113,
                span,
                "track declaration requires at least `<device> -> <bus>`",
            );
            return None;
        }
        let bus_expr = stages.pop().unwrap();
        let output_bus = match bus_expr.kind {
            ExprKind::Ident(b) => Ident {
                name: b,
                span: bus_expr.span,
            },
            _ => {
                self.error(DiagCode::E0113, bus_expr.span, "expected target bus name");
                Ident {
                    name: "master".to_owned(),
                    span: bus_expr.span,
                }
            }
        };

        let (part, device, inserts) = match stages.len() {
            1 => (None, stages.remove(0), Vec::new()),
            2 => {
                let first = stages.remove(0);
                let second = stages.remove(0);
                let second_is_fx_list = matches!(second.kind, ExprKind::List(_));
                if second_is_fx_list {
                    let fx = unwrap_fx_list(second);
                    (None, first, fx)
                } else if let ExprKind::Ident(part_name) = first.kind {
                    (
                        Some(Ident {
                            name: part_name,
                            span: first.span,
                        }),
                        second,
                        Vec::new(),
                    )
                } else {
                    (None, first, vec![second])
                }
            }
            _ => {
                let first = stages.remove(0);
                if let ExprKind::Ident(part_name) = first.kind {
                    let second = stages.remove(0);
                    let mut fx = Vec::new();
                    for s in stages {
                        fx.extend(unwrap_fx_list(s));
                    }
                    (
                        Some(Ident {
                            name: part_name,
                            span: first.span,
                        }),
                        second,
                        fx,
                    )
                } else {
                    let mut fx = Vec::new();
                    for s in stages {
                        fx.extend(unwrap_fx_list(s));
                    }
                    (None, first, fx)
                }
            }
        };

        Some(TrackDecl {
            is_pub,
            name,
            part,
            device,
            inserts,
            output_bus,
            gain_db,
            pan,
            sends,
            span,
        })
    }

    fn parse_bus_decl(&mut self, is_pub: bool) -> Option<BusDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::BusDecl);
        self.bump_normal(); // bus
        let name = self.expect_binding_name("bus name")?;
        self.expect_normal(SyntaxKind::Eq, "`=`")?;

        let mut stages = Vec::new();
        // `bus x = -> master` has an output and no inserts.
        let bare_output = self.peek_normal_kind() == Some(SyntaxKind::Arrow);
        if !bare_output
            && self.peek_normal_kind() != Some(SyntaxKind::At)
            && let Some(expr) = self.parse_stage_expr()
        {
            stages.push(expr);
        }
        while self.eat_normal(SyntaxKind::Arrow).is_some() {
            if let Some(expr) = self.parse_stage_expr() {
                stages.push(expr);
            }
        }
        let gain_db = self.parse_optional_gain_at();
        let (pan, sends) = self.parse_optional_track_bus_props();
        let span = self.finish_node();

        let mut output_bus = None;
        let mut inserts = Vec::new();
        if stages.len() >= 2 || bare_output {
            if let Some(last) = stages.pop_if(|s| matches!(s.kind, ExprKind::Ident(_)))
                && let ExprKind::Ident(b) = last.kind
            {
                output_bus = Some(Ident {
                    name: b,
                    span: last.span,
                });
            }
            for s in stages {
                inserts.extend(unwrap_fx_list(s));
            }
        } else if stages.len() == 1 {
            let only = stages.remove(0);
            inserts = unwrap_fx_list(only);
        }

        Some(BusDecl {
            is_pub,
            name,
            inserts,
            output_bus,
            gain_db,
            pan,
            sends,
            span,
        })
    }

    fn parse_automate_decl(&mut self) -> Option<AutomateDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::AutomateDecl);
        self.bump_normal(); // automate
        let mut target_path = Vec::new();
        target_path.push(self.expect_ident_or_kw("automation target")?);
        while self.eat_normal(SyntaxKind::Dot).is_some() {
            target_path.push(self.expect_ident_or_kw("parameter name")?);
        }
        let (section, bars) = if self.eat_normal(SyntaxKind::KwIn).is_some() {
            let sec = self.parse_section_ref();
            let b = self.parse_bar_range_brackets();
            (sec, b)
        } else {
            (None, None)
        };
        let body = if self.eat_normal(SyntaxKind::Eq).is_some() {
            let expr = self.parse_expr()?;
            self.eat_normal(SyntaxKind::Semi);
            AutomateBody::Curve(expr)
        } else {
            self.expect_normal(SyntaxKind::Colon, "`:` or `=`")?;
            let from = self.parse_additive_expr()?;
            self.expect_normal(SyntaxKind::Arrow, "`->`")?;
            let to = self.parse_additive_expr()?;
            let shape = self.parse_ramp_shape();
            AutomateBody::Ramp { from, to, shape }
        };
        let span = self.finish_node();
        Some(AutomateDecl {
            target_path,
            section,
            bars,
            body,
            span,
        })
    }

    /// Optional shape word after an `automate` ramp: `linear`, `smooth`, `step`,
    /// or `smooth_step`. `step` and `smooth_step` are read by position, so they
    /// stay usable as ordinary names elsewhere.
    fn parse_ramp_shape(&mut self) -> RampShape {
        if self.eat_normal(SyntaxKind::KwSmooth).is_some() {
            return RampShape::Smooth;
        }
        if self.eat_normal(SyntaxKind::KwLinear).is_some() {
            return RampShape::Linear;
        }
        // A shape word shares the ramp's line; a name on a later line starts the next item.
        if !self.peek_is_newline_before_token() {
            match self.peek_normal() {
                Some((SyntaxKind::Ident, "step", _, _)) => {
                    self.bump_normal();
                    return RampShape::Step;
                }
                Some((SyntaxKind::Ident, "smooth_step", _, _)) => {
                    self.bump_normal();
                    return RampShape::SmoothStep;
                }
                _ => {}
            }
        }
        RampShape::Linear
    }

    fn parse_mute_decl(&mut self) -> Option<MuteDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::MuteDecl);
        self.bump_normal(); // mute
        let mut targets: Vec<Vec<Ident>> = Vec::new();
        if self.eat_normal(SyntaxKind::LBracket).is_some() {
            loop {
                if self.peek_normal_kind() == Some(SyntaxKind::RBracket)
                    || self.peek_normal().is_none()
                {
                    break;
                }
                let mut path = Vec::new();
                path.push(self.expect_ident_or_kw("mute target")?);
                while self.eat_normal(SyntaxKind::Dot).is_some() {
                    path.push(self.expect_ident_or_kw("mute sub-target")?);
                }
                targets.push(path);
                if self.eat_normal(SyntaxKind::Comma).is_none() {
                    break;
                }
            }
            self.expect_normal(SyntaxKind::RBracket, "`]`");
        } else {
            let mut path = Vec::new();
            path.push(self.expect_ident_or_kw("mute target")?);
            while self.eat_normal(SyntaxKind::Dot).is_some() {
                path.push(self.expect_ident_or_kw("mute sub-target")?);
            }
            targets.push(path);
        }
        // Expect contextual `during` keyword (or `in` / `=`)
        if let Some((SyntaxKind::Ident, "during", _, _)) = self.peek_normal() {
            self.bump_normal();
        } else if self.eat_normal(SyntaxKind::KwIn).is_some()
            || self.eat_normal(SyntaxKind::Eq).is_some()
        {
            // accepted alternate connector
        } else {
            let pos = self.pos as u32;
            self.error(
                DiagCode::E0101,
                ByteSpan {
                    start: pos,
                    end: pos,
                },
                "expected `during` after `mute` targets",
            );
        }
        let window = self.parse_expr()?;
        self.eat_normal(SyntaxKind::Semi);
        let span = self.finish_node();
        Some(MuteDecl {
            targets,
            window,
            span,
        })
    }

    fn parse_check_decl(&mut self) -> Option<CheckDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::CheckDecl);
        self.bump_normal(); // check

        // Disambiguate `check <target>: rules...` vs `check <bool_expr> [, <message>]`
        let is_target_rules = if let Some((kind, _, _, after_ident)) = self.peek_normal() {
            if kind == SyntaxKind::Ident || kind.is_keyword() {
                let mut p = after_ident;
                let bytes = self.src.as_bytes();
                while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                bytes.get(p) == Some(&b':')
            } else {
                false
            }
        } else {
            false
        };

        let kind = if is_target_rules {
            let target = self.expect_ident_or_kw("check target")?;
            self.expect_normal(SyntaxKind::Colon, "`:`")?;
            let rules = self.parse_check_rules_list();
            CheckKind::Rules { target, rules }
        } else {
            let expr = self.parse_expr()?;
            let message = if self.eat_normal(SyntaxKind::Comma).is_some() {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.eat_normal(SyntaxKind::Semi);
            CheckKind::Assert { expr, message }
        };

        let span = self.finish_node();
        Some(CheckDecl { kind, span })
    }

    fn parse_check_rules_list(&mut self) -> Vec<CheckRuleAst> {
        let mut rules = Vec::new();
        while let Some(name) = self.expect_ident_or_kw("check rule name") {
            let args = if self.peek_normal_kind() == Some(SyntaxKind::LParen) {
                self.parse_check_rule_args()
            } else {
                Vec::new()
            };
            let end = self.pos as u32;
            rules.push(CheckRuleAst {
                span: ByteSpan {
                    start: name.span.start,
                    end,
                },
                name,
                args,
            });
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        rules
    }

    fn parse_legacy_gate_decl(&mut self) -> Option<CheckDecl> {
        self.consume_trivia();
        self.start_node(SyntaxKind::GateDecl);
        let kw = self.bump_normal()?; // gate
        self.error(
            DiagCode::E0120,
            kw.span,
            "verification declarations use `check`, not `gate` — `gate` is reserved for DSP `note.gate` and `fx.gate`",
        );
        let target = self.expect_ident_or_kw("check target")?;
        let rules = if self.eat_normal(SyntaxKind::Colon).is_some() {
            self.parse_check_rules_list()
        } else {
            Vec::new()
        };
        let span = self.finish_node();
        Some(CheckDecl {
            kind: CheckKind::Rules { target, rules },
            span,
        })
    }

    // ========================================================================
    // Expressions
    // ========================================================================

    fn parse_interpolation(&mut self) -> Option<Expr> {
        self.start_node(SyntaxKind::Interpolation);
        let s = self.pos;
        self.pos += 2; // #{
        let open = self.push_token(SyntaxKind::HashLBrace, s, self.pos);
        let expr = self.with_nl(false, Self::parse_expr);
        if expr.is_some() {
            self.expect_closer(SyntaxKind::RBrace, &open);
        } else {
            // Already reported; skip the rest of the interpolation on this line.
            while let Some((kind, _, _, _)) = self.peek_normal() {
                if self.peek_is_newline_before_token() {
                    break;
                }
                self.bump_normal();
                if kind == SyntaxKind::RBrace {
                    break;
                }
            }
        }
        self.finish_node();
        expr
    }

    /// Parses a single pipeline stage (stops before `->` and `@`).
    fn parse_stage_expr(&mut self) -> Option<Expr> {
        self.parse_postfix_expr()
    }

    fn parse_expr(&mut self) -> Option<Expr> {
        self.nested(Self::parse_send_expr)
    }

    /// Runs one level of expression nesting under the depth guard, and closes any CST nodes
    /// a failed sub-parse left open so later items are not nested under it.
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Option<Expr>) -> Option<Expr> {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            if !self.too_deep {
                let p = self.peek_non_trivia_pos();
                let end = self.peek_normal().map_or(p, |(_, _, _, e)| e);
                self.error(
                    DiagCode::E0140,
                    ByteSpan {
                        start: p as u32,
                        end: end as u32,
                    },
                    format!("expression nesting exceeds {MAX_EXPR_DEPTH} levels"),
                );
                self.too_deep = true;
            }
            return None;
        }
        self.expr_depth += 1;
        let stack_depth = self.stack.len();
        let outer = std::mem::take(&mut self.tree_depth);
        let out = f(self);
        self.tree_depth = outer.max(self.tree_depth + 1);
        self.unwind_to(stack_depth);
        self.expr_depth -= 1;
        out
    }

    /// Parses one operand of a chain and returns it with the depth of its tree.
    fn operand(&mut self, f: impl FnOnce(&mut Self) -> Option<Expr>) -> Option<(Expr, u32)> {
        let outer = std::mem::take(&mut self.tree_depth);
        let out = f(self);
        let depth = std::mem::replace(&mut self.tree_depth, outer);
        out.map(|e| (e, depth))
    }

    /// Records that the chain being parsed has grown to `depth` levels. Past
    /// `MAX_TREE_DEPTH` this reports E0150 once at `at` (the operator) and returns false;
    /// the caller then stops the chain and leaves the rest to statement recovery.
    fn chain_depth_ok(&mut self, depth: u32, at: ByteSpan) -> bool {
        if depth <= MAX_TREE_DEPTH {
            return true;
        }
        if !self.too_deep {
            self.error(
                DiagCode::E0150,
                at,
                format!(
                    "expression chains more than {MAX_TREE_DEPTH} operators or calls; split it into multiple `let` bindings"
                ),
            );
            self.too_deep = true;
        }
        false
    }

    /// Ends a chain whose tree is `depth` levels deep.
    fn end_chain(&mut self, depth: u32) {
        self.tree_depth = self.tree_depth.max(depth);
    }

    /// A left-associative chain of `operand (op operand)*`, where `op_of` maps the next
    /// infix token to its operator.
    fn binary_chain(
        &mut self,
        operand: fn(&mut Self) -> Option<Expr>,
        op_of: fn(SyntaxKind) -> Option<BinaryOp>,
    ) -> Option<Expr> {
        let (mut lhs, mut depth) = self.operand(operand)?;
        while let Some(op) = self.peek_infix_kind().and_then(op_of) {
            let (_, _, start, end) = self.peek_normal()?;
            let at = ByteSpan {
                start: start as u32,
                end: end as u32,
            };
            if !self.chain_depth_ok(depth + 1, at) {
                break;
            }
            self.bump_normal();
            let Some((rhs, rhs_depth)) = self.operand(operand) else {
                self.end_chain(depth);
                return None;
            };
            depth = depth.max(rhs_depth) + 1;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        self.end_chain(depth);
        Some(lhs)
    }

    fn unwind_to(&mut self, depth: usize) {
        while self.stack.len() > depth {
            self.finish_node();
        }
    }

    fn parse_send_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_range_expr()?;
        if self.eat_infix(SyntaxKind::At) {
            let rhs = self.parse_range_expr()?;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::SendAt,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Some(lhs)
    }

    fn parse_range_expr(&mut self) -> Option<Expr> {
        // A prefix comparison (`< -1.0dBTP`, `> 0.95`) is only meaningful as a check-rule
        // argument (see `parse_arg_value`). Anywhere else it is reported, and still parsed
        // so the rest of the expression does not cascade.
        if let Some(op) = prefix_cmp_op(self.peek_normal_kind()) {
            let tok = self.bump_normal()?;
            let rhs = self.parse_or_expr()?;
            let span = ByteSpan {
                start: tok.span.start,
                end: rhs.span.end,
            };
            self.error(
                DiagCode::E0135,
                span,
                format!(
                    "comparator `{} ...` is only valid as a check-rule argument, for example `check master: true_peak(< -1dBTP)`",
                    tok.text
                ),
            );
            return Some(Expr {
                kind: ExprKind::PrefixCmp {
                    op,
                    rhs: Box::new(rhs),
                },
                span,
            });
        }
        let mut lhs = self.parse_or_expr()?;
        if self.eat_infix(SyntaxKind::DotDot) {
            let rhs = self.parse_or_expr()?;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Range,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        } else if self.eat_normal(SyntaxKind::Arrow).is_some() {
            let rhs = self.parse_or_expr()?;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Arrow,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Some(lhs)
    }

    fn parse_or_expr(&mut self) -> Option<Expr> {
        self.binary_chain(Self::parse_and_expr, |k| {
            (k == SyntaxKind::PipePipe).then_some(BinaryOp::Or)
        })
    }

    fn parse_and_expr(&mut self) -> Option<Expr> {
        self.binary_chain(Self::parse_comparison_expr, |k| {
            (k == SyntaxKind::AmpAmp).then_some(BinaryOp::And)
        })
    }

    fn parse_comparison_expr(&mut self) -> Option<Expr> {
        self.binary_chain(Self::parse_additive_expr, |k| match k {
            SyntaxKind::EqEq => Some(BinaryOp::Eq),
            SyntaxKind::NotEq => Some(BinaryOp::NotEq),
            SyntaxKind::Lt => Some(BinaryOp::Lt),
            SyntaxKind::LtEq => Some(BinaryOp::LtEq),
            SyntaxKind::Gt => Some(BinaryOp::Gt),
            SyntaxKind::GtEq => Some(BinaryOp::GtEq),
            _ => None,
        })
    }

    fn parse_additive_expr(&mut self) -> Option<Expr> {
        self.binary_chain(Self::parse_mul_expr, |k| match k {
            SyntaxKind::Plus => Some(BinaryOp::Add),
            SyntaxKind::Minus => Some(BinaryOp::Sub),
            _ => None,
        })
    }

    fn parse_mul_expr(&mut self) -> Option<Expr> {
        self.binary_chain(Self::parse_unary_expr, |k| match k {
            SyntaxKind::Star => Some(BinaryOp::Mul),
            SyntaxKind::Slash => Some(BinaryOp::Div),
            SyntaxKind::Percent => Some(BinaryOp::Mod),
            _ => None,
        })
    }

    fn parse_unary_expr(&mut self) -> Option<Expr> {
        if matches!(
            self.peek_normal_kind(),
            Some(SyntaxKind::Minus | SyntaxKind::Plus | SyntaxKind::Bang)
        ) {
            self.nested(Self::parse_unary_expr_inner)
        } else {
            self.parse_postfix_expr()
        }
    }

    fn parse_unary_expr_inner(&mut self) -> Option<Expr> {
        match self.peek_normal_kind() {
            Some(SyntaxKind::Minus) => {
                let tok = self.bump_normal()?;
                let inner = self.parse_unary_expr()?;
                let span = ByteSpan {
                    start: tok.span.start,
                    end: inner.span.end,
                };
                Some(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            Some(SyntaxKind::Plus) => {
                let tok = self.bump_normal()?;
                let inner = self.parse_unary_expr()?;
                let span = ByteSpan {
                    start: tok.span.start,
                    end: inner.span.end,
                };
                Some(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Pos,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            Some(SyntaxKind::Bang) => {
                let tok = self.bump_normal()?;
                let inner = self.parse_unary_expr()?;
                let span = ByteSpan {
                    start: tok.span.start,
                    end: inner.span.end,
                };
                Some(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            _ => self.parse_postfix_expr(),
        }
    }

    fn parse_postfix_expr(&mut self) -> Option<Expr> {
        let (mut expr, mut depth) = self.operand(Self::parse_primary_expr)?;
        loop {
            let link = match self.peek_normal() {
                Some((SyntaxKind::Dot, ..)) => true,
                Some((SyntaxKind::LParen | SyntaxKind::LBracket, ..)) => {
                    !self.peek_is_newline_before_token()
                }
                _ => false,
            };
            if !link {
                break;
            }
            let (_, _, start, end) = self.peek_normal()?;
            let at = ByteSpan {
                start: start as u32,
                end: end as u32,
            };
            if !self.chain_depth_ok(depth + 1, at) {
                break;
            }
            // The arguments and the index are nested expressions; their depth comes back
            // in `tree_depth`.
            let outer = std::mem::take(&mut self.tree_depth);
            let next = self.parse_postfix_link(expr);
            let inner = std::mem::replace(&mut self.tree_depth, outer);
            let Some(next) = next else {
                self.end_chain(depth);
                return None;
            };
            depth = depth.max(inner) + 1;
            expr = next;
        }
        self.end_chain(depth);
        Some(expr)
    }

    /// One `.field`, `(args)` or `[index]` applied to `expr`.
    fn parse_postfix_link(&mut self, expr: Expr) -> Option<Expr> {
        if self.eat_normal(SyntaxKind::Dot).is_some() {
            let field = self.expect_label("field name")?;
            let span = ByteSpan {
                start: expr.span.start,
                end: field.span.end,
            };
            Some(Expr {
                kind: ExprKind::Field {
                    base: Box::new(expr),
                    field,
                },
                span,
            })
        } else if self.peek_normal_kind() == Some(SyntaxKind::LParen) {
            let args = self.parse_call_args();
            let span = ByteSpan {
                start: expr.span.start,
                end: self.pos as u32,
            };
            Some(Expr {
                kind: ExprKind::Call {
                    callee: Box::new(expr),
                    args,
                },
                span,
            })
        } else {
            let open = self.bump_normal()?; // [
            let (index, close) = self.with_nl(false, |p| {
                let index = p.parse_expr();
                let close = p.expect_closer(SyntaxKind::RBracket, &open);
                (index, close)
            });
            let index = index?;
            let span = ByteSpan {
                start: expr.span.start,
                end: close.map_or(self.pos as u32, |c| c.span.end),
            };
            Some(Expr {
                kind: ExprKind::Index {
                    base: Box::new(expr),
                    index: Box::new(index),
                },
                span,
            })
        }
    }

    fn parse_call_args(&mut self) -> Vec<CallArg> {
        self.with_nl(false, Self::parse_call_args_inner)
    }

    /// Parses the argument list of a check rule, where an argument may be a prefix
    /// comparator such as `< -1dBTP` or `> 0.95`.
    fn parse_check_rule_args(&mut self) -> Vec<CallArg> {
        self.allow_prefix_cmp = true;
        self.parse_call_args()
    }

    /// One argument value; in a check-rule argument list a leading comparator makes a
    /// `PrefixCmp`.
    fn parse_arg_value(&mut self, allow_prefix_cmp: bool) -> Option<Expr> {
        if allow_prefix_cmp && let Some(op) = prefix_cmp_op(self.peek_normal_kind()) {
            let tok = self.bump_normal()?;
            let rhs = self.parse_or_expr()?;
            return Some(Expr {
                span: ByteSpan {
                    start: tok.span.start,
                    end: rhs.span.end,
                },
                kind: ExprKind::PrefixCmp {
                    op,
                    rhs: Box::new(rhs),
                },
            });
        }
        self.parse_expr()
    }

    fn parse_call_args_inner(&mut self) -> Vec<CallArg> {
        // Only this list's own arguments may be prefix comparators, not nested calls.
        let allow_prefix_cmp = std::mem::take(&mut self.allow_prefix_cmp);
        let mut args = Vec::new();
        self.consume_trivia();
        self.start_node(SyntaxKind::ArgList);
        let Some(open) = self.expect_normal(SyntaxKind::LParen, "`(`") else {
            self.finish_node();
            return args;
        };
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RParen) || self.peek_normal().is_none() {
                break;
            }
            self.consume_trivia();
            self.start_node(SyntaxKind::Arg);
            // Check for named argument `<ident> = <expr>`
            let named = if let Some((kind, _, _, after_ident)) = self.peek_normal() {
                if kind == SyntaxKind::Ident || kind == SyntaxKind::PitchLit || kind.is_keyword() {
                    let mut p = after_ident;
                    let bytes = self.src.as_bytes();
                    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
                        p += 1;
                    }
                    bytes.get(p) == Some(&b'=')
                        && bytes.get(p + 1) != Some(&b'=')
                        && bytes.get(p + 1) != Some(&b'>')
                } else {
                    false
                }
            } else {
                false
            };

            let arg = if named {
                let name = self.expect_label("argument name");
                self.expect_normal(SyntaxKind::Eq, "`=`");
                let value = self.parse_arg_value(allow_prefix_cmp);
                let span = self.finish_node();
                value.map(|v| CallArg {
                    name,
                    value: v,
                    span,
                })
            } else {
                let value = self.parse_arg_value(allow_prefix_cmp);
                let span = self.finish_node();
                value.map(|v| CallArg {
                    name: None,
                    value: v,
                    span,
                })
            };

            if let Some(a) = arg {
                // Support space-separated modifier idiom like `strum(down 4ms)`!
                let is_direction_word = a.name.is_none()
                    && matches!(&a.value.kind, ExprKind::Ident(s) if s == "down" || s == "up");
                args.push(a);
                if is_direction_word
                    && !matches!(
                        self.peek_normal_kind(),
                        Some(SyntaxKind::Comma | SyntaxKind::RParen) | None
                    )
                    && let Some(extra) = self.parse_expr()
                {
                    let sp = extra.span;
                    args.push(CallArg {
                        name: None,
                        value: extra,
                        span: sp,
                    });
                }
            } else {
                break;
            }
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        self.expect_closer(SyntaxKind::RParen, &open);
        self.finish_node();
        args
    }

    fn parse_primary_expr(&mut self) -> Option<Expr> {
        let Some((kind, _, _, _)) = self.peek_normal() else {
            if self.eof_error_already_reported() {
                return None;
            }
            let p = self.src.len() as u32;
            self.error(
                DiagCode::E0114,
                ByteSpan { start: p, end: p },
                "expected expression, found end of file",
            );
            return None;
        };
        match kind {
            SyntaxKind::IntLit | SyntaxKind::FloatLit => {
                let tok = self.bump_normal()?;
                let val = tok.text.replace('_', "").parse::<f64>().unwrap_or(0.0);
                Some(Expr {
                    kind: ExprKind::Number {
                        value: val,
                        unit: UnitSuffix::None,
                        raw: tok.text,
                    },
                    span: tok.span,
                })
            }
            SyntaxKind::UnitLit => {
                let tok = self.bump_normal()?;
                let (value, unit) = parse_number_with_unit(&tok.text);
                Some(Expr {
                    kind: ExprKind::Number {
                        value,
                        unit,
                        raw: tok.text,
                    },
                    span: tok.span,
                })
            }
            SyntaxKind::KwTrue => {
                let tok = self.bump_normal()?;
                Some(Expr {
                    kind: ExprKind::Bool(true),
                    span: tok.span,
                })
            }
            SyntaxKind::KwFalse => {
                let tok = self.bump_normal()?;
                Some(Expr {
                    kind: ExprKind::Bool(false),
                    span: tok.span,
                })
            }
            SyntaxKind::StringLit => {
                let tok = self.bump_normal()?;
                Some(Expr {
                    kind: ExprKind::StringLit(unquote_string(&tok.text)),
                    span: tok.span,
                })
            }
            SyntaxKind::PitchLit => {
                let tok = self.bump_normal()?;
                // The lexer only produces well-formed spellings, so the number always exists.
                let number = spelled_pitch_number(&tok.text).unwrap_or(60);
                let midi = self.checked_midi(number, &tok.text, tok.span);
                Some(Expr {
                    kind: ExprKind::PitchLit {
                        text: tok.text,
                        midi,
                    },
                    span: tok.span,
                })
            }
            SyntaxKind::KwScore => {
                // `score { ... }` -> first-class Pattern expression; otherwise ident `score`
                let (_, _, _, after_kw) = self.peek_normal()?;
                let next_after = self.peek_non_trivia_from(after_kw);
                if self.src.as_bytes().get(next_after) == Some(&b'{') {
                    let blk = self.parse_score_block()?;
                    let span = blk.span;
                    Some(Expr {
                        kind: ExprKind::Score(blk),
                        span,
                    })
                } else {
                    let tok = self.bump_normal()?;
                    Some(Expr {
                        kind: ExprKind::Ident(tok.text),
                        span: tok.span,
                    })
                }
            }
            SyntaxKind::KwDrums => {
                // `drums { ... }` -> first-class Pattern expression; `drums(...)` -> function call
                let (_, _, _, after_kw) = self.peek_normal()?;
                let next_after = self.peek_non_trivia_from(after_kw);
                if self.src.as_bytes().get(next_after) == Some(&b'{') {
                    let blk = self.parse_drums_block()?;
                    let span = blk.span;
                    Some(Expr {
                        kind: ExprKind::Drums(blk),
                        span,
                    })
                } else {
                    let tok = self.bump_normal()?;
                    Some(Expr {
                        kind: ExprKind::Ident(tok.text),
                        span: tok.span,
                    })
                }
            }
            SyntaxKind::KwFn => {
                self.consume_trivia();
                self.start_node(SyntaxKind::LambdaExpr);
                self.bump_normal(); // fn
                let params = self.parse_param_list();
                let body = if self.eat_normal(SyntaxKind::FatArrow).is_some() {
                    self.parse_expr()?
                } else {
                    self.nested(Self::parse_primary_expr)?
                };
                let span = self.finish_node();
                Some(Expr {
                    kind: ExprKind::Lambda {
                        params: params.into(),
                        body: Arc::new(body),
                    },
                    span,
                })
            }
            SyntaxKind::Pipe | SyntaxKind::PipePipe => {
                self.consume_trivia();
                self.start_node(SyntaxKind::LambdaExpr);
                let mut params = Vec::new();
                if self.eat_normal(SyntaxKind::PipePipe).is_none() {
                    self.bump_normal(); // |
                    while self.peek_normal_kind() != Some(SyntaxKind::Pipe)
                        && self.peek_normal().is_some()
                    {
                        let Some(name) = self.expect_binding_name("lambda parameter name") else {
                            break;
                        };
                        let ty = if self.eat_normal(SyntaxKind::Colon).is_some() {
                            self.parse_type_ref()
                        } else {
                            None
                        };
                        let default = if self.eat_normal(SyntaxKind::Eq).is_some() {
                            self.parse_expr()
                        } else {
                            None
                        };
                        let pspan = name.span;
                        params.push(ParamDecl {
                            name,
                            ty,
                            default,
                            span: pspan,
                        });
                        if self.eat_normal(SyntaxKind::Comma).is_none() {
                            break;
                        }
                    }
                    self.expect_normal(SyntaxKind::Pipe, "`|`");
                }
                let body = self.parse_expr()?;
                let span = self.finish_node();
                Some(Expr {
                    kind: ExprKind::Lambda {
                        params: params.into(),
                        body: Arc::new(body),
                    },
                    span,
                })
            }
            // Every contextual keyword (see `is_reserved_keyword`) is a name here.
            SyntaxKind::Ident
            | SyntaxKind::KwPiece
            | SyntaxKind::KwUse
            | SyntaxKind::KwAsset
            | SyntaxKind::KwPub
            | SyntaxKind::KwOverride
            | SyntaxKind::KwAutomate
            | SyntaxKind::KwGate
            | SyntaxKind::KwCheck
            | SyntaxKind::KwPickup
            | SyntaxKind::KwOut
            | SyntaxKind::KwKey
            | SyntaxKind::KwMeter
            | SyntaxKind::KwTempo
            | SyntaxKind::KwRamp
            | SyntaxKind::KwSmooth
            | SyntaxKind::KwLinear
            | SyntaxKind::KwPart
            | SyntaxKind::KwTrack
            | SyntaxKind::KwBus
            | SyntaxKind::KwBars
            | SyntaxKind::KwLyrics
            | SyntaxKind::KwForm
            | SyntaxKind::KwHarmony
            | SyntaxKind::KwMute
            | SyntaxKind::KwPatch => {
                let tok = self.bump_normal()?;
                Some(Expr {
                    kind: ExprKind::Ident(tok.text),
                    span: tok.span,
                })
            }
            SyntaxKind::LParen => self.with_nl(false, Self::parse_paren_expr),
            SyntaxKind::LBracket => self.with_nl(false, Self::parse_list_expr),
            SyntaxKind::LBrace => {
                if self.looks_like_record_literal() {
                    self.parse_record_expr()
                } else {
                    let open = self.bump_normal()?;
                    let (stmts, tail) = self.parse_block_contents();
                    let close = self.expect_closer(SyntaxKind::RBrace, &open);
                    Some(Expr {
                        kind: ExprKind::Block { stmts, tail },
                        span: ByteSpan {
                            start: open.span.start,
                            end: close.map_or(self.pos as u32, |c| c.span.end),
                        },
                    })
                }
            }
            SyntaxKind::KwIf => {
                let tok = self.bump_normal()?;
                let cond = self.parse_expr()?;
                let then_branch = self.nested(Self::parse_primary_expr)?;
                let else_branch = if self.eat_normal(SyntaxKind::KwElse).is_some() {
                    self.nested(Self::parse_primary_expr).map(Box::new)
                } else {
                    None
                };
                let end = else_branch
                    .as_ref()
                    .map_or(then_branch.span.end, |e| e.span.end);
                Some(Expr {
                    kind: ExprKind::If {
                        cond: Box::new(cond),
                        then_branch: Box::new(then_branch),
                        else_branch,
                    },
                    span: ByteSpan {
                        start: tok.span.start,
                        end,
                    },
                })
            }
            _ => {
                // Report without consuming: the enclosing construct's recovery decides how
                // far to skip, so a closer or the next declaration is not swallowed here.
                let (_, text, start, end) = self.peek_normal()?;
                let found = if is_reserved_keyword(kind) {
                    format!("reserved word `{text}`")
                } else {
                    format!("`{text}`")
                };
                self.error(
                    DiagCode::E0114,
                    ByteSpan {
                        start: start as u32,
                        end: end as u32,
                    },
                    format!("expected expression, found {found}"),
                );
                None
            }
        }
    }

    /// `( expr )` or a tuple-style list `(a, b, ...)`.
    fn parse_paren_expr(&mut self) -> Option<Expr> {
        let open = self.bump_normal()?;
        let first = self.parse_expr()?;
        if self.eat_normal(SyntaxKind::Comma).is_some() {
            let mut elems = vec![first];
            loop {
                if self.peek_normal_kind() == Some(SyntaxKind::RParen)
                    || self.peek_normal().is_none()
                {
                    break;
                }
                if let Some(el) = self.parse_expr() {
                    elems.push(el);
                } else {
                    break;
                }
                if self.eat_normal(SyntaxKind::Comma).is_none() {
                    break;
                }
            }
            let close = self.expect_closer(SyntaxKind::RParen, &open);
            Some(Expr {
                kind: ExprKind::List(elems),
                span: ByteSpan {
                    start: open.span.start,
                    end: close.map_or(self.pos as u32, |c| c.span.end),
                },
            })
        } else {
            let close = self.expect_closer(SyntaxKind::RParen, &open);
            Some(Expr {
                kind: first.kind,
                span: ByteSpan {
                    start: open.span.start,
                    end: close.map_or(first.span.end, |c| c.span.end),
                },
            })
        }
    }

    /// `[a, b, ...spread]`.
    fn parse_list_expr(&mut self) -> Option<Expr> {
        let open = self.bump_normal()?;
        let mut elems = Vec::new();
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBracket) || self.peek_normal().is_none()
            {
                break;
            }
            if let Some(dots) = self.eat_normal(SyntaxKind::DotDotDot) {
                if let Some(el) = self.parse_expr() {
                    let span = ByteSpan {
                        start: dots.span.start,
                        end: el.span.end,
                    };
                    elems.push(Expr {
                        kind: ExprKind::Spread(Box::new(el)),
                        span,
                    });
                } else {
                    break;
                }
            } else if let Some(el) = self.parse_expr() {
                elems.push(el);
            } else {
                break;
            }
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        let close = self.expect_closer(SyntaxKind::RBracket, &open);
        Some(Expr {
            kind: ExprKind::List(elems),
            span: ByteSpan {
                start: open.span.start,
                end: close.map_or(self.pos as u32, |c| c.span.end),
            },
        })
    }

    fn peek_non_trivia_from(&self, start: usize) -> usize {
        let mut p = start;
        let bytes = self.src.as_bytes();
        while p < bytes.len() {
            match bytes[p] {
                b' ' | b'\t' | b'\r' | b'\n' => p += 1,
                b'/' if bytes.get(p + 1) == Some(&b'/') => {
                    p += 2;
                    while p < bytes.len() && bytes[p] != b'\n' {
                        p += 1;
                    }
                }
                b'/' if bytes.get(p + 1) == Some(&b'*') => {
                    p += 2;
                    let mut depth = 1;
                    while p < bytes.len() && depth > 0 {
                        if bytes[p] == b'/' && bytes.get(p + 1) == Some(&b'*') {
                            depth += 1;
                            p += 2;
                        } else if bytes[p] == b'*' && bytes.get(p + 1) == Some(&b'/') {
                            depth -= 1;
                            p += 2;
                        } else {
                            p += 1;
                        }
                    }
                }
                _ => break,
            }
        }
        p
    }

    fn looks_like_record_literal(&self) -> bool {
        let Some((_, _, _, after_brace)) = self.peek_normal() else {
            return false;
        };
        let first_pos = self.peek_non_trivia_from(after_brace);
        let Some((k1, _, _, after_k1)) = self.scan_normal_at(first_pos) else {
            return false;
        };
        // `{ <key> :` is always a record: no block statement starts with a word and a colon.
        match k1 {
            SyntaxKind::RBrace | SyntaxKind::DotDotDot => true,
            k if k.is_keyword()
                || matches!(
                    k,
                    SyntaxKind::StringLit
                        | SyntaxKind::Ident
                        | SyntaxKind::PitchLit
                        | SyntaxKind::IntLit
                        | SyntaxKind::FloatLit
                ) =>
            {
                let p2 = self.peek_non_trivia_from(after_k1);
                self.src.as_bytes().get(p2) == Some(&b':')
            }
            _ => false,
        }
    }

    /// True when the next token is `{` immediately followed (past trivia) by `}`.
    fn brace_is_empty(&self) -> bool {
        let Some((_, _, _, after_brace)) = self.peek_normal() else {
            return false;
        };
        let p = self.peek_non_trivia_from(after_brace);
        self.src.as_bytes().get(p) == Some(&b'}')
    }

    fn parse_record_expr(&mut self) -> Option<Expr> {
        self.with_nl(false, Self::parse_record_expr_inner)
    }

    fn parse_record_expr_inner(&mut self) -> Option<Expr> {
        self.consume_trivia();
        self.start_node(SyntaxKind::RecordExpr);
        let open = self.bump_normal()?; // {
        let mut entries = Vec::new();
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBrace) || self.peek_normal().is_none() {
                break;
            }
            if let Some(dots) = self.eat_normal(SyntaxKind::DotDotDot) {
                if let Some(expr) = self.parse_expr() {
                    let span = ByteSpan {
                        start: dots.span.start,
                        end: expr.span.end,
                    };
                    entries.push(RecordEntry::Spread { expr, span });
                } else {
                    break;
                }
            } else {
                let (key, kstart) = if self.peek_normal_kind() == Some(SyntaxKind::StringLit) {
                    let Some((s, sp)) = self.expect_string_lit() else {
                        break;
                    };
                    (s, sp.start)
                } else if matches!(
                    self.peek_normal_kind(),
                    Some(SyntaxKind::IntLit | SyntaxKind::FloatLit)
                ) {
                    let tok = self.bump_normal()?;
                    self.error(
                        DiagCode::E0134,
                        tok.span,
                        format!(
                            "record keys must be names or strings; write `\"{}\"` for a numeric key",
                            tok.text
                        ),
                    );
                    (tok.text, tok.span.start)
                } else {
                    let Some(id) = self.expect_label("record key") else {
                        break;
                    };
                    (id.name, id.span.start)
                };
                self.expect_normal(SyntaxKind::Colon, "`:`");
                let Some(value) = self.parse_expr() else {
                    break;
                };
                let span = ByteSpan {
                    start: kstart,
                    end: value.span.end,
                };
                entries.push(RecordEntry::Field { key, value, span });
            }
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        self.expect_closer(SyntaxKind::RBrace, &open);
        let span = self.finish_node();
        Some(Expr {
            kind: ExprKind::Record(entries),
            span,
        })
    }
}

// ============================================================================
// Lexical Helpers
// ============================================================================

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn keyword_kind(s: &str) -> Option<SyntaxKind> {
    match s {
        "piece" => Some(SyntaxKind::KwPiece),
        "use" => Some(SyntaxKind::KwUse),
        "as" => Some(SyntaxKind::KwAs),
        "asset" => Some(SyntaxKind::KwAsset),
        "let" => Some(SyntaxKind::KwLet),
        "fn" => Some(SyntaxKind::KwFn),
        "pub" => Some(SyntaxKind::KwPub),
        "meter" => Some(SyntaxKind::KwMeter),
        "tempo" => Some(SyntaxKind::KwTempo),
        "key" => Some(SyntaxKind::KwKey),
        "form" => Some(SyntaxKind::KwForm),
        "harmony" => Some(SyntaxKind::KwHarmony),
        "patch" => Some(SyntaxKind::KwPatch),
        "node" => Some(SyntaxKind::KwNode),
        "out" => Some(SyntaxKind::KwOut),
        "part" => Some(SyntaxKind::KwPart),
        "in" => Some(SyntaxKind::KwIn),
        "with" => Some(SyntaxKind::KwWith),
        "score" => Some(SyntaxKind::KwScore),
        "drums" => Some(SyntaxKind::KwDrums),
        "lyrics" => Some(SyntaxKind::KwLyrics),
        "override" => Some(SyntaxKind::KwOverride),
        "bars" => Some(SyntaxKind::KwBars),
        "track" => Some(SyntaxKind::KwTrack),
        "bus" => Some(SyntaxKind::KwBus),
        "automate" => Some(SyntaxKind::KwAutomate),
        "mute" => Some(SyntaxKind::KwMute),
        "check" => Some(SyntaxKind::KwCheck),
        "pickup" => Some(SyntaxKind::KwPickup),
        "gate" => Some(SyntaxKind::KwGate),
        "ramp" => Some(SyntaxKind::KwRamp),
        "smooth" => Some(SyntaxKind::KwSmooth),
        "linear" => Some(SyntaxKind::KwLinear),
        "true" => Some(SyntaxKind::KwTrue),
        "false" => Some(SyntaxKind::KwFalse),
        "if" => Some(SyntaxKind::KwIf),
        "else" => Some(SyntaxKind::KwElse),
        "return" => Some(SyntaxKind::KwReturn),
        _ => None,
    }
}

fn prefix_cmp_op(kind: Option<SyntaxKind>) -> Option<BinaryOp> {
    match kind {
        Some(SyntaxKind::Lt) => Some(BinaryOp::Lt),
        Some(SyntaxKind::LtEq) => Some(BinaryOp::LtEq),
        Some(SyntaxKind::Gt) => Some(BinaryOp::Gt),
        Some(SyntaxKind::GtEq) => Some(BinaryOp::GtEq),
        _ => None,
    }
}

/// Operators that can only appear between two operands, never at the start of an
/// expression. (`-` and `+` are also unary; `<`, `>`, `<=`, `>=` also start a check-rule
/// comparator, which is valid only inside an argument list.)
fn is_infix_only(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::Star
            | SyntaxKind::Slash
            | SyntaxKind::Percent
            | SyntaxKind::AmpAmp
            | SyntaxKind::PipePipe
            | SyntaxKind::EqEq
            | SyntaxKind::NotEq
            | SyntaxKind::Lt
            | SyntaxKind::LtEq
            | SyntaxKind::Gt
            | SyntaxKind::GtEq
            | SyntaxKind::DotDot
            | SyntaxKind::At
    )
}

fn bracket_delta(kind: SyntaxKind) -> i32 {
    match kind {
        SyntaxKind::LBrace | SyntaxKind::LParen | SyntaxKind::LBracket | SyntaxKind::HashLBrace => {
            1
        }
        SyntaxKind::RBrace | SyntaxKind::RParen | SyntaxKind::RBracket => -1,
        _ => 0,
    }
}

fn is_part_body_clause(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::KwMeter
            | SyntaxKind::KwHarmony
            | SyntaxKind::KwScore
            | SyntaxKind::KwDrums
            | SyntaxKind::KwLyrics
            | SyntaxKind::KwWith
    )
}

/// The declaration keyword within edit distance 2 of a misspelled top-level word, if any.
fn nearest_decl_keyword(word: &str) -> Option<&'static str> {
    const DECLS: &[&str] = &[
        "piece", "use", "pub", "asset", "let", "fn", "pickup", "tail", "meter", "tempo", "key",
        "form", "harmony", "patch", "part", "override", "track", "bus", "automate", "mute",
        "check",
    ];
    if word.len() < 2 || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    DECLS
        .iter()
        .map(|k| (edit_distance(word, k), *k))
        .filter(|(d, k)| *d <= 2 && *d < k.len())
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k)
}

/// Optimal-string-alignment distance: insertions, deletions, substitutions and adjacent
/// transpositions (`prat` for `part`) each cost 1.
fn edit_distance(a: &str, b: &str) -> usize {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[a.len()][b.len()]
}

/// Keywords (plus the contextual `tail`) that begin a top-level declaration.
fn is_top_level_decl_keyword(kind: SyntaxKind, text: &str) -> bool {
    matches!(
        kind,
        SyntaxKind::KwPiece
            | SyntaxKind::KwUse
            | SyntaxKind::KwPub
            | SyntaxKind::KwAsset
            | SyntaxKind::KwLet
            | SyntaxKind::KwFn
            | SyntaxKind::KwPickup
            | SyntaxKind::KwMeter
            | SyntaxKind::KwTempo
            | SyntaxKind::KwKey
            | SyntaxKind::KwForm
            | SyntaxKind::KwHarmony
            | SyntaxKind::KwPatch
            | SyntaxKind::KwPart
            | SyntaxKind::KwOverride
            | SyntaxKind::KwTrack
            | SyntaxKind::KwBus
            | SyntaxKind::KwAutomate
            | SyntaxKind::KwMute
            | SyntaxKind::KwCheck
            | SyntaxKind::KwGate
    ) || (kind == SyntaxKind::Ident && text == "tail")
}

/// Keywords that can never be a name. Every other keyword is contextual: it starts its
/// declaration or clause where one is expected and is an ordinary name everywhere else, in
/// binding and reference positions alike.
fn is_reserved_keyword(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::KwLet
            | SyntaxKind::KwFn
            | SyntaxKind::KwIf
            | SyntaxKind::KwElse
            | SyntaxKind::KwReturn
            | SyntaxKind::KwTrue
            | SyntaxKind::KwFalse
            | SyntaxKind::KwNode
            | SyntaxKind::KwIn
            | SyntaxKind::KwWith
            | SyntaxKind::KwAs
    )
}

fn scan_unit_suffix(rem: &str) -> usize {
    const UNITS: &[&str] = &[
        "ticks", "beats", "dBTP", "LUFS", "kHz", "bpm", "Hz", "ms", "dB", "LU", "st", "%", "s", "c",
    ];
    for &u in UNITS {
        if let Some(after) = rem.strip_prefix(u) {
            if u == "%" {
                // `50%` is a percentage, but in `16%n` or `10%3` the `%` is the modulo
                // operator: it is a unit unless an operand follows it directly. (`68% smooth`
                // stays a percentage.)
                let next = after.as_bytes().first();
                if next.is_some_and(|b| is_ident_start(*b) || b.is_ascii_digit() || *b == b'(') {
                    return 0;
                }
                return 1;
            }
            if after
                .as_bytes()
                .first()
                .is_none_or(|b| !is_ident_continue(*b))
            {
                return u.len();
            }
        }
    }
    0
}

pub fn parse_number_with_unit(raw: &str) -> (f64, UnitSuffix) {
    const SUFFIXES: &[(&str, UnitSuffix)] = &[
        ("ticks", UnitSuffix::Ticks),
        ("beats", UnitSuffix::Beats),
        ("dBTP", UnitSuffix::DbTp),
        ("LUFS", UnitSuffix::Lufs),
        ("kHz", UnitSuffix::KHz),
        ("bpm", UnitSuffix::Bpm),
        ("Hz", UnitSuffix::Hz),
        ("ms", UnitSuffix::Millis),
        ("dB", UnitSuffix::Db),
        ("LU", UnitSuffix::Lu),
        ("st", UnitSuffix::Semitones),
        ("%", UnitSuffix::Percent),
        ("s", UnitSuffix::Seconds),
        ("c", UnitSuffix::Cents),
    ];
    for &(suf, kind) in SUFFIXES {
        if let Some(num_str) = raw.strip_suffix(suf) {
            let clean = num_str.replace('_', "");
            let val = if let Some((n, d)) = clean.split_once('/') {
                let nf = n.parse::<f64>().unwrap_or(0.0);
                let df = d.parse::<f64>().unwrap_or(1.0);
                if df.abs() > 1e-15 { nf / df } else { 0.0 }
            } else {
                clean.parse::<f64>().unwrap_or(0.0)
            };
            return (val, kind);
        }
    }
    let val = raw.replace('_', "").parse::<f64>().unwrap_or(0.0);
    (val, UnitSuffix::None)
}

/// A valid binding name close to a pitch spelling that cannot be one (`F#1` gives `fs1`):
/// lowercase, with each `#` spelled `s`.
fn name_for_pitch_shaped(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '#' {
                's'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

/// Length of the accidental at the start of `bytes`: none, `#`, `b`, or a double `##` / `bb`.
fn accidental_len(bytes: &[u8]) -> usize {
    match bytes {
        [b'#', b'#', ..] | [b'b', b'b', ..] => 2,
        [b'#' | b'b', ..] => 1,
        _ => 0,
    }
}

/// Uppercase pitch literal in normal mode: `[A-G]`, an optional accidental (`#`, `b`,
/// `##` or `bb`), then one octave digit. A negative octave is not accepted here because
/// `A-1` must stay a subtraction when `A` is a binding.
fn scan_uppercase_pitch_lit(rem: &str) -> Option<usize> {
    let bytes = rem.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'A'..=b'G') {
        return None;
    }
    let mut i = 1 + accidental_len(&bytes[1..]);
    if bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
        i += 1;
    } else {
        return None;
    }
    if bytes.get(i).is_some_and(|b| is_ident_continue(*b)) {
        return None;
    }
    Some(i)
}

fn scan_any_pitch_lit(rem: &str) -> Option<usize> {
    let bytes = rem.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'a'..=b'g' | b'A'..=b'G') {
        return None;
    }
    let mut i = 1 + accidental_len(&bytes[1..]);
    if bytes.get(i) == Some(&b'-') && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()) {
        i += 2;
    } else if bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
        i += 1;
    } else {
        return None;
    }
    if bytes.get(i).is_some_and(|b| is_ident_continue(*b)) {
        return None;
    }
    Some(i)
}

fn dynamic_velocity(name: &str) -> Option<f32> {
    match name {
        "ppp" => Some(0.18),
        "pp" => Some(0.30),
        "p" => Some(0.45),
        "mp" => Some(0.60),
        "mf" => Some(0.74),
        "f" => Some(0.86),
        "ff" => Some(0.95),
        "fff" => Some(1.0),
        _ => None,
    }
}

/// If `text` begins with a raw string opener (`r"`, `r#"`, `r##"`, ...), returns the number
/// of `#` characters in the delimiter.
fn raw_string_hashes(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'r') {
        return None;
    }
    let mut hashes = 0usize;
    while 1 + hashes < bytes.len() && bytes[1 + hashes] == b'#' {
        hashes += 1;
    }
    (bytes.get(1 + hashes) == Some(&b'"')).then_some(hashes)
}

/// True when a lexed string token ends with its closing delimiter.
fn string_lit_terminated(text: &str) -> bool {
    let bytes = text.as_bytes();
    if let Some(hashes) = raw_string_hashes(text) {
        let open_len = 1 + hashes + 1;
        let close_len = 1 + hashes;
        if bytes.len() < open_len + close_len {
            return false;
        }
        let close_start = bytes.len() - close_len;
        return bytes[close_start] == b'"' && bytes[close_start + 1..].iter().all(|&b| b == b'#');
    }
    if text.starts_with("\"\"\"") {
        let mut i = 3;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if i + 3 <= bytes.len() && &bytes[i..i + 3] == b"\"\"\"" {
                let mut extra = 0usize;
                while extra < 2 && i + 3 + extra < bytes.len() && bytes[i + 3 + extra] == b'"' {
                    extra += 1;
                }
                return i + extra + 3 == bytes.len();
            } else {
                i += 1;
            }
        }
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i + 1 == bytes.len(),
            _ => i += 1,
        }
    }
    false
}

/// Unescapes standard `.mz` string escapes (`\n`, `\r`, `\t`, `\"`, `\\`).
fn decode_string_escapes(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Strips the opening newline, closing-delimiter indentation line, and shared leading
/// indentation from a triple-quoted block string before escape decoding.
fn dedent_triple_quoted(inner: &str) -> String {
    let normalized;
    let body = if inner.contains("\r\n") {
        normalized = inner.replace("\r\n", "\n");
        normalized.as_str()
    } else {
        inner
    };
    let Some(mut body) = body.strip_prefix('\n') else {
        return body.to_owned();
    };
    if let Some((before_last, after_last)) = body.rsplit_once('\n') {
        if after_last.bytes().all(|b| b == b' ' || b == b'\t') {
            body = before_last;
        }
    } else if body.bytes().all(|b| b == b' ' || b == b'\t') {
        return String::new();
    }
    let min_indent = body
        .split('\n')
        .filter(|line| !line.bytes().all(|b| b == b' ' || b == b'\t'))
        .map(|line| {
            line.bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count()
        })
        .min()
        .unwrap_or(0);
    if min_indent == 0 {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len());
    for (idx, line) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.bytes().all(|b| b == b' ' || b == b'\t') {
            // Blank lines stay empty instead of keeping stray spaces.
        } else {
            out.push_str(&line[min_indent.min(line.len())..]);
        }
    }
    out
}

fn unquote_string(raw: &str) -> String {
    if let Some(hashes) = raw_string_hashes(raw) {
        let open_len = 1 + hashes + 1;
        let close_len = 1 + hashes;
        let end = if string_lit_terminated(raw) {
            raw.len() - close_len
        } else {
            raw.len()
        };
        return raw[open_len..end].to_owned();
    }
    if let Some(rest) = raw.strip_prefix("\"\"\"") {
        let inner = if string_lit_terminated(raw) {
            rest.strip_suffix("\"\"\"").unwrap_or(rest)
        } else {
            rest
        };
        let dedented = dedent_triple_quoted(inner);
        return decode_string_escapes(&dedented);
    }
    let body = raw.strip_prefix('"').unwrap_or(raw);
    let inner = if string_lit_terminated(raw) {
        body.strip_suffix('"').unwrap_or(body)
    } else {
        body
    };
    decode_string_escapes(inner)
}

fn unwrap_fx_list(expr: Expr) -> Vec<Expr> {
    match expr.kind {
        ExprKind::List(items) => items,
        _ => vec![expr],
    }
}
