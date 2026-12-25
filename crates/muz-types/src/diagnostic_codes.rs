//! The registry of diagnostic codes: every code `mz` reports, with its
//! severity and a short internal title.
//!
//! The title names what the code is about for people reading the source and
//! for tooling; the message a user sees is built where the diagnostic is
//! raised. A code is never reused for another meaning: a code that is no
//! longer raised moves to [`RETIRED_CODES`].
//!
//! Ranges by layer: `E01xx` syntax, `E02xx` semantic analysis and patches,
//! `E03xx`/`W03xx` the score compiler and evaluator, `E04xx` check rules,
//! `E05xx`/`W035x`-`W036x` rendering, devices, the daemon and performance.

use crate::DiagnosticSeverity;
use core::fmt;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

macro_rules! diagnostic_codes {
    ($($code:ident $severity:ident $title:literal,)*) => {
        /// A registered diagnostic code. Its text form (`"E0201"`) is the
        /// variant name; it serializes as that text.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum DiagCode {
            $(#[doc = $title] $code,)*
        }

        impl DiagCode {
            /// Every registered code, in ascending order.
            pub const ALL: &'static [DiagCode] = &[$(DiagCode::$code,)*];

            /// The code's text form, for example `"E0201"`.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(DiagCode::$code => stringify!($code),)*
                }
            }

            /// The severity the code is raised with.
            pub const fn severity(self) -> DiagnosticSeverity {
                match self {
                    $(DiagCode::$code => DiagnosticSeverity::$severity,)*
                }
            }

            /// A short internal title (not the user-facing message).
            pub const fn title(self) -> &'static str {
                match self {
                    $(DiagCode::$code => $title,)*
                }
            }

            /// The registered code whose text form is `code`.
            pub fn parse(code: &str) -> Option<DiagCode> {
                match code {
                    $(stringify!($code) => Some(DiagCode::$code),)*
                    _ => None,
                }
            }
        }
    };
}

