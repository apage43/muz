//! Canonical CST formatter (`mz fmt`).
//!
//! Normalizes indentation and intra-line token spacing deterministically. Every
//! token, every comment and the line structure are kept; runs of blank lines
//! collapse to one and indentation is recomputed from bracket nesting and
//! statement continuation.
//!
//! [`format_source`] is the checked entry point: it re-parses its own output and
//! refuses (with an `E0149` diagnostic) unless the output parses cleanly, has
//! the same token sequence and produces the same AST up to source spans. The
//! grammar is whitespace-sensitive in a few places (score-mode note suffixes,
//! prefix slurs, `A #2` versus the pitch literal `A#2`), so this check is what
//! guarantees that formatting never changes meaning.

use crate::ast::SourceFile;
use crate::cst::{SyntaxElement, SyntaxKind, SyntaxNode, SyntaxToken};
use crate::parser::{ParseOutput, parse};
use muz_types::DiagCode;
use muz_types::{ByteSpan, Diagnostic, DiagnosticSeverity};
use serde_json::Value;

/// Diagnostic code for a formatter refusal (the source is left unchanged).
pub const FMT_REFUSAL_CODE: DiagCode = DiagCode::E0149;

/// Formats `.mz` source code canonically.
///
/// Returns `Err(diagnostics)` if the source has syntax errors, or a single
/// `E0149` diagnostic (spanned in `src`) if the formatted text would not parse to
/// the same program or would lose or alter a comment.
pub fn format_source(path: &str, src: &str) -> Result<String, Vec<Diagnostic>> {
    let parsed = parse(path, src);
    if has_errors(&parsed.diagnostics) {
        return Err(parsed.diagnostics);
    }
    let facts = AstFacts::collect(&parsed.file);
    let formatted = format_with_facts(&parsed.cst, &facts);
    verify_formatted(path, &parsed, &formatted).map_err(|r| vec![r.into_diagnostic(path)])?;
    Ok(formatted)
}

/// Formats a parsed lossless CST into canonical `.mz` source text while preserving all comments.
///
/// Unlike [`format_source`] this does not verify its output; use `format_source`
/// whenever the result is written back to disk.
pub fn format_cst(root: &SyntaxNode) -> String {
    // Spacing of index brackets and unary operators comes from the AST, which a bare
    // CST does not carry; re-parse the (lossless) text to recover it.
    let reparsed = parse("fmt.mz", &root.text());
    let facts = AstFacts::collect(&reparsed.file);
    format_with_facts(root, &facts)
}

// ============================================================================
// Refusal
// ============================================================================

/// Why the formatter refused to produce output.
#[derive(Clone, Debug, PartialEq)]
enum FmtRefusal {
    /// The formatted text has a parse error; `first` is the first of them and `at`
    /// the span of the corresponding token in the original source.
    OutputDoesNotParse { at: ByteSpan, first: Diagnostic },
    /// The formatted text lexes to a different token (or comment) sequence.
    TokensChanged {
        at: ByteSpan,
        expected: String,
        found: Option<String>,
    },
    /// The formatted text parses to a different AST (ignoring spans).
    MeaningChanged { at: ByteSpan },
}

/// Longest token excerpt quoted in a refusal message.
const EXCERPT_CHARS: usize = 32;

/// The first line of `text`, cut to [`EXCERPT_CHARS`] characters.
fn excerpt(text: &str) -> String {
    let line = text.lines().next().unwrap_or("");
    let mut out: String = line.chars().take(EXCERPT_CHARS).collect();
    if out.len() < text.len() {
        out.push_str("...");
    }
    out
}

