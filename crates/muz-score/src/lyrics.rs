//! Prosodic lyrics tokenizer lowering `lyrics "..."` (with melisma `~` and bar `|`
//! markers) into orthogonal `SyllableSpan`s (`onset_consonants`, `nucleus_vowel`, `coda_consonants`).

use crate::perf_meta::TonePerformanceMeta;
use crate::pronunciation::{stress, word_syllables};
use crate::score_lower::BarLines;
use crate::{ScoreEvent, SyllablePhones, SyllableSpan, ToneAtom};
use muz_types::{DefId, ScoreTick, TickSpan};
use std::collections::BTreeMap;

fn is_arpabet_vowel_base(phone: &str) -> bool {
    matches!(
        phone,
        "AA" | "AE"
            | "AH"
            | "AO"
            | "AW"
            | "AY"
            | "EH"
            | "ER"
            | "EY"
            | "IH"
            | "IY"
            | "OW"
            | "OY"
            | "UH"
            | "UW"
    )
}

fn is_arpabet_consonant(phone: &str) -> bool {
    matches!(
        phone,
        "B" | "CH"
            | "D"
            | "DH"
            | "F"
            | "G"
            | "HH"
            | "JH"
            | "K"
            | "L"
            | "M"
            | "N"
            | "NG"
            | "P"
            | "R"
            | "S"
            | "SH"
            | "T"
            | "TH"
            | "V"
            | "W"
            | "Y"
            | "Z"
            | "ZH"
    )
}

/// Parses a single CMUdict/ARPAbet vowel token carrying a stress digit (`0`, `1`, or `2`),
/// e.g. `"OW1"`, `"AH0"`, `"AY2"` (case-insensitive, ignoring surrounding punctuation).
fn parse_stressed_arpabet_vowel(tok: &str) -> Option<String> {
    let alnum: String = tok
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let bytes = alnum.as_bytes();
    if bytes.len() == 3
        && matches!(bytes[2], b'0' | b'1' | b'2')
        && is_arpabet_vowel_base(&alnum[..2])
    {
        return Some(alnum);
    }
    None
}

/// Parses a whitespace-separated CMUdict/ARPAbet phone sequence for one syllable
/// (e.g. `"HH OW1 L D"` or `"B AW1 T"`), preserving any vowel stress digit (`0`/`1`/`2`).
fn parse_arpabet_sequence(word: &str) -> Option<(Vec<String>, String, Vec<String>)> {
    if !word.contains(char::is_whitespace) {
        return None;
    }
    let mut phones = Vec::new();
    let mut vowel_idx = None;
    for raw in word.split_whitespace() {
        let tok: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if tok.is_empty() {
            continue;
        }
        let is_vowel = is_arpabet_vowel_base(&tok) || parse_stressed_arpabet_vowel(&tok).is_some();
        if is_vowel {
            if vowel_idx.is_none() {
                vowel_idx = Some(phones.len());
            }
            phones.push(tok);
        } else if is_arpabet_consonant(&tok) {
            phones.push(tok);
        } else {
            return None;
        }
    }
    let vi = vowel_idx?;
    let onset = phones[..vi].to_vec();
    let nucleus = phones[vi].clone();
    let coda = phones[vi + 1..].to_vec();
    Some((onset, nucleus, coda))
}

fn with_stress(mut nucleus: String, stress: Option<char>) -> String {
    if let Some(digit) = stress {
        nucleus.push(digit);
    }
    nucleus
}

