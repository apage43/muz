//! Structured chord symbol parser (`Em7`, `Cmaj7`, `D/F#`, `Em9`, `Gsus4`, `Cadd9`, etc.)
//! lowering directly into `muz_types::ChordSpec`.

use muz_types::{ChordSpec, KeyMode, PitchClass};

/// Parses a pitch class letter + optional `#`/`b` accidental.
pub fn parse_pitch_class(s: &str) -> Option<(PitchClass, usize)> {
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
    let pc = pitch_class_from_semitone((base + shift).rem_euclid(12) as u8);
    Some((pc, consumed))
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
pub fn parse_scientific_pitch(s: &str) -> Option<f64> {
    let (pc, consumed) = parse_pitch_class(s)?;
    let rest = &s[consumed..];
    if rest.is_empty() {
        return None;
    }
    let octave: i32 = rest.parse().ok()?;
    if !(-2..=10).contains(&octave) {
        return None;
    }
    Some(((octave + 1) * 12 + pc.semitone() as i32) as f64)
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

    if let Some(after) = rest.strip_prefix("maj").or_else(|| rest.strip_prefix("Maj")) {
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
    } else if let Some(after) = rest
        .strip_prefix("min")
        .or_else(|| rest.strip_prefix('m'))
    {
        intervals = vec![0, 3, 7];
        is_minor = true;
        rest = after;
        if let Some(after_maj) = rest.strip_prefix("Maj7").or_else(|| rest.strip_prefix("maj7")) {
            intervals.push(11);
            rest = after_maj;
        }
    } else if let Some(after) = rest.strip_prefix("sus2") {
        intervals = vec![0, 2, 7];
        rest = after;
    } else if let Some(after) = rest.strip_prefix("sus4").or_else(|| rest.strip_prefix("sus")) {
        intervals = vec![0, 5, 7];
        rest = after;
    } else if rest == "5" {
        intervals = vec![0, 7];
        rest = "";
    } else {
        intervals = vec![0, 4, 7];
    }

    // Extensions and alterations loop
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("6/9") {
            push_unique(&mut intervals, 9);
            push_unique(&mut intervals, 14);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("13") {
            push_unique(&mut intervals, 10);
            push_unique(&mut intervals, 14);
            push_unique(&mut intervals, 17);
            push_unique(&mut intervals, 21);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("11") {
            push_unique(&mut intervals, 10);
            push_unique(&mut intervals, 14);
            push_unique(&mut intervals, 17);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('9') {
            push_unique(&mut intervals, 10);
            push_unique(&mut intervals, 14);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('7') {
            if is_dim {
                push_unique(&mut intervals, 9);
            } else {
                push_unique(&mut intervals, 10);
            }
            rest = after;
        } else if let Some(after) = rest.strip_prefix('6') {
            push_unique(&mut intervals, 9);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("add13") {
            push_unique(&mut intervals, 21);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("add11") {
            push_unique(&mut intervals, 17);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("add9").or_else(|| rest.strip_prefix("add2")) {
            push_unique(&mut intervals, 14);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("sus4").or_else(|| rest.strip_prefix("sus")) {
            replace_third(&mut intervals, is_minor, 5);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("sus2") {
            replace_third(&mut intervals, is_minor, 2);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("b5") {
            replace_fifth(&mut intervals, 6);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("#5") {
            replace_fifth(&mut intervals, 8);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("b9") {
            push_unique(&mut intervals, 13);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("#9") {
            push_unique(&mut intervals, 15);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("#11") {
            push_unique(&mut intervals, 18);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("b13") {
            push_unique(&mut intervals, 20);
            rest = after;
        } else {
            return Err(format!(
                "unrecognized chord suffix `{rest}` in `{symbol}`"
            ));
        }
    }

    Ok(ChordSpec {
        symbol: trimmed.to_owned(),
        root,
        intervals_semitones: intervals,
        bass: bass_override.unwrap_or(root),
    })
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
