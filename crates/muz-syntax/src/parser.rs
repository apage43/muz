//! Modal lossless lexer and recursive-descent parser for `.mz` source files.
//!
//! Guarantees exact CST losslessness: `parse(path, src).cst.text() == src` for every input.

use crate::ast::*;
use crate::chord::{parse_chord_spec, parse_key_mode, parse_pitch_class, parse_scientific_pitch};
use crate::cst::{SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken};
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity, Meter, VocalMode};

#[derive(Clone, Debug)]
pub struct ParseOutput {
    pub cst: SyntaxNode,
    pub file: SourceFile,
    pub diagnostics: Vec<Diagnostic>,
}

/// Checks `.mz` extension and rejects legacy `.muz` v1 idioms (`phrase("...")`, `drum_grid("...")`).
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
    for (i, &(kind, text, start, _)) in toks.iter().enumerate() {
        let msg = match text {
            "phrase" => {
                "legacy string `phrase(\"...\")` is replaced by typed `score { | ... | }` blocks in `.mz`"
            }
            "drum_grid" => {
                "legacy string `drum_grid(\"...\")` is replaced by typed `drums { | ... | }` blocks in `.mz`"
            }
            _ => continue,
        };
        let after_dot = i > 0 && toks[i - 1].0 == SyntaxKind::Dot;
        let is_legacy_call = kind == SyntaxKind::Ident
            && !after_dot
            && toks.get(i + 1).is_some_and(|t| t.0 == SyntaxKind::LParen)
            && toks.get(i + 2).is_some_and(|t| t.0 == SyntaxKind::StringLit);
        if is_legacy_call {
            let string_start = toks[i + 2].2;
            out.push(Diagnostic {
                code: "E0002".to_owned(),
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
pub fn parse(path: &str, src: &str) -> ParseOutput {
    let mut diagnostics = check_extension_and_legacy_guard(path, src);
    let mut parser = Parser::new(path, src);
    let file = parser.parse_source_file();
    diagnostics.extend(std::mem::take(&mut parser.diagnostics));
    let cst = parser.finish_root();
    ParseOutput {
        cst,
        file,
        diagnostics,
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
}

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
            self.error(
                "E0130",
                ByteSpan {
                    start: start as u32,
                    end: end as u32,
                },
                "unterminated string literal; close it with `\"` before the end of the line",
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

    fn error(&mut self, code: &str, span: ByteSpan, msg: impl Into<String>) {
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
                "E0100",
                ByteSpan {
                    start: s as u32,
                    end: (s + 2) as u32,
                },
                "unterminated block comment `/*`",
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

        // String literal. A string cannot span lines: an unterminated literal ends at the end
        // of its line (reported as E0130 when the token is pushed) so it cannot swallow the file.
        if bytes[0] == b'"' {
            let mut i = 1;
            while i < bytes.len() {
                if matches!(bytes[i], b'\n' | b'\r') {
                    break;
                }
                if bytes[i] == b'\\' && i + 1 < bytes.len() && !matches!(bytes[i + 1], b'\n' | b'\r') {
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
        if matches!(bytes[0], b'A'..=b'G') {
            if let Some(len) = scan_uppercase_pitch_lit(rem) {
                return Some((SyntaxKind::PitchLit, &rem[..len], start, start + len));
            }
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
                return Some((SyntaxKind::ErrorToken, &rem[..ch_len], start, start + ch_len));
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
            let p = self.peek_non_trivia_pos() as u32;
            let found = self
                .peek_normal()
                .map(|(k, t, _, _)| {
                    if k == SyntaxKind::PitchLit {
                        format!("pitch literal `{t}`")
                    } else {
                        format!("`{t}`")
                    }
                })
                .unwrap_or_else(|| "end of file".to_owned());
            self.error(
                "E0101",
                ByteSpan { start: p, end: p },
                format!("expected {what}, found {found}"),
            );
            None
        }
    }

    fn expect_ident_or_kw(&mut self, what: &str) -> Option<Ident> {
        self.consume_trivia();
        let (kind, _, start, end) = match self.scan_normal_at(self.pos) {
            Some(v) => v,
            None => {
                let p = self.pos as u32;
                self.error("E0101", ByteSpan { start: p, end: p }, format!("expected {what}, found EOF"));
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
                "E0101",
                ByteSpan {
                    start: start as u32,
                    end: end as u32,
                },
                if kind == SyntaxKind::PitchLit {
                    format!("expected {what}, found pitch literal `{}`", &self.src[start..end])
                } else {
                    format!("expected {what}, found `{}`", &self.src[start..end])
                },
            );
            None
        }
    }

    /// Expects a name in a binding position (let, fn, parameter, part, track, bus, asset,
    /// patch, node, section, alias). Contextual keywords are accepted; reserved keywords and
    /// uppercase pitch literals such as `F1` get one diagnostic and are still consumed as the
    /// name so the declaration parses on without a cascade.
    fn expect_binding_name(&mut self, what: &str) -> Option<Ident> {
        self.consume_trivia();
        let Some((kind, text, start, end)) = self.scan_normal_at(self.pos) else {
            return self.expect_ident_or_kw(what);
        };
        let span = ByteSpan {
            start: start as u32,
            end: end as u32,
        };
        if kind == SyntaxKind::PitchLit {
            self.error(
                "E0132",
                span,
                format!(
                    "`{text}` is reserved as a pitch literal and cannot be used as a {what}; choose a name that does not read as a note, for example `{}_`",
                    text.to_ascii_lowercase()
                ),
            );
        } else if is_reserved_keyword(kind) {
            self.error(
                "E0133",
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
            let Some((kind, text, _, _)) = self.peek_normal() else {
                break;
            };
            let before = self.pos;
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
                    if let Some(tok) = self.bump_normal() {
                        self.error(
                            "E0102",
                            tok.span,
                            format!("unexpected token `{}` at top level", tok.text),
                        );
                    }
                    None
                }
            };
            if let Some(it) = item {
                items.push(it);
            }
            if self.pos == before {
                // Guarantee forward progress on malformed input
                let s = self.pos;
                self.pos += self.remaining().chars().next().map_or(1, |c| c.len_utf8());
                self.push_token(SyntaxKind::ErrorToken, s, self.pos);
            }
        }
        SourceFile { items }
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
                    "E0101",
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
        let mut params = Vec::new();
        self.consume_trivia();
        self.start_node(SyntaxKind::ParamList);
        if self.expect_normal(SyntaxKind::LParen, "`(`").is_none() {
            self.finish_node();
            return params;
        }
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
        self.expect_normal(SyntaxKind::RParen, "`)`");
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
        } else if self.expect_normal(SyntaxKind::LBrace, "`{`").is_some() {
            let (stmts, t) = self.parse_block_contents();
            body = stmts;
            tail = t;
            self.expect_normal(SyntaxKind::RBrace, "`}`");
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
        let mut stmts = Vec::new();
        let mut tail: Option<Box<Expr>> = None;
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBrace) || self.peek_normal().is_none() {
                break;
            }
            let before = self.pos;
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
                _ => {
                    if let Some(expr) = self.parse_expr() {
                        let has_semi = self.eat_normal(SyntaxKind::Semi).is_some();
                        if !has_semi && self.peek_normal_kind() == Some(SyntaxKind::RBrace) {
                            tail = Some(Box::new(expr));
                        } else {
                            stmts.push(Stmt::Expr(expr));
                        }
                    }
                }
            }
            if self.pos == before {
                self.bump_normal();
            }
        }
        (stmts, tail)
    }

    fn parse_section_ref(&mut self) -> Option<SectionRef> {
        // `A#2` lexes as a pitch literal; in section position it is occurrence 2 of `A`.
        self.consume_trivia();
        if let Some((SyntaxKind::PitchLit, text, start, end)) = self.scan_normal_at(self.pos) {
            if text.len() == 3 && text.as_bytes()[1] == b'#' {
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
                self.error("E0138", tok.span, format!("{what} must be at least 1, found `0`"));
                None
            }
            Ok(n) => Some(n),
            Err(_) => {
                self.error(
                    "E0138",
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
                    "E0138",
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
                    "E0103",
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
                if let Some((_, txt, _, _)) = self.peek_normal() {
                    if txt == "bar" || txt == "bars" {
                        self.bump_normal();
                    }
                }
                if let Some(tok) = self.expect_normal(SyntaxKind::IntLit, "bar number") {
                    at_bar = self.parse_count(&tok, "bar number");
                }
                if let Some(dots) = self.eat_normal(SyntaxKind::DotDot) {
                    let end_tok = self.expect_normal(SyntaxKind::IntLit, "end bar number");
                    let end = end_tok.map_or(dots.span.end, |t| t.span.end);
                    self.error(
                        "E0139",
                        ByteSpan {
                            start: dots.span.start,
                            end,
                        },
                        "a meter override starts at one bar and lasts to the end of the section; a bar range is not supported here, write `[bar N]`",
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
                        "E0104",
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
                    "E0104",
                    tok.span,
                    format!("expected tempo literal (e.g. `124bpm`), found `{}`", tok.text),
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
            self.expect_normal(SyntaxKind::RParen, "`)`")?;
            Some(TempoSpec::Ramp { start_bpm, end_bpm })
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
        self.consume_trivia();
        // Scan pitch class root including optional `#` or `b`
        let root_start = self.pos;
        let rem = self.remaining();
        let Some((root, consumed)) = parse_pitch_class(rem) else {
            let p = self.pos as u32;
            self.error("E0105", ByteSpan { start: p, end: p }, "expected key root pitch class (e.g. `E`, `F#`, `Bb`)");
            self.finish_node();
            return None;
        };
        self.pos += consumed;
        self.push_token(SyntaxKind::Ident, root_start, self.pos);

        let mode_ident = self.expect_ident_or_kw("key mode (e.g. `major`, `minor`, `dorian`)")?;
        let mode = match parse_key_mode(&mode_ident.name) {
            Some(m) => m,
            None => {
                self.error(
                    "E0105",
                    mode_ident.span,
                    format!("unknown key mode `{}`; expected major, minor, dorian, phrygian, lydian, mixolydian, or locrian", mode_ident.name),
                );
                muz_types::KeyMode::Major
            }
        };
        let span = self.finish_node();
        Some(KeyDecl { root, mode, span })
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
                        "E0101",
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
        let braced = self.eat_normal(SyntaxKind::LBrace).is_some();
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
            if braced && self.peek_normal_kind() == Some(SyntaxKind::RBrace) {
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
                // Scan chord symbol greedily up to whitespace, `|`, `}`, or comment
                let s = self.pos;
                while self.pos < self.src.len() {
                    let b = self.src.as_bytes()[self.pos];
                    if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'}' | b'*') {
                        break;
                    }
                    if b == b'/' && matches!(self.src.as_bytes().get(self.pos + 1), Some(b'/' | b'*')) {
                        break;
                    }
                    self.pos += 1;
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
                        Err(msg) => self.error("E0106", tok.span, msg),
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
        if braced {
            self.expect_normal(SyntaxKind::RBrace, "`}`");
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
        let name = self.expect_binding_name("node identifier")?;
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
                        "E0107",
                        k_ident.span,
                        format!("unknown patch kind `{other}`; expected `Instrument` or `Fx`"),
                    );
                    PatchKind::Instrument
                }
            }
        } else {
            PatchKind::Instrument
        };
        self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let (stmts, tail) = self.parse_block_contents();
        let mut out_expr = tail.map(|b| *b);
        for s in &stmts {
            if let Stmt::Out(e, _) = s {
                out_expr = Some(e.clone());
            }
        }
        self.expect_normal(SyntaxKind::RBrace, "`}`");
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
                    for arg in args {
                        match arg.name.as_ref().map(|i| i.name.as_str()) {
                            Some("voice") => {
                                if let ExprKind::StringLit(s) = arg.value.kind {
                                    voice = s;
                                }
                            }
                            Some("mode") => {
                                if let ExprKind::Ident(m) = arg.value.kind {
                                    mode = match m.as_str() {
                                        "Melody" => VocalMode::Melody,
                                        "Rap" => VocalMode::Rap,
                                        "Spoken" => VocalMode::Spoken,
                                        "Choir" => VocalMode::Choir,
                                        _ => VocalMode::Melody,
                                    };
                                }
                            }
                            None => {
                                if let ExprKind::StringLit(s) = arg.value.kind {
                                    voice = s;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some(PartKind::Vocal { voice, mode })
            }
            other => {
                self.error(
                    "E0108",
                    ident.span,
                    format!("unknown part kind `{other}`; expected Poly, Mono, MonoLegato, PolyLegato, Drums, or Vocal(...)"),
                );
                Some(PartKind::Poly)
            }
        }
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
        let kind = if self.eat_normal(SyntaxKind::Colon).is_some() {
            self.parse_part_kind()?
        } else {
            PartKind::Poly
        };
        let (body, pattern_expr) = if self.eat_normal(SyntaxKind::Eq).is_some() {
            let expr = self.parse_expr();
            self.eat_normal(SyntaxKind::Semi);
            let empty_span = expr.as_ref().map_or(name.span, |e| e.span);
            (
                PartBody {
                    local_meter: None,
                    local_harmony: None,
                    score: None,
                    drums: None,
                    lyrics: None,
                    modifiers: Vec::new(),
                    span: empty_span,
                },
                expr,
            )
        } else {
            (self.parse_part_body()?, None)
        };
        let span = self.finish_node();
        Some(PartDecl {
            is_pub,
            name,
            section,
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
        self.eat_normal(SyntaxKind::KwBars);
        let start_tok = self.expect_normal(SyntaxKind::IntLit, "start bar number")?;
        self.expect_normal(SyntaxKind::DotDot, "`..`")?;
        let end_tok = self.expect_normal(SyntaxKind::IntLit, "end bar number")?;
        let close = self.expect_normal(SyntaxKind::RBracket, "`]`")?;
        let start_bar = self.parse_count(&start_tok, "start bar number")?;
        let end_bar = self.parse_count(&end_tok, "end bar number")?;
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
        let bars = self.parse_bar_range_brackets();
        let body = self.parse_part_body()?;
        let span = self.finish_node();
        Some(OverrideDecl {
            section,
            part,
            bars,
            body,
            span,
        })
    }

    fn parse_part_body(&mut self) -> Option<PartBody> {
        self.consume_trivia();
        self.start_node(SyntaxKind::Block);
        self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut local_meter = None;
        let mut local_harmony = None;
        let mut score = None;
        let mut drums = None;
        let mut lyrics = None;
        let mut modifiers = Vec::new();

        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RBrace) || self.peek_normal().is_none() {
                break;
            }
            let before = self.pos;
            match self.peek_normal_kind() {
                Some(SyntaxKind::KwMeter) => {
                    self.bump_normal();
                    local_meter = self.parse_meter_value();
                }
                Some(SyntaxKind::KwHarmony) => {
                    self.bump_normal();
                    self.eat_normal(SyntaxKind::Eq);
                    local_harmony = self.parse_harmony_bars();
                }
                Some(SyntaxKind::KwScore) => {
                    score = self.parse_score_block();
                }
                Some(SyntaxKind::KwDrums) => {
                    drums = self.parse_drums_block();
                }
                Some(SyntaxKind::KwLyrics) => {
                    self.consume_trivia();
                    self.start_node(SyntaxKind::LyricsClause);
                    self.bump_normal();
                    if let Some((text, sp)) = self.expect_string_lit() {
                        lyrics = Some((text, sp));
                    }
                    self.finish_node();
                }
                Some(SyntaxKind::KwWith) => {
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
                _ => {
                    if let Some(tok) = self.bump_normal() {
                        self.error(
                            "E0109",
                            tok.span,
                            format!("unexpected `{}` inside part body", tok.text),
                        );
                    }
                }
            }
            if self.pos == before {
                self.bump_normal();
            }
        }
        self.expect_normal(SyntaxKind::RBrace, "`}`");
        let span = self.finish_node();
        Some(PartBody {
            local_meter,
            local_harmony,
            score,
            drums,
            lyrics,
            modifiers,
            span,
        })
    }

    // ========================================================================
    // Modal Score Parser: `score { | [^1 ^3 ^5 ^7]:e. [:x]:s r:e | * 8 }`
    // ========================================================================

    fn parse_score_block(&mut self) -> Option<ScoreBlock> {
        self.consume_trivia();
        self.start_node(SyntaxKind::ScoreBlock);
        self.bump_normal(); // score
        self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut segments = Vec::new();
        loop {
            self.consume_trivia();
            if self.is_eof() || self.remaining().starts_with('}') {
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
        self.expect_normal(SyntaxKind::RBrace, "`}`");
        let span = self.finish_node();
        Some(ScoreBlock { segments, span })
    }

    fn parse_score_bar(&mut self) -> ScoreBar {
        self.consume_trivia();
        self.start_node(SyntaxKind::ScoreBar);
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
                if let Some(
                    ScoreItem::Note { slur_end, .. } | ScoreItem::Chord { slur_end, .. },
                ) = items.last_mut()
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
                && rem
                    .as_bytes()
                    .get(1)
                    .is_none_or(|b| matches!(b, b':' | b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'}' | b'(' | b')'))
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
                let s = self.pos;
                self.pos += rem.chars().next().map_or(1, |c| c.len_utf8());
                let tok = self.push_token(SyntaxKind::ErrorToken, s, self.pos);
                self.error(
                    "E0110",
                    tok.span,
                    format!("unexpected token `{}` inside `score` block", tok.text),
                );
            }
        }
        let span = self.finish_node();
        ScoreBar { items, span }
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
            if rem.is_empty() || rem.starts_with(']') || rem.starts_with('|') || rem.starts_with('}') {
                break;
            }
            if let Some(gp) = self.parse_gliding_pitch() {
                pitches.push(gp);
            } else {
                let err_s = self.pos;
                self.pos += rem.chars().next().map_or(1, |c| c.len_utf8());
                let tok = self.push_token(SyntaxKind::ErrorToken, err_s, self.pos);
                self.error(
                    "E0110",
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
            self.error("E0110", ByteSpan { start: p, end: p }, "expected `]` to close chord");
        }
        let duration = self.try_parse_duration();
        let (slur_start, slur_end, annotations) = self.parse_post_note_modifiers();
        let span = self.finish_node();
        Some(ScoreItem::Chord {
            pitches,
            duration,
            annotations,
            slur_start,
            slur_end,
            span,
        })
    }

    fn parse_score_note(&mut self) -> Option<ScoreItem> {
        self.start_node(SyntaxKind::ScoreNote);
        let Some(pitch) = self.parse_gliding_pitch() else {
            self.finish_node();
            return None;
        };
        let duration = self.try_parse_duration();
        let (slur_start, slur_end, annotations) = self.parse_post_note_modifiers();
        let span = self.finish_node();
        Some(ScoreItem::Note {
            pitch,
            duration,
            annotations,
            slur_start,
            slur_end,
            span,
        })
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
        let name_start = self.pos;
        while self.pos < self.src.len() && is_ident_continue(self.src.as_bytes()[self.pos]) {
            self.pos += 1;
        }
        if self.pos == name_start {
            self.error(
                "E0111",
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
                "vel" | "velocity" => args
                    .into_iter()
                    .next()
                    .map(|a| NoteAnnotation::Velocity { expr: a.value, span }),
                "glide" => args
                    .into_iter()
                    .next()
                    .map(|a| NoteAnnotation::Glide { expr: a.value, span }),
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
        let mut tie_next = false;
        if self.remaining().starts_with("~>") {
            let s = self.pos;
            self.pos += 2;
            self.push_token(SyntaxKind::TildeArrow, s, self.pos);
            to = self.parse_pitch_atom();
            if to.is_none() {
                let p = self.pos as u32;
                self.error(
                    "E0110",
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
            tie_next,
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
            && rem
                .as_bytes()
                .get(1)
                .is_none_or(|b| matches!(b, b':' | b' ' | b'\t' | b']' | b'|' | b')' | b'(' | b'@' | b'\n'))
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
            let degree = rem[deg_start..i].parse::<i8>().unwrap_or(1);
            let mut octave: i8 = 4;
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
                    octave = rem[oct_start..j].parse::<i8>().unwrap_or(4);
                    i = j;
                }
            }
            self.pos += i;
            let tok = self.push_token(SyntaxKind::DegreeLit, s, self.pos);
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
            if let Some(midi) = parse_scientific_pitch(&text) {
                self.pos += len;
                let tok = self.push_token(SyntaxKind::PitchLit, s, self.pos);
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
                let n = rem[..i].parse::<i64>().unwrap_or(1);
                if bytes.get(i) == Some(&b'/') {
                    i += 1;
                    let d_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    let d = rem[d_start..i].parse::<i64>().unwrap_or(1).max(1);
                    (n, d)
                } else {
                    (n, 1)
                }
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
                let div = rem[i + 1..j].parse::<i64>().unwrap_or(1).max(1);
                denom *= div;
                i = j;
            }
        }
        self.pos = s + 1 + i;
        let tok = self.push_token(SyntaxKind::DurationLit, s, self.pos);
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
        self.consume_trivia();
        self.start_node(SyntaxKind::DrumsBlock);
        self.bump_normal(); // drums
        self.expect_normal(SyntaxKind::LBrace, "`{`")?;
        let mut groups = Vec::new();
        loop {
            self.consume_trivia();
            if self.is_eof() || self.remaining().starts_with('}') {
                break;
            }
            let group_start = self.pos as u32;
            let mut lanes = Vec::new();
            loop {
                self.consume_trivia();
                if self.is_eof()
                    || self.remaining().starts_with('}')
                    || self.remaining().starts_with('*')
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
        self.expect_normal(SyntaxKind::RBrace, "`}`");
        let span = self.finish_node();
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
            self.error("E0112", ByteSpan { start: p, end: p }, "expected `:` after drum lane name");
        }
        let mut steps = Vec::new();
        loop {
            self.consume_inline_trivia();
            let rem = self.remaining();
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
                self.pos += 1;
                let tok = self.push_token(SyntaxKind::DrumStepLit, ss, self.pos);
                steps.push((kind, tok.span));
            } else {
                let ss = self.pos;
                self.pos += rem.chars().next().map_or(1, |c| c.len_utf8());
                let tok = self.push_token(SyntaxKind::ErrorToken, ss, self.pos);
                self.error(
                    "E0112",
                    tok.span,
                    format!("invalid drum step `{}`; expected x, X, o, g, or .", tok.text),
                );
            }
        }
        let span = self.finish_node();
        Some(DrumLane { name, steps, span })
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
                "E0113",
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
                self.error("E0113", bus_expr.span, "expected target bus identifier");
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
        if self.peek_normal_kind() != Some(SyntaxKind::Arrow)
            && self.peek_normal_kind() != Some(SyntaxKind::At)
        {
            if let Some(expr) = self.parse_stage_expr() {
                stages.push(expr);
            }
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
        if stages.len() >= 2 {
            if let Some(last) = stages.last() {
                if let ExprKind::Ident(_) = last.kind {
                    let last = stages.pop().unwrap();
                    if let ExprKind::Ident(b) = last.kind {
                        output_bus = Some(Ident {
                            name: b,
                            span: last.span,
                        });
                    }
                }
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
            let smooth = if self.eat_normal(SyntaxKind::KwSmooth).is_some() {
                true
            } else {
                self.eat_normal(SyntaxKind::KwLinear);
                false
            };
            AutomateBody::Ramp { from, to, smooth }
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
                "E0101",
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

        // Disambiguate `check <target>: rules...` vs `check <bool_expr> [, "msg"]`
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
                self.expect_string_lit().map(|(s, _)| s)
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
        loop {
            let Some(name) = self.expect_ident_or_kw("check rule name") else {
                break;
            };
            let args = if self.peek_normal_kind() == Some(SyntaxKind::LParen) {
                self.parse_call_args()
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
            "E0120",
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
        self.push_token(SyntaxKind::HashLBrace, s, self.pos);
        let expr = self.parse_expr()?;
        self.expect_normal(SyntaxKind::RBrace, "`}` to close `#{...}` interpolation");
        self.finish_node();
        Some(expr)
    }

    /// Parses a single pipeline stage (stops before `->` and `@`).
    fn parse_stage_expr(&mut self) -> Option<Expr> {
        self.parse_postfix_expr()
    }

    fn parse_expr(&mut self) -> Option<Expr> {
        self.parse_send_expr()
    }

    fn parse_send_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_range_expr()?;
        if self.eat_normal(SyntaxKind::At).is_some() {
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
        // Prefix comparison in gate rules: `< -1.0dBTP`, `> 0.95`
        if let Some(op) = match self.peek_normal_kind() {
            Some(SyntaxKind::Lt) => Some(BinaryOp::Lt),
            Some(SyntaxKind::LtEq) => Some(BinaryOp::LtEq),
            Some(SyntaxKind::Gt) => Some(BinaryOp::Gt),
            Some(SyntaxKind::GtEq) => Some(BinaryOp::GtEq),
            _ => None,
        } {
            let tok = self.bump_normal()?;
            let rhs = self.parse_or_expr()?;
            let span = ByteSpan {
                start: tok.span.start,
                end: rhs.span.end,
            };
            return Some(Expr {
                kind: ExprKind::PrefixCmp {
                    op,
                    rhs: Box::new(rhs),
                },
                span,
            });
        }
        let mut lhs = self.parse_or_expr()?;
        if self.eat_normal(SyntaxKind::DotDot).is_some() {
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
        let mut lhs = self.parse_and_expr()?;
        while self.eat_normal(SyntaxKind::PipePipe).is_some() {
            let rhs = self.parse_and_expr()?;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Or,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Some(lhs)
    }

    fn parse_and_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_comparison_expr()?;
        while self.eat_normal(SyntaxKind::AmpAmp).is_some() {
            let rhs = self.parse_comparison_expr()?;
            let span = ByteSpan {
                start: lhs.span.start,
                end: rhs.span.end,
            };
            lhs = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::And,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Some(lhs)
    }

    fn parse_comparison_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_additive_expr()?;
        while let Some(op) = match self.peek_normal_kind() {
            Some(SyntaxKind::EqEq) => Some(BinaryOp::Eq),
            Some(SyntaxKind::NotEq) => Some(BinaryOp::NotEq),
            Some(SyntaxKind::Lt) => Some(BinaryOp::Lt),
            Some(SyntaxKind::LtEq) => Some(BinaryOp::LtEq),
            Some(SyntaxKind::Gt) => Some(BinaryOp::Gt),
            Some(SyntaxKind::GtEq) => Some(BinaryOp::GtEq),
            _ => None,
        } {
            self.bump_normal();
            let rhs = self.parse_additive_expr()?;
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
        Some(lhs)
    }

    fn parse_additive_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_mul_expr()?;
        while let Some(op) = match self.peek_normal_kind() {
            Some(SyntaxKind::Plus) => Some(BinaryOp::Add),
            Some(SyntaxKind::Minus) => Some(BinaryOp::Sub),
            _ => None,
        } {
            self.bump_normal();
            let rhs = self.parse_mul_expr()?;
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
        Some(lhs)
    }

    fn parse_mul_expr(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_unary_expr()?;
        while let Some(op) = match self.peek_normal_kind() {
            Some(SyntaxKind::Star) => Some(BinaryOp::Mul),
            Some(SyntaxKind::Slash) => Some(BinaryOp::Div),
            Some(SyntaxKind::Percent) => Some(BinaryOp::Mod),
            _ => None,
        } {
            self.bump_normal();
            let rhs = self.parse_unary_expr()?;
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
        Some(lhs)
    }

    fn parse_unary_expr(&mut self) -> Option<Expr> {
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
        let mut expr = self.parse_primary_expr()?;
        loop {
            if self.eat_normal(SyntaxKind::Dot).is_some() {
                let field = self.expect_label("field name")?;
                let span = ByteSpan {
                    start: expr.span.start,
                    end: field.span.end,
                };
                expr = Expr {
                    kind: ExprKind::Field {
                        base: Box::new(expr),
                        field,
                    },
                    span,
                };
            } else if !self.peek_is_newline_before_token()
                && self.peek_normal_kind() == Some(SyntaxKind::LParen)
            {
                let args = self.parse_call_args();
                let span = ByteSpan {
                    start: expr.span.start,
                    end: self.pos as u32,
                };
                expr = Expr {
                    kind: ExprKind::Call {
                        callee: Box::new(expr),
                        args,
                    },
                    span,
                };
            } else if !self.peek_is_newline_before_token()
                && self.peek_normal_kind() == Some(SyntaxKind::LBracket)
            {
                self.bump_normal(); // [
                let index = self.parse_expr()?;
                let close = self.expect_normal(SyntaxKind::RBracket, "`]`");
                let span = ByteSpan {
                    start: expr.span.start,
                    end: close.map_or(self.pos as u32, |c| c.span.end),
                };
                expr = Expr {
                    kind: ExprKind::Index {
                        base: Box::new(expr),
                        index: Box::new(index),
                    },
                    span,
                };
            } else {
                break;
            }
        }
        Some(expr)
    }

    fn parse_call_args(&mut self) -> Vec<CallArg> {
        let mut args = Vec::new();
        self.consume_trivia();
        self.start_node(SyntaxKind::ArgList);
        if self.expect_normal(SyntaxKind::LParen, "`(`").is_none() {
            self.finish_node();
            return args;
        }
        loop {
            if self.peek_normal_kind() == Some(SyntaxKind::RParen) || self.peek_normal().is_none() {
                break;
            }
            self.consume_trivia();
            self.start_node(SyntaxKind::Arg);
            // Check for named argument `<ident> = <expr>`
            let named = if let Some((kind, _, _, after_ident)) = self.peek_normal() {
                if kind == SyntaxKind::Ident || kind.is_keyword() {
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
                let name = self.expect_ident_or_kw("argument name");
                self.expect_normal(SyntaxKind::Eq, "`=`");
                let value = self.parse_expr();
                let span = self.finish_node();
                value.map(|v| CallArg { name, value: v, span })
            } else {
                let value = self.parse_expr();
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
                {
                    if let Some(extra) = self.parse_expr() {
                        let sp = extra.span;
                        args.push(CallArg {
                            name: None,
                            value: extra,
                            span: sp,
                        });
                    }
                }
            } else {
                break;
            }
            if self.eat_normal(SyntaxKind::Comma).is_none() {
                break;
            }
        }
        self.expect_normal(SyntaxKind::RParen, "`)`");
        self.finish_node();
        args
    }

    fn parse_primary_expr(&mut self) -> Option<Expr> {
        let (kind, _, _, _) = self.peek_normal()?;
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
                let midi = parse_scientific_pitch(&tok.text).unwrap_or(60.0);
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
                    self.parse_primary_expr()?
                };
                let span = self.finish_node();
                Some(Expr {
                    kind: ExprKind::Lambda {
                        params,
                        body: Box::new(body),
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
                        let Some(name) = self.expect_binding_name("lambda parameter") else {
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
                        params,
                        body: Box::new(body),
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
            SyntaxKind::LParen => {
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
                    let close = self.expect_normal(SyntaxKind::RParen, "`)`");
                    Some(Expr {
                        kind: ExprKind::List(elems),
                        span: ByteSpan {
                            start: open.span.start,
                            end: close.map_or(self.pos as u32, |c| c.span.end),
                        },
                    })
                } else {
                    let close = self.expect_normal(SyntaxKind::RParen, "`)`");
                    Some(Expr {
                        kind: first.kind,
                        span: ByteSpan {
                            start: open.span.start,
                            end: close.map_or(first.span.end, |c| c.span.end),
                        },
                    })
                }
            }
            SyntaxKind::LBracket => {
                let open = self.bump_normal()?;
                let mut elems = Vec::new();
                loop {
                    if self.peek_normal_kind() == Some(SyntaxKind::RBracket)
                        || self.peek_normal().is_none()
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
                let close = self.expect_normal(SyntaxKind::RBracket, "`]`");
                Some(Expr {
                    kind: ExprKind::List(elems),
                    span: ByteSpan {
                        start: open.span.start,
                        end: close.map_or(self.pos as u32, |c| c.span.end),
                    },
                })
            }
            SyntaxKind::LBrace => {
                if self.looks_like_record_literal() {
                    self.parse_record_expr()
                } else {
                    let open = self.bump_normal()?;
                    let (stmts, tail) = self.parse_block_contents();
                    let close = self.expect_normal(SyntaxKind::RBrace, "`}`");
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
                let then_branch = self.parse_primary_expr()?;
                let else_branch = if self.eat_normal(SyntaxKind::KwElse).is_some() {
                    self.parse_primary_expr().map(Box::new)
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
                let tok = self.bump_normal()?;
                self.error(
                    "E0114",
                    tok.span,
                    format!("expected expression, found `{}`", tok.text),
                );
                None
            }
        }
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
        self.consume_trivia();
        self.start_node(SyntaxKind::RecordExpr);
        self.bump_normal(); // {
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
                        "E0134",
                        tok.span,
                        format!(
                            "record keys are names or strings; write `\"{}\"` for a numeric key",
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
        self.expect_normal(SyntaxKind::RBrace, "`}`");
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
        "ticks", "beats", "dBTP", "LUFS", "kHz", "bpm", "Hz", "ms", "dB", "LU", "st", "%", "s",
        "c",
    ];
    for &u in UNITS {
        if let Some(after) = rem.strip_prefix(u) {
            if u == "%" || after.as_bytes().first().is_none_or(|b| !is_ident_continue(*b)) {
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

/// Uppercase pitch literal in normal mode: `[A-G][#b]?[0-9]`. A negative octave is not
/// accepted here because `A-1` must stay a subtraction when `A` is a binding.
fn scan_uppercase_pitch_lit(rem: &str) -> Option<usize> {
    let bytes = rem.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'A'..=b'G') {
        return None;
    }
    let mut i = 1;
    if matches!(bytes.get(i), Some(b'#' | b'b')) {
        i += 1;
    }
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
    let mut i = 1;
    if matches!(bytes.get(i), Some(b'#' | b'b')) {
        i += 1;
    }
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

/// True when a lexed string token ends with its closing (unescaped) quote.
fn string_lit_terminated(text: &str) -> bool {
    let bytes = text.as_bytes();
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

fn unquote_string(raw: &str) -> String {
    let body = raw.strip_prefix('"').unwrap_or(raw);
    let inner = if string_lit_terminated(raw) {
        body.strip_suffix('"').unwrap_or(body)
    } else {
        body
    };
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

fn unwrap_fx_list(expr: Expr) -> Vec<Expr> {
    match expr.kind {
        ExprKind::List(items) => items,
        _ => vec![expr],
    }
}