/// Splits an English/ASCII syllable word (or CMUdict ARPAbet phone token) into
/// `(onset_consonants, nucleus_vowel, coda_consonants)`, preserving CMUdict vowel
/// stress digits (`0`, `1`, `2`) when present.
pub fn split_syllable_phones(word: &str) -> (Vec<String>, String, Vec<String>) {
    if let Some(seq) = parse_arpabet_sequence(word) {
        return seq;
    }
    if let Some(vowel) = parse_stressed_arpabet_vowel(word) {
        return (Vec::new(), vowel, Vec::new());
    }

    let stress_digit = word.chars().rev().find(|c| matches!(c, '0' | '1' | '2'));
    let cleaned: String = word
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() {
        return (
            Vec::new(),
            with_stress("AH".to_owned(), stress_digit),
            Vec::new(),
        );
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
        return (
            onset,
            with_stress("AH".to_owned(), stress_digit),
            Vec::new(),
        );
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
    let nucleus = with_stress(map_vowel_cluster(vowel_str, has_silent_e), stress_digit);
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

type Syllable = (Vec<String>, String, Vec<String>);

/// A written syllable's phones, with the further syllables of its word when
/// the word is sung on one note.
type Sung = (Syllable, Vec<SyllablePhones>);

fn sung(syllable: Syllable) -> Sung {
    (syllable, Vec::new())
}

/// Phones for each written syllable of a lyric, taken from whole-word
/// pronunciations.
///
/// Hyphen-joined syllables, within one token (`wa-ter`) or across tokens
/// (`wa- ter`), are looked up together. When the word has as many dictionary
/// syllables as written ones they map one to one; a one-note word keeps every
/// phone on that note. Otherwise each fragment is split from its own spelling.
/// A written stress digit (`a0-bout1`) overrides the dictionary stress, and
/// explicit ARPAbet vowel tokens (`AH0`) are used as written.
fn lyric_phones(lyrics: &str) -> Vec<Sung> {
    token_phones(lyrics.split_whitespace())
}

fn token_phones<'a>(tokens: impl Iterator<Item = &'a str>) -> Vec<Sung> {
    let mut out = Vec::new();
    let mut word: Vec<&str> = Vec::new();
    for token in tokens {
        if matches!(token, "~" | "_" | "|") {
            continue;
        }
        word.extend(token.split('-').filter(|part| !part.is_empty()));
        if !token.ends_with('-') {
            push_word(&word, &mut out);
            word.clear();
        }
    }
    push_word(&word, &mut out);
    out
}

fn push_word(parts: &[&str], out: &mut Vec<Sung>) {
    if parts.is_empty() {
        return;
    }
    let spelled: String = parts
        .iter()
        .flat_map(|part| part.chars())
        .filter(|c| c.is_ascii_alphabetic() || matches!(c, '\'' | '\u{2019}'))
        .collect();
    let explicit = parts
        .iter()
        .any(|part| parse_stressed_arpabet_vowel(part).is_some() || part.contains(' '));
    if explicit || !spelled.chars().any(|c| c.is_ascii_alphabetic()) {
        out.extend(parts.iter().map(|part| sung(split_syllable_phones(part))));
        return;
    }

    let found = word_syllables(&spelled);
    let syllables: Vec<(Sung, Option<u8>)> = if found.len() == parts.len() {
        found
            .into_iter()
            .map(|(onset, nucleus, coda, _)| sung((onset, nucleus, coda)))
            .zip(parts)
            .map(|(syllable, part)| (syllable, written_stress(part)))
            .collect()
    } else if parts.len() == 1 {
        // A word of several syllables on one note: the first is the note's,
        // the rest follow it.
        let mut rest = found.into_iter();
        let Some((onset, nucleus, coda, _)) = rest.next() else {
            out.push(sung(split_syllable_phones(parts[0])));
            return;
        };
        let following = rest
            .map(
                |(onset_consonants, nucleus_vowel, coda_consonants, _)| SyllablePhones {
                    onset_consonants,
                    nucleus_vowel,
                    coda_consonants,
                },
            )
            .collect();
        vec![(
            ((onset, nucleus, coda), following),
            written_stress(parts[0]),
        )]
    } else {
        out.extend(parts.iter().map(|part| sung(split_syllable_phones(part))));
        return;
    };

    for (((onset, mut nucleus, coda), following), written) in syllables {
        if let Some(digit) = written
            && stress(&nucleus).is_some()
        {
            nucleus.pop();
            nucleus.push(char::from(b'0' + digit));
        }
        out.push(((onset, nucleus, coda), following));
    }
}

/// Lyric words with letters outside English spelling, each with the letters
/// kept for its pronunciation (empty when none are). Explicit ARPAbet tokens
/// are not words.
pub fn foreign_lyric_words(lyrics: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for token in lyrics.split_whitespace() {
        let foreign = token.chars().any(|c| c.is_alphabetic() && !c.is_ascii());
        if !foreign || parse_stressed_arpabet_vowel(token).is_some() {
            continue;
        }
        let kept: String = token.chars().filter(|c| c.is_ascii_alphabetic()).collect();
        if !out.iter().any(|(w, _)| w == token) {
            out.push((token.to_owned(), kept));
        }
    }
    out
}

fn written_stress(part: &str) -> Option<u8> {
    part.chars()
        .rev()
        .find_map(|c| matches!(c, '0'..='2').then(|| c as u8 - b'0'))
}

/// The first place a lyric and its notes stop matching one to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LyricMismatch {
    /// Start of the first note without a syllable, or, when syllables are left
    /// over, of the bar (or last note) where they ran out.
    pub at: ScoreTick,
    /// A note was left without a syllable; otherwise a syllable has no note.
    pub unsung_note: bool,
    /// Whether the lyric has `|` barlines, so the counts are for that bar alone.
    pub per_bar: bool,
    /// Notes needing a syllable.
    pub notes: usize,
    /// Written syllables and `~` marks.
    pub syllables: usize,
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
    align_lyrics(lyrics, events, &BarLines::uniform(section_start, bar_ticks)).0
}