impl FmtRefusal {
    fn into_diagnostic(self, path: &str) -> Diagnostic {
        let (span, message) = match self {
            Self::OutputDoesNotParse { at, first } => (
                at,
                format!(
                    "formatter output would not parse ({}: {}); file left unchanged",
                    first.code, first.message
                ),
            ),
            Self::TokensChanged {
                at,
                expected,
                found,
            } => (
                at,
                format!(
                    "formatter output would change token `{}` to `{}`; file left unchanged",
                    excerpt(&expected),
                    found
                        .as_deref()
                        .map_or_else(|| "end of file".to_owned(), excerpt)
                ),
            ),
            Self::MeaningChanged { at } => (
                at,
                "formatter output would change the meaning of this item; file left unchanged"
                    .to_owned(),
            ),
        };
        Diagnostic {
            code: FMT_REFUSAL_CODE.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: path.to_owned(),
            span,
            message,
        }
    }
}

fn has_errors(diagnostics: &[Diagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|d| d.severity == DiagnosticSeverity::Error)
}

fn verify_formatted(path: &str, original: &ParseOutput, formatted: &str) -> Result<(), FmtRefusal> {
    let reparsed = parse(path, formatted);

    // Tokens first: the CST is lossless even when the parse fails, and a token
    // mismatch can be reported at a span of the original source.
    let before = verified_tokens(&original.cst);
    let after = verified_tokens(&reparsed.cst);
    for (i, b) in before.iter().enumerate() {
        match after.get(i) {
            Some(a) if a.kind == b.kind && a.text == b.text => {}
            other => {
                return Err(FmtRefusal::TokensChanged {
                    at: b.span,
                    expected: b.text.clone(),
                    found: other.map(|a| a.text.clone()),
                });
            }
        }
    }
    let end = original.cst.span.end;
    let eof = ByteSpan { start: end, end };
    if let Some(extra) = after.get(before.len()) {
        return Err(FmtRefusal::TokensChanged {
            at: eof,
            expected: String::new(),
            found: Some(extra.text.clone()),
        });
    }

    if let Some(first) = reparsed
        .diagnostics
        .iter()
        .find(|d| d.severity == DiagnosticSeverity::Error)
    {
        // Same tokens in the same order: the token the error starts in has the
        // same index in the original.
        let k = after.partition_point(|t| t.span.end <= first.span.start);
        let at = before.get(k).map_or(eof, |t| t.span);
        return Err(FmtRefusal::OutputDoesNotParse {
            at,
            first: first.clone(),
        });
    }

    if original.file.items.len() != reparsed.file.items.len() {
        return Err(FmtRefusal::MeaningChanged {
            at: original.cst.span,
        });
    }
    for (b, a) in original.file.items.iter().zip(&reparsed.file.items) {
        match (spanless(b), spanless(a)) {
            (Some(x), Some(y)) if x == y => {}
            // Unequal, or not comparable: never assume the meaning survived.
            _ => return Err(FmtRefusal::MeaningChanged { at: b.span() }),
        }
    }
    Ok(())
}

/// Every token except whitespace and newlines, in source order. Comments are
/// included so that a lost or altered comment is refused like a changed token.
fn verified_tokens(root: &SyntaxNode) -> Vec<&SyntaxToken> {
    root.tokens()
        .into_iter()
        .filter(|t| !matches!(t.kind, SyntaxKind::Whitespace | SyntaxKind::Newline))
        .collect()
}

/// Structural value of an AST fragment with every `ByteSpan` erased.
/// `None` if the fragment cannot be serialized.
fn spanless<T: serde::Serialize>(item: &T) -> Option<Value> {
    let mut v = serde_json::to_value(item).ok()?;
    erase_spans(&mut v);
    Some(v)
}

/// Returns the `(start, end)` of a serialized `ByteSpan` (an object with exactly
/// those two integer fields; no other AST type has that shape).
fn as_span(v: &Value) -> Option<(u32, u32)> {
    let m = v.as_object()?;
    if m.len() != 2 {
        return None;
    }
    let s = m.get("start")?.as_u64()?;
    let e = m.get("end")?.as_u64()?;
    Some((u32::try_from(s).ok()?, u32::try_from(e).ok()?))
}