diagnostic_codes! {
    // Syntax.
    E0001 Error "legacy `.muz` source file",
    E0002 Error "legacy string `phrase`/`drum_grid` call",
    E0100 Error "unterminated block comment",
    E0101 Error "unexpected token",
    E0102 Error "input after a single expression",
    E0103 Error "meter denominator not a power of two",
    E0104 Error "tempo literal not in bpm",
    E0105 Error "missing key root",
    E0106 Error "malformed chord symbol",
    E0107 Error "unknown patch kind",
    E0108 Error "unknown part kind",
    E0109 Error "unexpected clause in a part body",
    E0110 Error "unexpected token in a score block",
    E0111 Error "missing annotation name",
    E0112 Error "missing `:` after a drum lane name",
    E0113 Error "track without device and bus",
    E0114 Error "no expression",
    E0120 Error "`gate` used for a check declaration",
    E0130 Error "unterminated string literal",
    E0131 Error "unclosed bracket at end of file",
    E0132 Error "name reads as a pitch literal",
    E0133 Error "reserved word used as a name",
    E0134 Error "numeric record key",
    E0135 Error "comparator outside a check rule",
    E0136 Error "duplicate clause in a part body",
    E0137 Error "malformed `Vocal(...)` part kind",
    E0138 Error "count below one",
    E0139 Error "bar range on a meter override",
    E0140 Error "expression nested too deeply",
    E0141 Error "line continues an expression a line break ended",
    E0142 Error "missing statement separator",
    E0143 Error "pitch outside the MIDI range",
    E0144 Error "unknown override attribute",
    E0145 Error "grace note leading into nothing",
    E0146 Error "ending never played",
    E0147 Error "hairpin starting on a grace note",
    E0148 Error "drum lanes of a group with different bar counts",
    E0149 Error "formatter refused the source",
    E0150 Error "operator chain too long",
    // Semantic analysis and patches.
    E0201 Error "incompatible dimensions",
    E0202 Error "type mismatch",
    E0203 Error "undefined name in a patch",
    E0210 Error "stateful operator where state is not allowed",
    E0211 Error "patch without `out`",
    E0212 Error "`stereo(...)` outside a top-level `out`",
    E0213 Error "unknown patch operator",
    E0220 Error "`node` outside a patch",
    E0221 Error "module asset referenced inside a patch",
    E0230 Error "construct unsupported in a patch",
    E0231 Error "unknown field in a patch",
    E0232 Error "unknown patch operator argument",
    E0233 Error "duplicate patch operator argument",
    E0234 Error "too many patch operator arguments",
    E0235 Error "missing patch operator argument",
    E0236 Error "patch argument not constant",
    E0237 Error "invalid choice argument",
    E0238 Error "invalid delay line target",
    E0239 Error "delay line never written",
    E0240 Error "delay line written twice",
    E0241 Error "duplicate patch binding",
    E0242 Error "more than one `out`",
    E0243 Error "invalid oversampling factor",
    E0244 Error "automated compile-time parameter",
    E0245 Error "unknown patch instance parameter",
    E0246 Error "constant outside its domain",
    E0247 Error "invalid lookup table",
    E0248 Error "lookup table reads a signal",
    E0249 Error "engine rejected the patch program",
    E0250 Error "unknown type name",
    // Score compiler and evaluator.
    E0300 Error "source file unreadable",
    E0301 Error "module not loaded",
    E0302 Error "device or routing expression failed",
    E0303 Error "score expression failed",
    E0305 Error "unresolved automation target",
    E0306 Error "unknown automation parameter",
    E0307 Error "unresolved sidechain target",
    E0308 Error "invalid mute window",
    E0309 Error "fader level not finite",
    E0320 Error "undefined name",
    E0321 Error "unknown function",
    E0322 Error "unknown method",
    E0323 Error "unknown argument",
    E0324 Error "duplicate argument",
    E0325 Error "too many arguments",
    E0326 Error "missing argument",
    E0327 Error "argument of the wrong type",
    E0328 Error "value not callable",
    E0329 Error "index out of range",
    E0330 Error "value not indexable",
    E0331 Error "missing record field",
    E0332 Error "value without fields",
    E0333 Error "operand of the wrong type",
    E0334 Error "division by zero",
    E0335 Error "math domain error or overflow",
    E0336 Error "clamp bounds reversed",
    E0337 Error "explicit failure",
    E0338 Error "automation value not a curve",
    E0339 Error "empty automation curve",
    E0340 Error "unknown device",
    E0341 Error "unknown device parameter",
    E0342 Error "device parameter of the wrong dimension",
    E0343 Error "automation in an unknown section",
    E0344 Error "invalid automation bar range",
    E0345 Error "position outside its section or bar",
    E0346 Error "argument in the wrong unit",
    E0347 Error "argument out of range",
    E0348 Error "invalid parameter value",
    E0349 Error "unknown note field",
    E0350 Error "annotation does not match",
    E0351 Error "device in the wrong role",
    E0352 Error "sampler zone without a path",
    E0353 Error "value is not a modifier",
    E0354 Error "automation points out of order",
    E0355 Error "not a performance modifier",
    E0356 Error "unknown synth option",
    E0357 Error "recursion limit reached",
    E0358 Error "modifier argument out of range",
    E0359 Error "`with` item failed",
    E0360 Error "unknown section",
    E0361 Error "unknown section occurrence",
    E0362 Error "unknown part",
    E0363 Error "invalid bar range",
    E0364 Error "overlapping overrides",
    E0365 Error "notes past the end of their section",
    E0366 Error "conflicting voice modes",
    E0367 Error "duplicate name",
    E0368 Error "ambiguous name",
    E0369 Error "import cycle",
    E0370 Error "project file shadows a library module",
    E0371 Error "`pub` is not part of the language",
    E0372 Error "dependency cycle",
    E0373 Error "not a pattern",
    E0374 Error "duplicate route",
    E0375 Error "splice of the wrong type",
    E0376 Error "annotation of the wrong type",
    E0377 Error "unknown annotation",
    E0378 Error "velocity out of range",
    E0379 Error "unknown drum lane",
    E0380 Error "spine expression failed",
    E0381 Error "spine value of the wrong type",
    E0382 Error "invalid chord",
    E0383 Error "scale degree without a chord",
    E0384 Error "duplicate spine declaration",
    E0385 Error "meter change past its section or inside a bar",
    E0386 Error "invalid pickup",
    E0387 Error "pickup clashes with a `pickup` section",
    E0388 Error "invalid automation value",
    // Check rules.
    E0401 Error "check assertion failed to evaluate",
    E0410 Error "unknown check rule",
    E0411 Error "wrong number of check-rule arguments",
    E0412 Error "unknown check-rule argument",
    E0413 Error "duplicate check-rule argument",
    E0414 Error "check-rule argument in the wrong unit",
    E0415 Error "unsupported check-rule form",
    E0416 Error "check-rule argument not numeric",
    E0417 Error "check-rule argument failed to evaluate",
    E0418 Error "invalid check-rule bound",
    E0419 Error "unknown check target",
    E0420 Error "check target without a part",
    E0421 Error "invalid check scope or section",
    E0422 Error "check assertion not boolean",
    E0423 Error "check assertion message not a string",
    // Devices, rendering, the daemon and performance.
    E0500 Error "device cannot be built",
    E0516 Error "invalid performance program",
    E0517 Error "score cannot be lowered for performance",
    E0518 Error "onset before the start",
    E0519 Error "performed time out of range",
    E0520 Error "performance failed during a render",
    E0521 Error "device failed during a render",
    E0522 Error "vocal synthesis failed",
    E0523 Error "render graph error",
    E0524 Error "non-finite audio",
    E0525 Error "render failed",
    E0526 Error "unknown section to render",
    E0527 Error "ambiguous section to render",
    E0528 Error "unknown track or bus to capture",
    E0529 Error "plugin latency never settled",
    E0530 Error "plugin restart failed",
    E0531 Error "render cancelled",
    E0532 Error "external plugin failed",
    E0533 Error "capture could not be written",
    E0540 Error "no daemon running",
    E0541 Error "daemon serves another project",
    E0542 Error "in-process edit would bypass the daemon's lease",
    E0543 Error "work that runs only in-process",
    E0544 Error "sources changed under the daemon",
    E0545 Error "daemon client error",
    E0546 Error "daemon capture file unreadable",
    E0547 Error "working directory unreadable",
    E0548 Error "daemon could not be started",
    E0549 Error "started daemon never became ready",
    E0550 Error "performance program step limit",
    E0551 Error "no neighbouring note",
    E0552 Error "function cannot run as a performance modifier",
    E0553 Error "unbounded neighbour access in a modifier",
    E0554 Error "invalid note field access in a modifier",
    E0555 Error "performance program fault",
    E0556 Error "expression lane without a target",
    E0557 Error "conflicting expression lanes",
    E0558 Error "impossible string fingering or constraint",
    // Warnings.
    W0301 Warning "bar length differs from the meter",
    W0302 Warning "notes and lyric syllables differ in number",
    W0303 Warning "warning raised by the piece",
    W0310 Warning "unknown part in a partial project",
    W0311 Warning "rests past the end of their section",
    W0312 Warning "part routed to no track",
    W0313 Warning "duplicate drum lane",
    W0314 Warning "drum lanes with uneven steps",
    W0315 Warning "lyric word English pronunciation cannot read",
    W0316 Warning "part placed twice",
    W0317 Warning "pattern bars misaligned",
    W0318 Warning "unreferenced sibling file in directory compile",
    W0319 Warning "redundant explicit spine import",
    W0320 Warning "spine declaration shadows a core builtin",
    W0321 Warning "ambiguous track gain automation target",
    W0322 Warning "ignored imported timing",
    W0350 Warning "external asset not on this machine",
    W0351 Warning "expression lanes the instrument ignores",
    W0352 Warning "keyswitch that selects nothing",
    W0353 Warning "notes no zone or pad answers",
    W0354 Warning "written audio clipped",
    W0355 Warning "slurred bow span exceeds bow budget",
    W0356 Warning "string position exceeds comfortable reach",
    W0357 Warning "notes past the end of the explicit tail",
    W0358 Warning "note clamped at the start",
    W0359 Warning "voice stolen",
    W0362 Warning "unresolved plugin automation target",
    W0363 Warning "built-in voice sang a part with lyrics",
    W0364 Warning "vocal backend failed; built-in voice used",
    W0365 Warning "piece without tracks played on the default synth",
    W0366 Warning "checkpoint store unavailable",
    W0367 Warning "part could not be performed",
    W0368 Warning "vocal preview unavailable",
    W0369 Warning "notes a sampled instrument does not answer",
    W0370 Warning "multiple vibrato modifiers target the same notes",
    W0371 Warning "simultaneous same-pitch notes with different durations",
    W0372 Warning "events a plugin block had no room for",
}

