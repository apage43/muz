//! Lossless concrete syntax tree (CST) preserving all whitespace and comment trivia.

use muz_types::ByteSpan;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SyntaxKind {
    // Trivia
    Whitespace,
    Newline,
    LineComment,
    BlockComment,

    // Keywords
    KwPiece,
    KwUse,
    KwAs,
    KwAsset,
    KwLet,
    KwFn,
    KwPub,
    KwMeter,
    KwTempo,
    KwKey,
    KwForm,
    KwHarmony,
    KwPatch,
    KwNode,
    KwOut,
    KwPart,
    KwIn,
    KwWith,
    KwScore,
    KwDrums,
    KwLyrics,
    KwOverride,
    KwBars,
    KwTrack,
    KwBus,
    KwAutomate,
    KwMute,
    KwCheck,
    KwPickup,
    KwGate,
    KwRamp,
    KwSmooth,
    KwLinear,
    KwTrue,
    KwFalse,
    KwIf,
    KwElse,
    KwReturn,

    // Literals & identifiers
    Ident,
    IntLit,
    FloatLit,
    UnitLit,
    StringLit,

    // Modal tokens
    ChordLit,
    PitchLit,
    DegreeLit,
    DurationLit,
    RestLit,
    MuteLit,
    DrumStepLit,

    // Punctuation & operators
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    LParen,
    RParen,
    Pipe,
    Comma,
    Colon,
    Semi,
    Dot,
    DotDot,
    DotDotDot,
    Arrow,
    FatArrow,
    TildeArrow,
    Tilde,
    Eq,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AmpAmp,
    PipePipe,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    At,
    Hash,
    HashLBrace,
    Bang,

    // Error / unknown token
    ErrorToken,

    // Composite CST node kinds
    SourceFile,
    PieceDecl,
    UseDecl,
    AssetDecl,
    LetDecl,
    FnDecl,
    MeterDecl,
    TempoDecl,
    KeyDecl,
    FormDecl,
    HarmonyDecl,
    PatchDecl,
    NodeStmt,
    OutStmt,
    PartDecl,
    OverrideDecl,
    TrackDecl,
    BusDecl,
    AutomateDecl,
    MuteDecl,
    CheckDecl,
    PickupDecl,
    TailDecl,
    GateDecl,
    ParamList,
    Param,
    ArgList,
    Arg,
    Block,
    RecordExpr,
    LambdaExpr,
    IndexExpr,
    ScoreBlock,
    ScoreBar,
    ScoreChord,
    ScoreNote,
    DrumsBlock,
    DrumLane,
    LyricsClause,
    WithClause,
    Interpolation,
    Expr,
    ErrorNode,
}

impl SyntaxKind {
    pub const fn is_trivia(self) -> bool {
        matches!(
            self,
            Self::Whitespace | Self::Newline | Self::LineComment | Self::BlockComment
        )
    }

    pub const fn is_comment(self) -> bool {
        matches!(self, Self::LineComment | Self::BlockComment)
    }

    pub const fn is_keyword(self) -> bool {
        matches!(
            self,
            Self::KwPiece
                | Self::KwUse
                | Self::KwAs
                | Self::KwAsset
                | Self::KwLet
                | Self::KwFn
                | Self::KwPub
                | Self::KwMeter
                | Self::KwTempo
                | Self::KwKey
                | Self::KwForm
                | Self::KwHarmony
                | Self::KwPatch
                | Self::KwNode
                | Self::KwOut
                | Self::KwPart
                | Self::KwIn
                | Self::KwWith
                | Self::KwScore
                | Self::KwDrums
                | Self::KwLyrics
                | Self::KwOverride
                | Self::KwBars
                | Self::KwTrack
                | Self::KwBus
                | Self::KwAutomate
                | Self::KwMute
                | Self::KwCheck
                | Self::KwPickup
                | Self::KwGate
                | Self::KwRamp
                | Self::KwSmooth
                | Self::KwLinear
                | Self::KwTrue
                | Self::KwFalse
                | Self::KwIf
                | Self::KwElse
                | Self::KwReturn
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxToken {
    pub kind: SyntaxKind,
    pub text: String,
    pub span: ByteSpan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyntaxElement {
    Node(SyntaxNode),
    Token(SyntaxToken),
}

impl SyntaxElement {
    pub fn span(&self) -> ByteSpan {
        match self {
            Self::Node(n) => n.span,
            Self::Token(t) => t.span,
        }
    }

    pub fn write_text(&self, out: &mut String) {
        match self {
            Self::Node(n) => n.write_text(out),
            Self::Token(t) => out.push_str(&t.text),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxNode {
    pub kind: SyntaxKind,
    pub span: ByteSpan,
    pub children: Vec<SyntaxElement>,
}

impl SyntaxNode {
    pub fn new(kind: SyntaxKind, start: u32, end: u32, children: Vec<SyntaxElement>) -> Self {
        Self {
            kind,
            span: ByteSpan { start, end },
            children,
        }
    }

    /// Reconstructs the exact source text covered by this CST node, including all trivia.
    pub fn text(&self) -> String {
        let mut out = String::with_capacity((self.span.end.saturating_sub(self.span.start)) as usize);
        self.write_text(&mut out);
        out
    }

    pub fn write_text(&self, out: &mut String) {
        for child in &self.children {
            child.write_text(out);
        }
    }

    /// Collects all leaf tokens in pre-order traversal.
    pub fn tokens(&self) -> Vec<&SyntaxToken> {
        let mut out = Vec::new();
        self.collect_tokens(&mut out);
        out
    }

    fn collect_tokens<'a>(&'a self, out: &mut Vec<&'a SyntaxToken>) {
        for child in &self.children {
            match child {
                SyntaxElement::Token(t) => out.push(t),
                SyntaxElement::Node(n) => n.collect_tokens(out),
            }
        }
    }

    /// Collects all comment tokens preserved anywhere inside this CST node.
    pub fn comments(&self) -> Vec<&SyntaxToken> {
        self.tokens()
            .into_iter()
            .filter(|t| t.kind.is_comment())
            .collect()
    }

    /// Finds the deepest token whose span matches `target`.
    pub fn token_at_span(&self, target: ByteSpan) -> Option<&SyntaxToken> {
        for child in &self.children {
            match child {
                SyntaxElement::Token(t) if t.span == target => return Some(t),
                SyntaxElement::Node(n)
                    if n.span.start <= target.start && n.span.end >= target.end =>
                {
                    if let Some(found) = n.token_at_span(target) {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Performs an `Iso` CST token splice: replaces only the exact byte span of a
/// token while preserving 100% of surrounding comments and whitespace trivia.
pub fn splice_token_span(src: &str, span: ByteSpan, replacement: &str) -> Result<String, &'static str> {
    let start = span.start as usize;
    let end = span.end as usize;
    if start > end || end > src.len() || !src.is_char_boundary(start) || !src.is_char_boundary(end) {
        return Err("invalid byte span for CST token splice");
    }
    let mut out = String::with_capacity(src.len() - (end - start) + replacement.len());
    out.push_str(&src[..start]);
    out.push_str(replacement);
    out.push_str(&src[end..]);
    Ok(out)
}