/// [`align_lyrics_to_events`] on the barlines of a place in the form, also
/// reporting where the counts disagree. A tied or slurred note that is left
/// without a syllable continues the previous one and is not a mismatch.
pub fn align_lyrics(
    lyrics: &str,
    events: &[ScoreEvent],
    bars: &BarLines,
) -> (Vec<SyllableSpan>, Option<LyricMismatch>) {
    let spans: Vec<TickSpan> = events
        .iter()
        .map(|ev| match ev {
            ScoreEvent::Voicing { at, dur, .. } => TickSpan {
                start: *at,
                end: ScoreTick(at.0 + dur.0),
            },
        })
        .collect();
    let continues: Vec<bool> = events
        .iter()
        .map(|ev| match ev {
            ScoreEvent::Voicing { tones, .. } => tones.iter().any(|t| t.tie_from.is_some()),
        })
        .collect();

    let mut out: Vec<SyllableSpan> = Vec::new();
    let mut ev_idx = 0usize;
    let mut bar_idx: i64 = 0;
    let has_barlines = lyrics.contains('|');
    let mut tally = Tally {
        counts: BTreeMap::new(),
        first: None,
        bars,
        per_bar: has_barlines,
        last_note: spans.last().map_or(bars.start_of(0), |s| s.start),
    };
    let phones = lyric_phones(lyrics);
    let mut written_idx = 0usize;

    for raw_tok in lyrics.split_whitespace() {
        let bar_end = bars.start_of(bar_idx + 1);
        if raw_tok == "|" {
            bar_idx += 1;
            let next_bar_start = bars.start_of(bar_idx);
            while ev_idx < spans.len() && spans[ev_idx].start < next_bar_start {
                if !continues[ev_idx] {
                    tally.unsung(spans[ev_idx].start);
                }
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
                tally.sung(spans[ev_idx].start);
                ev_idx += 1;
            } else {
                tally.dropped(bar_idx);
            }
            continue;
        }
        // Support hyphen-separated multi-syllable words like `wa-ter` or trailing `be-`
        let trailing_hyphen = raw_tok.ends_with('-');
        let sub_syllables: Vec<&str> = raw_tok.split('-').filter(|s| !s.is_empty()).collect();
        let sub_len = sub_syllables.len();
        for (si, syl_text) in sub_syllables.into_iter().enumerate() {
            let index = written_idx + si;
            if ev_idx >= spans.len() || (has_barlines && spans[ev_idx].start >= bar_end) {
                for _ in si..sub_len {
                    tally.dropped(bar_idx);
                }
                break;
            }
            let ((onset, nucleus, coda), following) = phones[index].clone();
            let display_text = if si + 1 < sub_len || trailing_hyphen {
                format!("{syl_text}-")
            } else {
                syl_text.to_owned()
            };
            out.push(SyllableSpan {
                span: spans[ev_idx],
                text: display_text,
                text_at: None,
                onset_consonants: onset,
                nucleus_vowel: nucleus,
                coda_consonants: coda,
                following,
            });
            tally.sung(spans[ev_idx].start);
            ev_idx += 1;
        }
        written_idx += sub_len;
    }
    for (span, &continuation) in spans.iter().zip(&continues).skip(ev_idx) {
        if !continuation {
            tally.unsung(span.start);
        }
    }

    (out, tally.mismatch())
}