fn erase_spans(v: &mut Value) {
    if as_span(v).is_some() {
        *v = Value::Null;
        return;
    }
    match v {
        Value::Array(xs) => xs.iter_mut().for_each(erase_spans),
        Value::Object(m) => m.values_mut().for_each(erase_spans),
        _ => {}
    }
}

// ============================================================================
// Facts from the AST that the CST does not record
// ============================================================================

/// Byte offsets the spacing rules need but the CST does not mark.
#[derive(Default)]
struct AstFacts {
    /// `base.span.end` of every index expression; the next `[` opens the index.
    index_after: Vec<u32>,
    /// `expr.span.start` of the operand of every unary `-` / `+`; the code token
    /// just before it is the operator. (A parenthesised unary expression takes the
    /// span of its parentheses, so the expression's own start is not the operator.)
    unary_operand_at: Vec<u32>,
    /// `lhs.span.end` of every binary expression; the next operator token is its
    /// operator.
    binary_after: Vec<u32>,
}

impl AstFacts {
    fn collect(file: &SourceFile) -> Self {
        let mut facts = Self::default();
        if let Ok(v) = serde_json::to_value(file) {
            facts.walk(&v);
        }
        facts.index_after.sort_unstable();
        facts.binary_after.sort_unstable();
        facts
    }

    fn walk(&mut self, v: &Value) {
        match v {
            Value::Object(m) => {
                // An `Expr` serializes as `{ kind, span }`.
                if m.len() == 2
                    && m.get("span").and_then(as_span).is_some()
                    && let Some(kind) = m.get("kind")
                {
                    self.inspect_expr(kind);
                }
                m.values().for_each(|x| self.walk(x));
            }
            Value::Array(xs) => xs.iter().for_each(|x| self.walk(x)),
            _ => {}
        }
    }

    fn inspect_expr(&mut self, kind: &Value) {
        let end_of =
            |e: Option<&Value>| e.and_then(|e| e.get("span")).and_then(as_span).map(|s| s.1);
        if let Some(u) = kind.get("Unary") {
            if matches!(u.get("op").and_then(Value::as_str), Some("Neg" | "Pos"))
                && let Some(start) = u.get("expr").and_then(|e| e.get("span")).and_then(as_span)
            {
                self.unary_operand_at.push(start.0);
            }
        } else if let Some(ix) = kind.get("Index") {
            if let Some(end) = end_of(ix.get("base")) {
                self.index_after.push(end);
            }
        } else if let Some(b) = kind.get("Binary")
            && let Some(end) = end_of(b.get("lhs"))
        {
            self.binary_after.push(end);
        }
    }
}

// ============================================================================
// Token flattening
// ============================================================================

/// What the AST says about a token beyond its kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Plain,
    /// `[` opening an index expression `x[i]`.
    IndexOpen,
    /// Unary `-` / `+`.
    UnaryOp,
    /// The operator of a binary expression (`-`, `*`, `&&`, `->`, ...).
    BinaryOp,
}

#[derive(Clone)]
struct FlatTok<'a> {
    tok: &'a SyntaxToken,
    parent: SyntaxKind,
    /// A suffix token of a score note or chord (duration, tie, glide, slur paren,
    /// `@annotation`, ...). The score parser reads these only when they are glued to
    /// the preceding token, so they must never be separated from it.
    note_suffix: bool,
    role: Role,
}

fn flatten<'a>(node: &'a SyntaxNode, out: &mut Vec<FlatTok<'a>>) {
    let is_note = matches!(node.kind, SyntaxKind::ScoreNote | SyntaxKind::DrumStep);
    let is_chord = node.kind == SyntaxKind::ScoreChord;
    let mut seen_first = false;
    let mut chord_closed = false;
    for child in &node.children {
        match child {
            SyntaxElement::Token(tok) => {
                let code = !tok.kind.is_trivia();
                let note_suffix = code && ((is_note && seen_first) || (is_chord && chord_closed));
                if code {
                    seen_first = true;
                    if is_chord && tok.kind == SyntaxKind::RBracket {
                        chord_closed = true;
                    }
                }
                out.push(FlatTok {
                    tok,
                    parent: node.kind,
                    note_suffix,
                    role: Role::Plain,
                });
            }
            SyntaxElement::Node(sub) => {
                seen_first = true;
                flatten(sub, out);
            }
        }
    }
}

