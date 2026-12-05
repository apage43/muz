//! Structured chord symbol parser (`Em7`, `Cmaj7`, `D/F#`, `Em9`, `Gsus4`, `Cadd9`, etc.)
//! lowering directly into `muz_types::ChordSpec`.

use muz_types::{ChordSpec, KeyMode, PitchClass};

/// Parses a pitch class letter + optional `#`/`b` accidental.
pub fn parse_pitch_class(s: &str) -> Option<(PitchClass, usize)> {
    let (semitone, consumed) = parse_spelled_semitone(s)?;
    Some((
        pitch_class_from_semitone(semitone.rem_euclid(12) as u8),
        consumed,
    ))
}

/// Parses a letter + optional accidental into a semitone offset from C of the same octave,
/// without wrapping: `B#` is 12 and `Cb` is -1, so spellings cross the B/C boundary.
fn parse_spelled_semitone(s: &str) -> Option<(i8, usize)> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let base: i8 = match bytes[0] {
        b'C' | b'c' => 0,
        b'D' | b'd' => 2,
        b'E' | b'e' => 4,
        b'F' | b'f' => 5,
        b'G' | b'g' => 7,
        b'A' | b'a' => 9,
        b'B' | b'b' => 11,
        _ => return None,
    };
    let mut consumed = 1;
    let mut shift: i8 = 0;
    if bytes.len() > 1 {
        match bytes[1] {
            b'#' => {
                shift = 1;
                consumed = 2;
            }
            b'b' => {
                shift = -1;
                consumed = 2;
            }
            _ => {}
        }
    }
    Some((base + shift, consumed))
}

pub const fn pitch_class_from_semitone(st: u8) -> PitchClass {
    match st % 12 {
        0 => PitchClass::C,
        1 => PitchClass::Cs,
        2 => PitchClass::D,
        3 => PitchClass::Eb,
        4 => PitchClass::E,
        5 => PitchClass::F,
        6 => PitchClass::Fs,
        7 => PitchClass::G,
        8 => PitchClass::Ab,
        9 => PitchClass::A,
        10 => PitchClass::Bb,
        _ => PitchClass::B,
    }
}

/// Parses a scientific pitch literal such as `e4`, `f#5`, `bb3`, `G3`, `c-1` into MIDI note number.
///
/// The accidental is applied after the octave, so `b#4` is 72 (the C above `b4`) and `cb4`
/// is 59 (the B below `c4`), matching written notation. Pitches outside MIDI 0..=127
/// (`c-1` to `g9`) are `None`.
pub fn parse_scientific_pitch(s: &str) -> Option<f64> {
    spelled_pitch_number(s)
        .filter(|m| (0..=127).contains(m))
        .map(f64::from)
}

/// The note number of a well-formed scientific pitch spelling, which may fall outside the
/// MIDI range (`cb-1` is -1, `b#9` is 132).
///
/// A pitch spelling may carry a double accidental: `c##4` is 62 and `dbb4` is 60.
pub(crate) fn spelled_pitch_number(s: &str) -> Option<i32> {
    let (mut semitone, mut consumed) = parse_spelled_semitone(s)?;
    let rest = &s[consumed..];
    if consumed == 2 && s.as_bytes()[1] == rest.as_bytes().first().copied()? {
        semitone += if rest.starts_with('#') { 1 } else { -1 };
        consumed += 1;
    }
    let rest = &s[consumed..];
    if rest.is_empty() {
        return None;
    }
    let octave: i32 = rest.parse().ok()?;
    if !(-2..=10).contains(&octave) {
        return None;
    }
    Some((octave + 1) * 12 + i32::from(semitone))
}

/// Parses a key mode name (case-insensitive) into `muz_types::KeyMode`.
pub fn parse_key_mode(s: &str) -> Option<KeyMode> {
    match s.to_ascii_lowercase().as_str() {
        "major" | "maj" | "ionian" => Some(KeyMode::Major),
        "minor" | "min" | "aeolian" => Some(KeyMode::Minor),
        "dorian" => Some(KeyMode::Dorian),
        "phrygian" => Some(KeyMode::Phrygian),
        "lydian" => Some(KeyMode::Lydian),
        "mixolydian" => Some(KeyMode::Mixolydian),
        "locrian" => Some(KeyMode::Locrian),
        _ => None,
    }
}

