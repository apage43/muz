//! Prosodic lyrics tokenizer lowering `lyrics "..."` (with melisma `~` and bar `|`
//! markers) into orthogonal `SyllableSpan`s (`onset_consonants`, `nucleus_vowel`, `coda_consonants`).

use crate::{ScoreEvent, SyllableSpan};
use muz_types::{ScoreTick, TickSpan};

/// Splits an English/ASCII syllable word into `(onset_consonants, nucleus_vowel, coda_consonants)`.
pub fn split_syllable_phones(word: &str) -> (Vec<String>, String, Vec<String>) {
    let cleaned: String = word
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        return (Vec::new(), "AH".to_owned(), Vec::new());
    }

    let bytes = cleaned.as_bytes();
    let is_vowel = |b: u8| matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y');

    // Find first vowel cluster (treating leading `y` as onset consonant).
    let mut v_start = None;
    for (i, &b) in bytes.iter().enumerate() {
        if is_vowel(b) && !(i == 0 && b == b'y') {
            v_start = Some(i);
            break;
        }
    }

    let Some(vs) = v_start else {
        // Consonants only (e.g., hum/shh)
        let onset = bytes
            .iter()
            .map(|&b| (b as char).to_ascii_uppercase().to_string())
            .collect();
        return (onset, "AH".to_owned(), Vec::new());
    };

    let mut v_end = vs + 1;
    while v_end < bytes.len() && is_vowel(bytes[v_end]) {
        v_end += 1;
    }

    // Handle trailing silent 'e' as part of vowel pattern when preceded by consonant (e.g. `home`)
    let mut coda_end = bytes.len();
    let has_silent_e = coda_end > v_end + 1 && bytes[coda_end - 1] == b'e';
    if has_silent_e {
        coda_end -= 1;
    }

    let onset_str = &cleaned[..vs];
    let vowel_str = &cleaned[vs..v_end];
    let coda_str = &cleaned[v_end..coda_end];

    let onset = map_consonant_cluster(onset_str);
    let nucleus = map_vowel_cluster(vowel_str, has_silent_e);
    let coda = map_consonant_cluster(coda_str);
    (onset, nucleus, coda)
}

fn map_vowel_cluster(v: &str, silent_e: bool) -> String {
    match (v, silent_e) {
        ("a", true) | ("ai", _) | ("ay", _) | ("ei", _) => "EY".to_owned(),
        ("e", true) | ("ee", _) | ("ea", _) => "IY".to_owned(),
        ("i", true) | ("ie", _) | ("igh", _) => "AY".to_owned(),
        ("o", true) | ("oa", _) | ("ow", _) | ("oe", _) => "OW".to_owned(),
        ("u", true) | ("oo", _) | ("ue", _) | ("ew", _) => "UW".to_owned(),
        ("ou", _) => "AW".to_owned(),
        ("oi", _) | ("oy", _) => "OY".to_owned(),
        ("a", false) => "AE".to_owned(),
        ("e", false) => "EH".to_owned(),
        ("i", false) | ("y", _) => "IH".to_owned(),
        ("o", false) => "AO".to_owned(),
        ("u", false) => "AH".to_owned(),
        _ => v.to_ascii_uppercase(),
    }
}

fn map_consonant_cluster(c: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = c.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() {
            let pair = &c[i..i + 2];
            let digraph = match pair {
                "sh" => Some("SH"),
                "ch" => Some("CH"),
                "th" => Some("TH"),
                "ng" => Some("NG"),
                "ph" => Some("F"),
                "ck" => Some("K"),
                "wh" => Some("W"),
                _ => None,
            };
            if let Some(ph) = digraph {
                out.push(ph.to_owned());
                i += 2;
                continue;
            }
        }
        // Collapse doubled consonants (e.g. `ll`, `tt`)
        if i + 1 < bytes.len() && bytes[i] == bytes[i + 1] {
            i += 1;
        }
        let ph = match bytes[i] {
            b'c' => "K",
            b'q' => "K",
            b'x' => "KS",
            other => {
                out.push((other as char).to_ascii_uppercase().to_string());
                i += 1;
                continue;
            }
        };
        out.push(ph.to_owned());
        i += 1;
    }
    out
}

/// Aligns a `.mz` `lyrics "..."` string with melodic `ScoreEvent::Voicing` spans.
///
/// - Each syllable token maps to the next voicing event.
/// - `~` (melisma) extends the previous syllable's `TickSpan.end` across the next voicing event.
/// - `|` acts as an optional barline marker aligning cleanly to the next bar boundary if needed.
pub fn align_lyrics_to_events(
    lyrics: &str,
    events: &[ScoreEvent],
    bar_ticks: ScoreTick,
    section_start: ScoreTick,
) -> Vec<SyllableSpan> {
    let spans: Vec<TickSpan> = events
        .iter()
        .map(|ev| match ev {
            ScoreEvent::Voicing { at, dur, .. } => TickSpan {
                start: *at,
                end: ScoreTick(at.0 + dur.0),
            },
        })
        .collect();

    let mut out: Vec<SyllableSpan> = Vec::new();
    let mut ev_idx = 0usize;
    let mut bar_idx: i64 = 0;
    let has_barlines = lyrics.contains('|');

    for raw_tok in lyrics.split_whitespace() {
        let bar_end = ScoreTick(section_start.0 + (bar_idx + 1) * bar_ticks.0);
        if raw_tok == "|" {
            bar_idx += 1;
            let next_bar_start = ScoreTick(section_start.0 + bar_idx * bar_ticks.0);
            while ev_idx < spans.len() && spans[ev_idx].start < next_bar_start {
                ev_idx += 1;
            }
            continue;
        }
        if raw_tok == "~" || raw_tok == "_" {
            // Melisma extension: stretch the previous syllable over the next voicing event
            // without crossing an explicit barline boundary.
            if ev_idx < spans.len() && (!has_barlines || spans[ev_idx].start < bar_end) {
                if let Some(last) = out.last_mut() {
                    last.span.end = spans[ev_idx].end;
                }
                ev_idx += 1;
            }
            continue;
        }
        if ev_idx >= spans.len() {
            break;
        }
        // Support hyphen-separated multi-syllable words like `wa-ter` or trailing `be-`
        let trailing_hyphen = raw_tok.ends_with('-');
        let sub_syllables: Vec<&str> = raw_tok
            .split('-')
            .filter(|s| !s.is_empty())
            .collect();
        let sub_len = sub_syllables.len();
        for (si, syl_text) in sub_syllables.into_iter().enumerate() {
            if ev_idx >= spans.len() || (has_barlines && spans[ev_idx].start >= bar_end) {
                break;
            }
            let (onset, nucleus, coda) = split_syllable_phones(syl_text);
            let display_text = if si + 1 < sub_len || trailing_hyphen {
                format!("{syl_text}-")
            } else {
                syl_text.to_owned()
            };
            out.push(SyllableSpan {
                span: spans[ev_idx],
                text: display_text,
                onset_consonants: onset,
                nucleus_vowel: nucleus,
                coda_consonants: coda,
            });
            ev_idx += 1;
        }
    }

    out
}