fn is_binary_operator(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::Plus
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
            | SyntaxKind::DotDot
            | SyntaxKind::Arrow
            | SyntaxKind::At
    )
}

/// Marks index brackets and unary/binary `+`/`-` using the AST facts.
fn assign_roles(flat: &mut [FlatTok<'_>], facts: &AstFacts) {
    let code: Vec<usize> = (0..flat.len())
        .filter(|&i| !flat[i].tok.kind.is_trivia())
        .collect();
    // First code token starting at or after `offset`.
    let next_code_at = |offset: u32| -> Option<usize> {
        let k = code.partition_point(|&i| flat[i].tok.span.start < offset);
        code.get(k).copied()
    };
    let mut marks: Vec<(usize, Role)> = Vec::new();
    for &end in &facts.index_after {
        if let Some(i) = next_code_at(end)
            && flat[i].tok.kind == SyntaxKind::LBracket
        {
            marks.push((i, Role::IndexOpen));
        }
    }
    for &end in &facts.binary_after {
        if let Some(i) = next_code_at(end)
            && is_binary_operator(flat[i].tok.kind)
        {
            marks.push((i, Role::BinaryOp));
        }
    }
    for &start in &facts.unary_operand_at {
        let k = code.partition_point(|&i| flat[i].tok.span.start < start);
        if let Some(&i) = k.checked_sub(1).and_then(|k| code.get(k))
            && matches!(flat[i].tok.kind, SyntaxKind::Plus | SyntaxKind::Minus)
        {
            marks.push((i, Role::UnaryOp));
        }
    }
    for (i, role) in marks {
        flat[i].role = role;
    }
}

// ============================================================================
// Layout
// ============================================================================

fn format_with_facts(root: &SyntaxNode, facts: &AstFacts) -> String {
    let mut flat = Vec::new();
    flatten(root, &mut flat);
    assign_roles(&mut flat, facts);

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
    let mut layout = Layout::default();
    let mut blank_pending = false;
    let mut emitted_any = false;

    for (li, line) in lines.iter().enumerate() {
        if line.is_empty() {
            if emitted_any {
                blank_pending = true;
            }
            continue;
        }

        let first_code = line.iter().find(|t| !t.tok.kind.is_comment());
        let starts_with_closer = first_code.is_some_and(is_closer);
        if blank_pending && !starts_with_closer {
            out.push('\n');
        }
        blank_pending = false;

        let indent = match first_code {
            Some(first) => layout.indent_for(Some(first)),
            // A comment-only line takes the indentation of the code line it introduces,
            // unless that line closes a bracket.
            None => {
                let next_first = lines[li + 1..]
                    .iter()
                    .find_map(|l| l.iter().find(|t| !t.tok.kind.is_comment()));
                match next_first {
                    Some(n) if !is_closer(n) => layout.indent_for(Some(n)),
                    _ => layout.indent_for(None),
                }
            }
        };
        for _ in 0..(indent * 2) {
            out.push(' ');
        }

        let mut prev_code: Option<&FlatTok<'_>> = None;
        let mut prev_prev_code: Option<&FlatTok<'_>> = None;
        for (i, item) in line.iter().enumerate() {
            if i > 0 && needs_space(&line[i - 1], item, prev_prev_code) {
                out.push(' ');
            }
            out.push_str(&item.tok.text);
            if !item.tok.kind.is_comment() {
                prev_prev_code = prev_code;
                prev_code = Some(item);
            }
        }
        out.push('\n');
        emitted_any = true;

        if first_code.is_some() {
            layout.after_line(line, indent);
        }
    }

    out
}

/// An unclosed bracket.
struct Open {
    kind: SyntaxKind,
    parent: SyntaxKind,
    /// Indentation of the line that opened it.
    indent: usize,
    /// Index of the code line that opened it.
    line: usize,
}

/// Bracket and continuation state carried from line to line.
#[derive(Default)]
struct Layout {
    open: Vec<Open>,
    /// Kind and parent of the last code token of the previous code line.
    prev_last: Option<(SyntaxKind, SyntaxKind)>,
    /// Number of code lines laid out so far.
    code_lines: usize,
}

impl Layout {
    fn indent_for(&self, first: Option<&FlatTok<'_>>) -> usize {
        if first.is_some_and(is_closer) {
            return self.open.last().map_or(0, |o| o.indent);
        }
        let base = self.open.last().map_or(0, |o| o.indent + 1);
        // A bracket opened on the line before already indents this line one level;
        // continuing that same line (`map(xs, fn(v) =>`) does not add another.
        let fresh = self
            .open
            .last()
            .is_some_and(|o| o.line + 1 == self.code_lines);
        base + usize::from(!fresh && self.continues(first))
    }

    /// Whether a line starting with `first` continues the statement of the line before.
    fn continues(&self, first: Option<&FlatTok<'_>>) -> bool {
        if let Some(f) = first
            && !is_modal(f.parent)
        {
            // `-> stage` pipeline lines, `.method()` chains and lines that start
            // with the operator of a binary expression begun on the line before.
            if matches!(f.tok.kind, SyntaxKind::Arrow | SyntaxKind::Dot) || f.role == Role::BinaryOp
            {
                return true;
            }
            // `lyrics` on the line after `part lead : Vocal(...) = tune`.
            if f.parent == SyntaxKind::LyricsClause
                && f.tok.kind == SyntaxKind::KwLyrics
                && self.open.is_empty()
            {
                return true;
            }
            // Bars of a multi-line `harmony` declaration, unless its braces
            // (`harmony v = { ... }`) already indent them.
            if f.tok.kind == SyntaxKind::Pipe
                && f.parent == SyntaxKind::HarmonyDecl
                && !self
                    .open
                    .last()
                    .is_some_and(|o| o.parent == SyntaxKind::HarmonyDecl)
            {
                return true;
            }
        }
        let Some((kind, parent)) = self.prev_last else {
            return false;
        };
        if is_modal(parent) {
            return false;
        }
        match kind {
            SyntaxKind::Eq
            | SyntaxKind::FatArrow
            | SyntaxKind::Arrow
            | SyntaxKind::Colon
            | SyntaxKind::At
            | SyntaxKind::DotDot
            | SyntaxKind::Plus
            | SyntaxKind::Minus
            | SyntaxKind::Star
            | SyntaxKind::Slash
            | SyntaxKind::Percent
            | SyntaxKind::AmpAmp
            | SyntaxKind::PipePipe
            | SyntaxKind::EqEq
            | SyntaxKind::NotEq
            | SyntaxKind::Lt
            | SyntaxKind::LtEq
            | SyntaxKind::Gt
            | SyntaxKind::GtEq => true,
            // A trailing comma continues a declaration (`check a: x(),` / `with a(),`)
            // but only separates entries inside brackets and record literals.
            SyntaxKind::Comma => self.in_statement_context(),
            _ => false,
        }
    }

    fn in_statement_context(&self) -> bool {
        match self.open.last() {
            None => true,
            Some(o) => o.kind == SyntaxKind::LBrace && o.parent != SyntaxKind::RecordExpr,
        }
    }

    fn after_line(&mut self, line: &[FlatTok<'_>], indent: usize) {
        for t in line {
            if is_opener(t) {
                self.open.push(Open {
                    kind: t.tok.kind,
                    parent: t.parent,
                    indent,
                    line: self.code_lines,
                });
            } else if is_closer(t) {
                self.open.pop();
            }
        }
        if let Some(last) = line.iter().rev().find(|t| !t.tok.kind.is_comment()) {
            self.prev_last = Some((last.tok.kind, last.parent));
        }
        self.code_lines += 1;
    }
}

/// Score and drum notation nodes, whose brackets are slurs and chords rather than nesting.
fn is_modal(parent: SyntaxKind) -> bool {
    matches!(
        parent,
        SyntaxKind::ScoreBlock
            | SyntaxKind::ScoreBar
            | SyntaxKind::ScoreChord
            | SyntaxKind::ScoreNote
            | SyntaxKind::DrumsBlock
            | SyntaxKind::DrumLane
            | SyntaxKind::DrumStep
    )
}

fn is_opener(t: &FlatTok<'_>) -> bool {
    match t.tok.kind {
        SyntaxKind::LBrace | SyntaxKind::HashLBrace => true,
        SyntaxKind::LParen | SyntaxKind::LBracket => !is_modal(t.parent),
        _ => false,
    }
}

fn is_closer(t: &FlatTok<'_>) -> bool {
    match t.tok.kind {
        SyntaxKind::RBrace => true,
        SyntaxKind::RParen | SyntaxKind::RBracket => !is_modal(t.parent),
        _ => false,
    }
}

// ============================================================================
// Spacing
// ============================================================================

fn needs_space(prev: &FlatTok<'_>, curr: &FlatTok<'_>, before_prev: Option<&FlatTok<'_>>) -> bool {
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

    // Score note suffixes are only read when glued (`e5:q(`, `c4:q@mf@vel(80%)`, `e4~`).
    if curr.note_suffix {
        return false;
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
    // A repeat ending is only read glued to its barline (`|1`, `|2`).
    if ck == SyntaxKind::EndingLit {
        return false;
    }

    // Bar-level slur parens. A `(` glued to a note is a postfix slur on that note, so
    // a prefix slur must stay apart from what precedes it: `e5:q (g5:q f#5:q)`.
    if curr.parent == SyntaxKind::ScoreBar {
        if ck == SyntaxKind::LParen {
            return true;
        }
        if ck == SyntaxKind::RParen {
            return false;
        }
    }
    if pk == SyntaxKind::LParen {
        match prev.parent {
            SyntaxKind::ScoreBar => return false,
            SyntaxKind::ScoreNote | SyntaxKind::ScoreChord => return true,
            _ => {}
        }
    }

    // Inside score notes/chords
    if matches!(curr.parent, SyntaxKind::ScoreNote | SyntaxKind::ScoreChord)
        || matches!(prev.parent, SyntaxKind::ScoreNote | SyntaxKind::ScoreChord)
    {
        if pk == SyntaxKind::TildeArrow
            || ck == SyntaxKind::TildeArrow
            || pk == SyntaxKind::Tilde
            || ck == SyntaxKind::Tilde
        {
            return false;
        }
        if (pk == SyntaxKind::LBracket && prev.parent == SyntaxKind::ScoreChord)
            || (ck == SyntaxKind::RBracket && curr.parent == SyntaxKind::ScoreChord)
        {
            return false;
        }
        if pk == SyntaxKind::At
            && matches!(prev.parent, SyntaxKind::ScoreNote | SyntaxKind::ScoreChord)
        {
            return false;
        }
    }

    // `A #2` must not become the pitch literal `A#2`.
    if ck == SyntaxKind::Hash {
        return is_pitch_letter(prev.tok);
    }

    // Standard tight delimiters
    if matches!(
        ck,
        SyntaxKind::Comma
            | SyntaxKind::Semi
            | SyntaxKind::RParen
            | SyntaxKind::RBracket
            | SyntaxKind::Dot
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

    // Empty braces `{}`
    if pk == SyntaxKind::LBrace && ck == SyntaxKind::RBrace {
        return false;
    }

    // Index `x[i]`, call `f(x)`, parameter list `fn bars(n)` (whatever the name's token kind)
    if ck == SyntaxKind::LBracket && curr.role == Role::IndexOpen {
        return false;
    }
    if ck == SyntaxKind::LParen
        && (matches!(curr.parent, SyntaxKind::ArgList | SyntaxKind::ParamList)
            || matches!(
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
            ))
    {
        return false;
    }

    // Colons
    if ck == SyntaxKind::Colon {
        // Space before `:` in `patch foo(...) : Instrument` and `part foo in bar : Poly`
        return matches!(curr.parent, SyntaxKind::PatchDecl | SyntaxKind::PartDecl);
    }
    if pk == SyntaxKind::Colon {
        // Tight `intro:4` in `form`
        return prev.parent != SyntaxKind::FormDecl;
    }

    // Slash: tight in `4/4` meter, spaced in `override chorus#2 / gtr_rhythm` and arithmetic
    if pk == SyntaxKind::Slash || ck == SyntaxKind::Slash {
        if prev.parent == SyntaxKind::MeterDecl || curr.parent == SyntaxKind::MeterDecl {
            return false;
        }
        if prev.parent == SyntaxKind::Block
            && matches!(pk, SyntaxKind::IntLit | SyntaxKind::Slash)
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
        match prev.role {
            Role::UnaryOp => return false,
            Role::BinaryOp => return true,
            _ if unary_position(before_prev.map(|t| t.tok.kind)) => return false,
            _ => {}
        }
    }

    // Default: separate adjacent tokens with a single space.
    true
}

/// Fallback for `+`/`-` the AST does not cover: unary after an operator or opener.
fn unary_position(before: Option<SyntaxKind>) -> bool {
    matches!(
        before,
        None | Some(
            SyntaxKind::LParen
                | SyntaxKind::LBracket
                | SyntaxKind::LBrace
                | SyntaxKind::Comma
                | SyntaxKind::Eq
                | SyntaxKind::Colon
                | SyntaxKind::At
                | SyntaxKind::Arrow
                | SyntaxKind::FatArrow
                | SyntaxKind::DotDot
                | SyntaxKind::EqEq
                | SyntaxKind::NotEq
                | SyntaxKind::Lt
                | SyntaxKind::LtEq
                | SyntaxKind::Gt
                | SyntaxKind::GtEq
                | SyntaxKind::AmpAmp
                | SyntaxKind::PipePipe
                | SyntaxKind::Pipe
                | SyntaxKind::Plus
                | SyntaxKind::Minus
                | SyntaxKind::Star
                | SyntaxKind::Slash
                | SyntaxKind::Percent
                | SyntaxKind::KwOut
                | SyntaxKind::KwReturn
                | SyntaxKind::KwElse
        )
    )
}

/// A one-letter `A`..`G` token, which `#` plus a digit would turn into a pitch literal.
fn is_pitch_letter(tok: &SyntaxToken) -> bool {
    matches!(tok.text.as_bytes(), [b'A'..=b'G'])
}

#[cfg(test)]
#[allow(non_snake_case)]
mod S_fmt_verify_tests {
    use super::*;

    const SLUR_HEAD: &str = "piece slur\nmeter 4/4\ntempo 120bpm\nform a:1\n";

    fn refusal(src: &str, candidate: &str) -> Option<FmtRefusal> {
        let parsed = parse("probe.mz", src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        verify_formatted("probe.mz", &parsed, candidate).err()
    }

    #[test]
    fn gluing_a_prefix_slur_onto_the_previous_note_is_refused_as_a_meaning_change() {
        let body = |bar: &str| {
            format!("{SLUR_HEAD}part lead in a : MonoLegato {{\n  score {{\n    {bar}\n  }}\n}}\n")
        };
        let src = body("| e5:q (g5:q f#5:q) e5:q |");
        assert_eq!(
            refusal(&src, &body("|   e5:q   (g5:q f#5:q)   e5:q |")),
            None
        );
        let r = refusal(&src, &body("| e5:q(g5:q f#5:q) e5:q |"));
        assert!(
            matches!(r, Some(FmtRefusal::MeaningChanged { .. })),
            "{r:?}"
        );
        let d = r.unwrap().into_diagnostic("probe.mz");
        assert_eq!(d.code, FMT_REFUSAL_CODE);
        assert_eq!(
            &src[d.span.start as usize..d.span.start as usize + 4],
            "part"
        );
    }

    #[test]
    fn gluing_a_section_occurrence_into_a_pitch_literal_keeps_its_meaning() {
        // `A#2` lexes as a pitch literal, but in section position the parser reads it as
        // occurrence 2 of `A`, with the same tokens as `A #2`.
        let src = "form A:4 B:4 A:4\npart p in A #2 = score { | c4:w | }\n";
        let r = refusal(
            src,
            "form A:4 B:4 A:4\npart p in A#2 = score { | c4:w | }\n",
        );
        assert_eq!(r, None);
    }

    #[test]
    fn a_parse_error_in_the_output_is_reported_at_the_original_token() {
        // Same tokens, but a newline before `(` ends the statement, so `(1)` is
        // stranded at top level.
        let src = "let a =        f(1)\n";
        let candidate = "let a = f\n(1)\n";
        let r = refusal(src, candidate);
        let Some(FmtRefusal::OutputDoesNotParse { at, first }) = r.clone() else {
            panic!("{r:?}");
        };
        // The error's own span is an offset into the formatted text; the refusal
        // points at the same token in the original.
        let formatted_tok = &candidate[first.span.start as usize..];
        let original_tok = &src[at.start as usize..at.end as usize];
        assert!(
            formatted_tok.starts_with(original_tok),
            "{original_tok:?} vs {formatted_tok:?}"
        );
        assert!(at.start >= 10, "{at:?} must point past the first line");
        let d = r.unwrap().into_diagnostic("probe.mz");
        assert_eq!(d.span, at);
    }

    #[test]
    fn a_dropped_or_altered_comment_is_refused() {
        let src = "let a = 1 // keep me\n/* and me */\nlet b = 2\n";
        assert_eq!(refusal(src, src), None);
        let r = refusal(src, "let a = 1\n/* and me */\nlet b = 2\n");
        assert!(
            matches!(&r, Some(FmtRefusal::TokensChanged { expected, .. }) if expected == "// keep me"),
            "{r:?}"
        );
        let r = refusal(src, "let a = 1 // keep me\n/* and  me */\nlet b = 2\n");
        assert!(matches!(r, Some(FmtRefusal::TokensChanged { .. })), "{r:?}");
    }

    #[test]
    fn refusal_messages_quote_at_most_one_short_line() {
        let long = "x".repeat(200);
        let d = FmtRefusal::TokensChanged {
            at: ByteSpan { start: 0, end: 1 },
            expected: format!("\"{long}\nmore"),
            found: Some(format!("{long}2")),
        }
        .into_diagnostic("probe.mz");
        assert!(d.message.len() < 160, "{}", d.message);
        assert!(!d.message.contains('\n'), "{}", d.message);
    }

    #[test]
    fn a_relexed_token_stream_is_refused() {
        // `1 / 2beats` (division) versus the rational literal `1/2beats`.
        let src = "let half = 1 / 2beats\n";
        let r = refusal(src, "let half = 1/2beats\n");
        assert!(
            matches!(&r, Some(FmtRefusal::TokensChanged { expected, found, .. })
                if expected == "1" && found.as_deref() == Some("1/2beats")),
            "{r:?}"
        );
    }

    #[test]
    fn format_source_reports_parse_errors_unchanged() {
        let err = format_source("probe.mz", "let = 3\n").unwrap_err();
        assert!(err.iter().all(|d| d.code != FMT_REFUSAL_CODE), "{err:?}");
    }
}