/// Codes that are no longer raised. They stay reserved so they are never
/// given a new meaning.
pub const RETIRED_CODES: &[(&str, &str)] = &[(
    "W0360",
    "built-in synth rendered in place of a missing plugin",
)];

impl fmt::Display for DiagCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for DiagCode {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for DiagCode {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<DiagCode> for &str {
    fn eq(&self, other: &DiagCode) -> bool {
        *self == other.as_str()
    }
}

impl Serialize for DiagCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DiagCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CodeVisitor;
        impl serde::de::Visitor<'_> for CodeVisitor {
            type Value = DiagCode;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a registered diagnostic code such as \"E0201\"")
            }
            fn visit_str<E: serde::de::Error>(self, code: &str) -> Result<DiagCode, E> {
                DiagCode::parse(code)
                    .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Str(code), &self))
            }
        }
        deserializer.deserialize_str(CodeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_ascending_and_match_their_severity() {
        for pair in DiagCode::ALL.windows(2) {
            assert!(
                pair[0].as_str() < pair[1].as_str(),
                "{} then {}",
                pair[0],
                pair[1]
            );
        }
        for &code in DiagCode::ALL {
            let expected = match code.as_str().as_bytes()[0] {
                b'E' => DiagnosticSeverity::Error,
                b'W' => DiagnosticSeverity::Warning,
                _ => panic!("{code} has no E/W prefix"),
            };
            assert_eq!(code.severity(), expected, "{code}");
            assert!(!code.title().is_empty(), "{code}");
            assert_eq!(DiagCode::parse(code.as_str()), Some(code));
            assert!(
                RETIRED_CODES.iter().all(|(retired, _)| *retired != code),
                "{code} is both registered and retired"
            );
        }
        assert_eq!(DiagCode::parse("E9999"), None);
    }

    #[test]
    fn codes_serialize_as_their_text() {
        let json = serde_json::to_string(&DiagCode::E0201).unwrap();
        assert_eq!(json, "\"E0201\"");
        assert_eq!(
            serde_json::from_str::<DiagCode>(&json).unwrap(),
            DiagCode::E0201
        );
        assert!(serde_json::from_str::<DiagCode>("\"E9999\"").is_err());
    }
}