/// Parses a structured chord symbol into `muz_types::ChordSpec`.
///
/// Supports triads, 6, 7, maj7, m7, m9, 9, 11, 13, dim, dim7, m7b5, aug,
/// sus2, sus4, add9, add11, add13, power (`5`), alterations (`b5`, `#5`, `b9`, `#9`, `#11`, `b13`),
/// and slash bass (`D/F#`).
pub fn parse_chord_spec(symbol: &str) -> Result<ChordSpec, String> {
    let trimmed = symbol.trim();
    if trimmed.is_empty() {
        return Err("empty chord symbol".to_owned());
    }

    // Split optional slash bass (e.g. `D/F#`, `Em7/B`), avoiding `6/9`.
    let (main_part, bass_override) = if let Some(slash_idx) = trimmed.rfind('/') {
        let after = &trimmed[slash_idx + 1..];
        if let Some((bass_pc, used)) = parse_pitch_class(after) {
            if used == after.len() && after.as_bytes()[0].is_ascii_uppercase() {
                (&trimmed[..slash_idx], Some(bass_pc))
            } else {
                (trimmed, None)
            }
        } else {
            (trimmed, None)
        }
    } else {
        (trimmed, None)
    };

    let (root, used) =
        parse_pitch_class(main_part).ok_or_else(|| format!("invalid chord root in `{symbol}`"))?;
    let mut rest = &main_part[used..];

    // Base triad / quality
    let mut intervals: Vec<u8>;
    let mut is_minor = false;
    let mut is_dim = false;

    if let Some(after) = rest
        .strip_prefix("maj")
        .or_else(|| rest.strip_prefix("Maj"))
    {
        intervals = vec![0, 4, 7];
        if let Some(after_num) = after.strip_prefix("13") {
            intervals.extend_from_slice(&[11, 14, 17, 21]);
            rest = after_num;
        } else if let Some(after_num) = after.strip_prefix("11") {
            intervals.extend_from_slice(&[11, 14, 17]);
            rest = after_num;
        } else if let Some(after_num) = after.strip_prefix('9') {
            intervals.extend_from_slice(&[11, 14]);
            rest = after_num;
        } else if let Some(after_num) = after.strip_prefix('7') {
            intervals.push(11);
            rest = after_num;
        } else {
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix('M') {
        intervals = vec![0, 4, 7];
        if let Some(after_num) = after.strip_prefix('7') {
            intervals.push(11);
            rest = after_num;
        } else if let Some(after_num) = after.strip_prefix('9') {
            intervals.extend_from_slice(&[11, 14]);
            rest = after_num;
        } else {
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix("dim") {
        intervals = vec![0, 3, 6];
        is_dim = true;
        if let Some(after_num) = after.strip_prefix('7') {
            intervals.push(9);
            rest = after_num;
        } else {
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix("aug").or_else(|| rest.strip_prefix('+')) {
        intervals = vec![0, 4, 8];
        if let Some(after_num) = after.strip_prefix('7') {
            intervals.push(10);
            rest = after_num;
        } else {
            rest = after;
        }
    } else if let Some(after) = rest.strip_prefix("min").or_else(|| rest.strip_prefix('m')) {
        intervals = vec![0, 3, 7];
        is_minor = true;
        rest = after;
        if let Some(after_maj) = rest
            .strip_prefix("Maj7")
            .or_else(|| rest.strip_prefix("maj7"))
        {
            intervals.push(11);
            rest = after_maj;
        }
    } else if let Some(after) = rest.strip_prefix("sus2") {
        intervals = vec![0, 2, 7];
        rest = after;
    } else if let Some(after) = rest
        .strip_prefix("sus4")
        .or_else(|| rest.strip_prefix("sus"))
    {
        intervals = vec![0, 5, 7];
        rest = after;
    } else if rest == "5" {
        intervals = vec![0, 7];
        rest = "";
    } else {
        intervals = vec![0, 4, 7];
    }

    // Extensions and alterations loop. A parenthesized group (`Xm(add9)`, `X7(b9,#11)`)
    // holds comma-separated tensions; a bare number inside one is an added tension.
    while !rest.is_empty() {
        if let Some(group_and_after) = rest.strip_prefix('(') {
            let close = group_and_after
                .find(')')
                .ok_or_else(|| format!("unclosed `(` in chord symbol `{symbol}`"))?;
            let group = &group_and_after[..close];
            for tension in group.split(',') {
                let mut t = tension.trim();
                if t.is_empty() {
                    return Err(format!(
                        "empty tension inside `(...)` in chord symbol `{symbol}`"
                    ));
                }
                while !t.is_empty() {
                    t = take_added_tension(t, &mut intervals)
                        .or_else(|| take_extension(t, &mut intervals, is_minor, is_dim))
                        .ok_or_else(|| {
                            format!("unrecognized chord tension `{t}` inside `(...)` in `{symbol}`")
                        })?;
                }
            }
            rest = &group_and_after[close + 1..];
            continue;
        }
        rest = take_extension(rest, &mut intervals, is_minor, is_dim).ok_or_else(|| {
            format!(
                "unrecognized chord suffix `{rest}` in `{symbol}`; expected extensions such as `7`, `maj7`, `9`, `11`, `13`, `6/9`, `add9`, `sus4`, `b5`, `#5`, `b9`, `#9`, `#11`, `b13`, optionally in parentheses like `Cm(add9)`"
            )
        })?;
    }

    Ok(ChordSpec {
        symbol: trimmed.to_owned(),
        root,
        intervals_semitones: intervals,
        bass: bass_override.unwrap_or(root),
    })
}

/// Consumes one extension or alteration from the front of `rest`, returning what is left.
fn take_extension<'a>(
    rest: &'a str,
    intervals: &mut Vec<u8>,
    is_minor: bool,
    is_dim: bool,
) -> Option<&'a str> {
    const ADDS: &[(&str, &[u8])] = &[
        ("6/9", &[9, 14]),
        // `C69` is the common unslashed spelling of `C6/9`, not a sixth followed by a ninth.
        ("69", &[9, 14]),
        ("13", &[10, 14, 17, 21]),
        ("11", &[10, 14, 17]),
        ("9", &[10, 14]),
    ];
    for &(name, adds) in ADDS {
        if let Some(after) = rest.strip_prefix(name) {
            for &i in adds {
                push_unique(intervals, i);
            }
            return Some(after);
        }
    }
    if let Some(after) = rest.strip_prefix('7') {
        push_unique(intervals, if is_dim { 9 } else { 10 });
        return Some(after);
    }
    const SINGLE: &[(&str, u8)] = &[
        ("6", 9),
        ("add13", 21),
        ("add11", 17),
        ("add9", 14),
        ("add2", 14),
    ];
    for &(name, interval) in SINGLE {
        if let Some(after) = rest.strip_prefix(name) {
            push_unique(intervals, interval);
            return Some(after);
        }
    }
    for (name, third) in [("sus2", 2), ("sus4", 5), ("sus", 5)] {
        if let Some(after) = rest.strip_prefix(name) {
            replace_third(intervals, is_minor, third);
            return Some(after);
        }
    }
    const ALTERATIONS: &[(&str, u8)] = &[("b9", 13), ("#9", 15), ("#11", 18), ("b13", 20)];
    if let Some(after) = rest.strip_prefix("b5") {
        replace_fifth(intervals, 6);
        return Some(after);
    }
    if let Some(after) = rest.strip_prefix("#5") {
        replace_fifth(intervals, 8);
        return Some(after);
    }
    for &(name, interval) in ALTERATIONS {
        if let Some(after) = rest.strip_prefix(name) {
            push_unique(intervals, interval);
            return Some(after);
        }
    }
    None
}

/// Inside a parenthesized group a bare `9`, `11` or `13` adds only that tension, and
/// `maj7` adds the major seventh (`Cm(maj7)`).
fn take_added_tension<'a>(t: &'a str, intervals: &mut Vec<u8>) -> Option<&'a str> {
    const ADDED: &[(&str, u8)] = &[
        ("13", 21),
        ("11", 17),
        ("9", 14),
        ("maj7", 11),
        ("Maj7", 11),
        ("M7", 11),
    ];
    for &(name, interval) in ADDED {
        if let Some(after) = t.strip_prefix(name) {
            push_unique(intervals, interval);
            return Some(after);
        }
    }
    None
}

fn push_unique(vec: &mut Vec<u8>, v: u8) {
    if !vec.contains(&v) {
        vec.push(v);
    }
}

fn replace_third(vec: &mut Vec<u8>, is_minor: bool, replacement: u8) {
    let target = if is_minor { 3 } else { 4 };
    if let Some(pos) = vec.iter().position(|&x| x == target) {
        vec[pos] = replacement;
    } else {
        push_unique(vec, replacement);
    }
}

fn replace_fifth(vec: &mut Vec<u8>, replacement: u8) {
    if let Some(pos) = vec.iter().position(|&x| x == 7) {
        vec[pos] = replacement;
    } else {
        push_unique(vec, replacement);
    }
}