/// The syllables written on the notes themselves (`vocals.sing(...)` or a `lyric`
/// field), `events` in time order. A note marked `~`, or a slurred or tied note without
/// a lyric, continues the syllable before it. Any other note without one sings none.
pub fn note_syllables(
    events: &[ScoreEvent],
    meta: &BTreeMap<DefId, TonePerformanceMeta>,
) -> Vec<SyllableSpan> {
    let written = |tones: &[ToneAtom]| {
        tones.iter().find_map(|t| {
            let text = meta.get(&t.id)?.vocal.lyric.as_deref()?.trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
    };
    let mut out: Vec<SyllableSpan> = Vec::new();
    for ev in events {
        let ScoreEvent::Voicing { at, dur, tones, .. } = ev;
        let end = ScoreTick(at.0.saturating_add(dur.0));
        let text = written(tones);
        let continues = match text.as_deref() {
            Some(text) => matches!(text, "~" | "_" | "+") || text.chars().all(|c| c == '-'),
            None => tones.iter().any(|t| t.tie_from.is_some()),
        };
        if let Some(last) = out.last_mut() {
            if continues {
                last.span.end = last.span.end.max(end);
                continue;
            }
            // An overlapping note does not sing this syllable.
            if last.span.start < *at {
                last.span.end = last.span.end.min(*at);
            }
        }
        let Some(mut text) = text.filter(|_| !continues) else {
            continue;
        };
        // `hel` then `-lo` is the word `hel-` then `lo`.
        if text.starts_with('-') {
            text = text.trim_start_matches('-').to_owned();
            if let Some(last) = out.last_mut().filter(|s| !s.text.ends_with('-')) {
                last.text.push('-');
            }
        }
        out.push(SyllableSpan {
            span: TickSpan { start: *at, end },
            text,
            text_at: None,
            onset_consonants: Vec::new(),
            nucleus_vowel: String::new(),
            coda_consonants: Vec::new(),
            following: Vec::new(),
        });
    }
    // Pronounced together, so a word split over several notes is looked up whole.
    let mut phones = token_phones(out.iter().map(|s| s.text.as_str())).into_iter();
    for syllable in &mut out {
        let parts = syllable.text.split('-').filter(|p| !p.is_empty()).count();
        for part in 0..parts {
            let Some(((onset, nucleus, coda), following)) = phones.next() else {
                break;
            };
            if part == 0 {
                syllable.onset_consonants = onset;
                syllable.nucleus_vowel = nucleus;
                syllable.coda_consonants = coda;
            } else {
                syllable.following.push(SyllablePhones {
                    onset_consonants: onset,
                    nucleus_vowel: nucleus,
                    coda_consonants: coda,
                });
            }
            syllable.following.extend(following);
        }
    }
    out
}

/// Whether every tone of `ev` is a grace note.
fn is_grace(ev: &ScoreEvent, meta: &BTreeMap<DefId, TonePerformanceMeta>) -> bool {
    let ScoreEvent::Voicing { tones, .. } = ev;
    !tones.is_empty()
        && tones.iter().all(|t| {
            meta.get(&t.id)
                .is_some_and(|m| m.tags.iter().any(|g| g == crate::eval::GRACE_TAG))
        })
}

/// Aligns syllables with the notes that take one. A grace note takes no syllable of its
/// own: it sings the syllable of the note it leads into.
pub(crate) fn around_graces<T>(
    events: &[ScoreEvent],
    meta: &BTreeMap<DefId, TonePerformanceMeta>,
    align: impl FnOnce(&[ScoreEvent]) -> (Vec<SyllableSpan>, T),
) -> (Vec<SyllableSpan>, T) {
    let (graces, sung): (Vec<ScoreEvent>, Vec<ScoreEvent>) =
        events.iter().cloned().partition(|e| is_grace(e, meta));
    let (mut syllables, rest) = align(&sung);
    for grace in &graces {
        let ScoreEvent::Voicing { at, .. } = grace;
        let led = sung.iter().find_map(|e| {
            let ScoreEvent::Voicing { at: m, .. } = e;
            (m >= at).then_some(*m)
        });
        if let Some(led) = led
            && let Some(syl) = syllables
                .iter_mut()
                .find(|s| s.text_at.unwrap_or(s.span.start) == led)
        {
            syl.text_at = Some(led);
            syl.span.start = syl.span.start.min(*at);
        }
    }
    (syllables, rest)
}

/// Notes and syllables counted per bar while aligning.
struct Tally<'a> {
    /// Bar index to `(notes, syllables)`.
    counts: BTreeMap<i64, (usize, usize)>,
    /// First mismatch as `(bar index, tick, unsung note)`.
    first: Option<(i64, ScoreTick, bool)>,
    bars: &'a BarLines,
    per_bar: bool,
    last_note: ScoreTick,
}

impl Tally<'_> {
    fn bar(&self, tick: ScoreTick) -> i64 {
        self.bars.index_of(tick)
    }

    fn sung(&mut self, tick: ScoreTick) {
        let count = self.counts.entry(self.bar(tick)).or_default();
        count.0 += 1;
        count.1 += 1;
    }

    fn unsung(&mut self, tick: ScoreTick) {
        let bar = self.bar(tick);
        self.counts.entry(bar).or_default().0 += 1;
        self.first.get_or_insert((bar, tick, true));
    }

    fn dropped(&mut self, lyric_bar: i64) {
        // Without barlines the lyric does not say which bar it meant.
        let (bar, tick) = if self.per_bar {
            (lyric_bar, self.bars.start_of(lyric_bar))
        } else {
            (self.bar(self.last_note), self.last_note)
        };
        self.counts.entry(bar).or_default().1 += 1;
        self.first.get_or_insert((bar, tick, false));
    }

    fn mismatch(&self) -> Option<LyricMismatch> {
        let (bar, at, unsung_note) = self.first?;
        let (notes, syllables) = self
            .counts
            .iter()
            .filter(|&(&b, _)| !self.per_bar || b == bar)
            .fold((0, 0), |sum, (_, c)| (sum.0 + c.0, sum.1 + c.1));
        Some(LyricMismatch {
            at,
            unsung_note,
            per_bar: self.per_bar,
            notes,
            syllables,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PitchSpec;
    use muz_types::CANONICAL_PPQ;

    #[test]
    fn split_syllable_phones_preserves_cmudict_stress_digits() {
        assert_eq!(
            split_syllable_phones("OW1"),
            (Vec::<String>::new(), "OW1".to_owned(), Vec::<String>::new())
        );
        assert_eq!(
            split_syllable_phones("AH0"),
            (Vec::<String>::new(), "AH0".to_owned(), Vec::<String>::new())
        );
        assert_eq!(
            split_syllable_phones("EY2"),
            (Vec::<String>::new(), "EY2".to_owned(), Vec::<String>::new())
        );
        assert_eq!(
            split_syllable_phones("ER0"),
            (Vec::<String>::new(), "ER0".to_owned(), Vec::<String>::new())
        );
        assert_eq!(
            split_syllable_phones("HH OW1 L D"),
            (
                vec!["HH".to_owned()],
                "OW1".to_owned(),
                vec!["L".to_owned(), "D".to_owned()]
            )
        );
        assert_eq!(
            split_syllable_phones("home1"),
            (vec!["H".to_owned()], "OW1".to_owned(), vec!["M".to_owned()])
        );
        assert_eq!(
            split_syllable_phones("the0"),
            (
                vec!["TH".to_owned()],
                "EH0".to_owned(),
                Vec::<String>::new()
            )
        );
        assert_eq!(
            split_syllable_phones("air2"),
            (Vec::<String>::new(), "EY2".to_owned(), vec!["R".to_owned()])
        );
        // Untagged English syllables retain existing behavior
        assert_eq!(
            split_syllable_phones("hold"),
            (
                vec!["H".to_owned()],
                "AO".to_owned(),
                vec!["L".to_owned(), "D".to_owned()]
            )
        );
    }

    #[test]
    fn align_lyrics_preserves_stress_tagged_nuclei_across_hyphen_and_tokens() {
        let eighth = ScoreTick(CANONICAL_PPQ / 2);
        let events = vec![
            ScoreEvent::Voicing {
                voicing_id: DefId(1),
                at: ScoreTick(0),
                dur: eighth,
                tones: vec![ToneAtom {
                    id: DefId(1),
                    pitch: PitchSpec::Midi(64.0),
                    velocity: 0.9,
                    tie_from: None,
                }],
                gate: 1.0,
            },
            ScoreEvent::Voicing {
                voicing_id: DefId(2),
                at: eighth,
                dur: eighth,
                tones: vec![ToneAtom {
                    id: DefId(2),
                    pitch: PitchSpec::Midi(67.0),
                    velocity: 0.9,
                    tie_from: None,
                }],
                gate: 1.0,
            },
        ];

        let arpabet = align_lyrics_to_events(
            "AH0 AW1",
            &events,
            ScoreTick(CANONICAL_PPQ * 4),
            ScoreTick(0),
        );
        assert_eq!(arpabet.len(), 2);
        assert_eq!(arpabet[0].nucleus_vowel, "AH0");
        assert_eq!(arpabet[1].nucleus_vowel, "AW1");

        let tagged = align_lyrics_to_events(
            "a0-bout1",
            &events,
            ScoreTick(CANONICAL_PPQ * 4),
            ScoreTick(0),
        );
        assert_eq!(tagged.len(), 2);
        assert_eq!(tagged[0].nucleus_vowel, "AH0");
        assert_eq!(tagged[1].nucleus_vowel, "AW1");
    }

    #[test]
    fn lyric_phones_come_from_whole_words() {
        let sung = |text: &str| {
            lyric_phones(text)
                .into_iter()
                .map(|((onset, nucleus, coda), following)| {
                    let rest = following.into_iter().flat_map(|s| {
                        s.onset_consonants
                            .into_iter()
                            .chain([s.nucleus_vowel])
                            .chain(s.coda_consonants)
                    });
                    onset
                        .into_iter()
                        .chain([nucleus])
                        .chain(coda)
                        .chain(rest)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
        };
        // Common words whose spelling is no guide to their sound.
        assert_eq!(sung("the me of"), ["DH AH0", "M IY1", "AH1 V"]);
        // One word, whether hyphenated inside a token or across tokens.
        assert_eq!(sung("sen-tence"), sung("sen- tence"));
        assert_eq!(sung("sen-tence"), ["S EH1 N", "T AH0 N S"]);
        // A one-note word keeps all of its phones.
        assert_eq!(sung("fire"), ["F AY1 ER0"]);
        // Melisma marks and barlines are not words.
        assert_eq!(sung("me ~ | me"), ["M IY1", "M IY1"]);
        // Unknown words and explicit ARPAbet vowels still resolve.
        assert_eq!(sung("zzyzx").len(), 1);
        assert_eq!(sung("AH0 AW1"), ["AH0", "AW1"]);
    }
}
