//! `mz import midi`: one track of a Standard MIDI File written as a part
//! file for a piece, through the lens writer (the same score text the desk's
//! edits apply).
//!
//! Positions stay in beats and are laid out on the piece's own bars: the
//! piece's tempo and meter govern, and what the file says about them is
//! reported, not imported. Each section occurrence holding notes gets one
//! `part <name> in <section>` declaration; notes that overlap without forming
//! a chord go to further voices, written as `stack([score { .. }, ..])`. The
//! file holds performed lengths, so the part plays them as written
//! (`.gate(100%)`).

mod readable;
pub use readable::NoteTiming;

use crate::smf_import::{SmfImport, SmfNote, SmfReadIssue};
use muz_proto::{ScoreOverrideMode, ScoreOverrideOp, SketchCoordinateSpace, SketchNoteAtom};
use muz_score::{CompiledWorkspace, LensEditError, recompile_with_sources, render_score_bars};
use muz_types::{
    BoundaryPolicy, Diagnostic, FormSpine, OccurrencePath, ScoreTick, SectionSpine, TempoCurve,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// What to import.
#[derive(Clone, Copy, Debug)]
pub struct PartImportOptions<'a> {
    /// Name of the part to write; the piece must not already declare it.
    pub part: &'a str,
    /// Track chunk to read (its position in the file). `None` picks the only
    /// track that holds notes.
    pub track: Option<usize>,
    /// MIDI channel (`0..=15`) of the track to read. `None` reads the only
    /// channel the track's notes are on.
    pub channel: Option<u8>,
}

/// A written part file.
#[derive(Clone, Debug, PartialEq)]
pub struct PartImport {
    /// The `.mz` source of the part file.
    pub source: String,
    /// The track chunk read.
    pub track: usize,
    /// Notes written.
    pub notes: usize,
    /// What the part does not carry from the file, for the caller to report.
    pub issues: Vec<PartImportIssue>,
    /// Present for every written note in readable mode. Empty in performed mode.
    pub timing: Vec<NoteTiming>,
}

/// Something in the file the written part does not carry exactly.
#[derive(Clone, Debug, PartialEq)]
pub enum PartImportIssue {
    /// A condition met while reading the file.
    Read(SmfReadIssue),
    /// `count` notes held past the end of section `section` stop there: a
    /// part declaration covers one section and cannot tie into the next.
    CutAtSectionEnd { section: String, count: usize },
    /// `count` notes with no length (note-on and note-off on one tick) are
    /// not written.
    ZeroLength { count: usize },
    /// Velocities are written as whole percentages; `count` notes moved by
    /// more than half a 7-bit MIDI velocity step, by at most `largest` (on
    /// the `0..=1` velocity scale).
    VelocityRounded { count: usize, largest: f32 },
    /// The track's `count` controller events are not imported.
    Controllers { count: usize },
    /// The track's `count` pitch-bend events are not imported.
    PitchBends { count: usize },
    /// The file's tempo differs from the piece's at `at`; positions keep
    /// their beats and the piece's tempo plays them.
    Tempo { at: ScoreTick, file_bpm: f64 },
    /// The file's meter differs from the piece's at `at`; the notes are laid
    /// out on the piece's bars.
    Meter { at: ScoreTick, beats: u8, unit: u16 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum PartImportError {
    Reconstruction {
        reason: String,
    },
    /// Not a name a part can take.
    InvalidPartName {
        name: String,
    },
    /// The piece already declares a part of this name.
    PartExists {
        name: String,
    },
    /// `track` is not a track chunk of the file.
    TrackNotFound {
        track: usize,
        tracks: usize,
    },
    /// The chosen track holds no notes.
    EmptyTrack {
        track: usize,
    },
    /// No track holds notes.
    NoNotes,
    /// Several tracks hold notes; one must be chosen.
    SeveralTracks {
        tracks: Vec<usize>,
    },
    /// The track's notes are on several channels (a format-0 file holds
    /// every instrument in one track); one must be chosen.
    SeveralChannels {
        track: usize,
        channels: Vec<u8>,
    },
    /// The track holds no notes on the chosen channel.
    EmptyChannel {
        track: usize,
        channel: u8,
    },
    /// A note starts outside the piece's form.
    OutsideForm {
        at: ScoreTick,
        key: u8,
        form_end: ScoreTick,
    },
    /// The lens writer cannot write section `section`'s notes.
    Write {
        section: String,
        error: LensEditError,
    },
    /// The written part does not compile with the piece.
    Compile {
        diagnostics: Vec<Diagnostic>,
    },
}

impl fmt::Display for PartImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reconstruction { reason } => {
                write!(f, "cannot reconstruct readable notation because {reason}")
            }
            Self::InvalidPartName { name } => write!(f, "`{name}` is not a valid part name"),
            Self::PartExists { name } => write!(f, "piece already declares part `{name}`"),
            Self::TrackNotFound { track, tracks } => {
                write!(f, "MIDI file has no track {track} (it has {tracks})")
            }
            Self::EmptyTrack { track } => write!(f, "track {track} holds no notes"),
            Self::NoNotes => f.write_str("MIDI file holds no notes"),
            Self::SeveralTracks { tracks } => {
                let list = tracks
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "several tracks hold notes ({list}); specify one")
            }
            Self::SeveralChannels { track, channels } => {
                let list = channels
                    .iter()
                    .map(|c| (u16::from(*c) + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "track {track} holds notes on several channels ({list}); specify one"
                )
            }
            Self::EmptyChannel { track, channel } => write!(
                f,
                "track {track} holds no notes on channel {}",
                u16::from(*channel) + 1
            ),
            Self::OutsideForm { at, key, form_end } => write!(
                f,
                "note MIDI {key} starts at {} beats, outside the piece's form (ends at {} beats)",
                at.0 as f64 / muz_types::CANONICAL_PPQ as f64,
                form_end.0 as f64 / muz_types::CANONICAL_PPQ as f64
            ),
            Self::Write { section, error } => {
                write!(f, "cannot write notes for section `{section}`: {error}")
            }
            Self::Compile { diagnostics } => match diagnostics.first() {
                Some(first) => write!(f, "written part does not compile: {first}"),
                None => f.write_str("written part does not compile"),
            },
        }
    }
}

impl std::error::Error for PartImportError {}

fn valid_part_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// One chord or single note of a voice.
struct Group {
    at: ScoreTick,
    end: ScoreTick,
    velocity_pct: i64,
    keys: Vec<u8>,
}

/// Splits `notes` (sorted by onset) into voices of chords that never overlap.
fn voices(notes: &[(ScoreTick, ScoreTick, u8, f32)]) -> Vec<Vec<Group>> {
    let mut voices: Vec<Vec<Group>> = Vec::new();
    for &(at, end, key, velocity) in notes {
        let velocity_pct = velocity_percent(velocity);
        let joins = |g: &Group| {
            g.at == at && g.end == end && g.velocity_pct == velocity_pct && !g.keys.contains(&key)
        };
        if let Some(group) = voices
            .iter_mut()
            .filter_map(|v| v.last_mut())
            .find(|g| joins(g))
        {
            group.keys.push(key);
            continue;
        }
        let group = Group {
            at,
            end,
            velocity_pct,
            keys: vec![key],
        };
        match voices
            .iter_mut()
            .find(|v| v.last().is_none_or(|g| g.end <= at))
        {
            Some(voice) => voice.push(group),
            None => voices.push(vec![group]),
        }
    }
    voices
}

fn velocity_percent(velocity: f32) -> i64 {
    (f64::from(velocity.clamp(0.0, 1.0)) * 100.0).round() as i64
}

/// The piece's tempo at `at`, where it is constant.
fn piece_bpm(spine: &FormSpine, at: ScoreTick) -> Option<f64> {
    let section = section_at(spine, at)?;
    match section.tempo {
        TempoCurve::ConstantBpm(bpm) => Some(bpm),
        _ => None,
    }
}

/// Where the file's tempo or meter differs from the piece's: compared at the
/// start, at every change in the file and at every change in the piece, with
/// the Standard MIDI File defaults (120 bpm, 4/4) before the file's first
/// event. A difference is reported where it begins.
fn tempo_and_meter_issues(
    smf: &SmfImport,
    spine: &FormSpine,
    form_end: ScoreTick,
    issues: &mut Vec<PartImportIssue>,
) {
    let mut points: Vec<ScoreTick> = vec![ScoreTick::ZERO];
    points.extend(smf.tempo.iter().map(|t| t.at));
    points.extend(smf.meters.iter().map(|m| m.at));
    for section in &spine.sections {
        points.push(section.span.start);
        points.extend(section.meter_changes.iter().map(|(at, _)| *at));
    }
    points.retain(|&at| at >= ScoreTick::ZERO && at < form_end);
    points.sort();
    points.dedup();

    let mut tempo_before = None;
    let mut meter_before = None;
    for at in points {
        let file_bpm = smf
            .tempo
            .iter()
            .rfind(|t| t.at <= at)
            .map_or(SMF_DEFAULT_BPM, |t| t.bpm());
        let piece = piece_bpm(spine, at);
        let now = (file_bpm, piece);
        if piece.is_none_or(|bpm| (bpm - file_bpm).abs() > 1e-3) && tempo_before != Some(now) {
            issues.push(PartImportIssue::Tempo { at, file_bpm });
        }
        tempo_before = Some(now);

        let (beats, unit) = smf
            .meters
            .iter()
            .rfind(|m| m.at <= at)
            .map_or(SMF_DEFAULT_METER, |m| (m.beats, m.unit));
        let piece = section_at(spine, at).map(|s| s.meter_from(at));
        let now = (beats, unit, piece);
        let differs = piece
            .is_none_or(|m| u16::from(m.beats) != u16::from(beats) || u16::from(m.unit) != unit);
        if differs && meter_before != Some(now) {
            issues.push(PartImportIssue::Meter { at, beats, unit });
        }
        meter_before = Some(now);
    }
}

/// The tempo a Standard MIDI File plays at before its first tempo event.
const SMF_DEFAULT_BPM: f64 = 120.0;
/// The meter a Standard MIDI File is in before its first time signature.
const SMF_DEFAULT_METER: (u8, u16) = (4, 4);

fn section_at(spine: &FormSpine, at: ScoreTick) -> Option<&SectionSpine> {
    spine
        .sections
        .iter()
        .find(|s| at >= s.span.start && at < s.span.end)
}

/// Writes track `options.track` of `smf` as a part file for `ws`'s piece.
pub fn import_part(
    smf: &SmfImport,
    ws: &CompiledWorkspace,
    options: &PartImportOptions<'_>,
) -> Result<PartImport, PartImportError> {
    import(smf, ws, options, None)
}

/// Infer named durations and a gate per section. Refuse if either edge of
/// any re-performed note differs by more than `budget` canonical ticks.
pub fn import_readable_part(
    smf: &SmfImport,
    ws: &CompiledWorkspace,
    options: &PartImportOptions<'_>,
    budget: u64,
) -> Result<PartImport, PartImportError> {
    import(smf, ws, options, Some(budget))
}

fn import(
    smf: &SmfImport,
    ws: &CompiledWorkspace,
    options: &PartImportOptions<'_>,
    budget: Option<u64>,
) -> Result<PartImport, PartImportError> {
    let name = options.part;
    if !valid_part_name(name) {
        return Err(PartImportError::InvalidPartName {
            name: name.to_owned(),
        });
    }
    if ws.parts.contains_key(name) {
        return Err(PartImportError::PartExists {
            name: name.to_owned(),
        });
    }
    let index = match options.track {
        Some(track) => {
            let found = smf.tracks.iter().position(|t| t.index == track).ok_or(
                PartImportError::TrackNotFound {
                    track,
                    tracks: smf.tracks.len(),
                },
            )?;
            if smf.tracks[found].notes.is_empty() {
                return Err(PartImportError::EmptyTrack { track });
            }
            found
        }
        None => {
            let with_notes: Vec<usize> = (0..smf.tracks.len())
                .filter(|&i| !smf.tracks[i].notes.is_empty())
                .collect();
            match with_notes[..] {
                [] => return Err(PartImportError::NoNotes),
                [only] => only,
                _ => {
                    return Err(PartImportError::SeveralTracks {
                        tracks: with_notes.iter().map(|&i| smf.tracks[i].index).collect(),
                    });
                }
            }
        }
    };
    let track = &smf.tracks[index];
    let channels: BTreeSet<u8> = track.notes.iter().map(|n| n.channel).collect();
    let channel = match options.channel {
        Some(channel) if !channels.contains(&channel) => {
            return Err(PartImportError::EmptyChannel {
                track: track.index,
                channel,
            });
        }
        Some(channel) => Some(channel),
        None if channels.len() > 1 => {
            return Err(PartImportError::SeveralChannels {
                track: track.index,
                channels: channels.into_iter().collect(),
            });
        }
        None => None,
    };
    let on_channel = |c: u8| channel.is_none_or(|chosen| chosen == c);
    let spine = &ws.topology.spine;
    let form_end = spine
        .sections
        .last()
        .map_or(ScoreTick::ZERO, |s| s.span.end);

    let mut issues: Vec<PartImportIssue> = smf
        .issues
        .iter()
        .filter(|issue| {
            let (issue_track, issue_channel) = read_issue_place(issue);
            issue_track == track.index && issue_channel.is_none_or(on_channel)
        })
        .cloned()
        .map(PartImportIssue::Read)
        .collect();
    tempo_and_meter_issues(smf, spine, form_end, &mut issues);

    let mut sorted: Vec<&SmfNote> = track
        .notes
        .iter()
        .filter(|n| on_channel(n.channel))
        .collect();
    sorted.sort_by_key(|n| (n.start, n.key));
    if budget.is_some()
        && issues
            .iter()
            .any(|issue| matches!(issue, PartImportIssue::Read(_)))
    {
        return Err(PartImportError::Reconstruction {
            reason: "the track contains rounded positions or ambiguous note edges".into(),
        });
    }
    let mut gates = BTreeMap::new();
    let mut zero_length = 0;
    let mut rounded = (0, 0.0_f32);
    let mut written = 0;
    let mut source = String::new();
    for section in &spine.sections {
        let mut cut = 0;
        let mut notes = Vec::new();
        for note in &sorted {
            if note.start < ScoreTick::ZERO || note.start >= form_end {
                return Err(PartImportError::OutsideForm {
                    at: note.start,
                    key: note.key,
                    form_end,
                });
            }
            if note.start < section.span.start || note.start >= section.span.end {
                continue;
            }
            if budget.is_some() && (note.end <= note.start || note.end > section.span.end) {
                return Err(PartImportError::Reconstruction {
                    reason: format!(
                        "MIDI {} at tick {} requires a cut or has no duration",
                        note.key, note.start.0
                    ),
                });
            }
            if note.end <= note.start {
                zero_length += 1;
                continue;
            }
            let end = if note.end > section.span.end {
                cut += 1;
                section.span.end
            } else {
                note.end
            };
            let error = (velocity_percent(note.velocity) as f32 / 100.0 - note.velocity).abs();
            if error > 0.5 / 127.0 {
                rounded.0 += 1;
                rounded.1 = rounded.1.max(error);
            }
            notes.push((note.start, end, note.key, note.velocity));
        }
        if cut > 0 {
            issues.push(PartImportIssue::CutAtSectionEnd {
                section: section.id.clone(),
                count: cut,
            });
        }
        if notes.is_empty() {
            continue;
        }
        written += notes.len();
        let mut scores = Vec::new();
        let mut parts = voices(&notes);
        let gate = if let Some(limit) = budget {
            let gate = readable::infer(section, &mut parts, limit)?;
            gates.insert(section.span.start, gate);
            gate
        } else {
            100
        };
        for voice in parts {
            let op = ScoreOverrideOp {
                part_id: name.to_owned(),
                occurrence: OccurrencePath(vec![section.id.clone()]),
                span: section.span,
                space: SketchCoordinateSpace::Chromatic,
                mode: ScoreOverrideMode::QuantizedScore,
                boundary_policy: BoundaryPolicy::ForbidCrossingSustains,
                notes: voice
                    .iter()
                    .flat_map(|g| {
                        g.keys.iter().map(|&key| SketchNoteAtom {
                            at: g.at,
                            dur: ScoreTick(g.end.0 - g.at.0),
                            coordinate: i16::from(key),
                            accidental_semitones: 0,
                            octave: (key / 12) as i8 - 1,
                            velocity: g.velocity_pct as f32 / 100.0,
                            origin_hash: None,
                        })
                    })
                    .collect(),
                asset_rel_path: None,
            };
            let bars = render_score_bars(&op, spine).map_err(|error| PartImportError::Write {
                section: section.id.clone(),
                error,
            })?;
            scores.push(bars);
        }
        write_part(&mut source, name, &section.id, &scores, gate);
    }
    if written == 0 {
        return Err(PartImportError::EmptyTrack { track: track.index });
    }
    if zero_length > 0 {
        issues.push(PartImportIssue::ZeroLength { count: zero_length });
    }
    if rounded.0 > 0 {
        issues.push(PartImportIssue::VelocityRounded {
            count: rounded.0,
            largest: rounded.1,
        });
    }
    let controls = track
        .controls
        .iter()
        .filter(|c| on_channel(c.channel))
        .count();
    if controls > 0 {
        issues.push(PartImportIssue::Controllers { count: controls });
    }
    let bends = track
        .pitch_bends
        .iter()
        .filter(|b| on_channel(b.channel))
        .count();
    if bends > 0 {
        issues.push(PartImportIssue::PitchBends { count: bends });
    }
    let compiled = verify(ws, name, &source)?;
    let timing = match budget {
        Some(limit) => readable::measure(&compiled, name, sorted, &gates, limit)?,
        None => Vec::new(),
    };
    Ok(PartImport {
        timing,
        source,
        track: track.index,
        notes: written,
        issues,
    })
}

/// Compiles the piece with the part added to its target file, so a part
/// that would not compile is an error here rather than in the next command.
fn verify(
    ws: &CompiledWorkspace,
    name: &str,
    source: &str,
) -> Result<CompiledWorkspace, PartImportError> {
    let target = if ws.source.files.contains_key(&ws.source.target_path) {
        ws.source.target_path.clone()
    } else {
        ws.source
            .loaded_files
            .first()
            .cloned()
            .unwrap_or_else(|| ws.source.target_path.clone())
    };
    let mut text = ws
        .source
        .files
        .get(&target)
        .map(ToString::to_string)
        .unwrap_or_default();
    text.push('\n');
    text.push_str(source);
    let compiled = recompile_with_sources(
        &mut muz_score::CompileSession::new(),
        ws,
        &BTreeMap::from([(target, text)]),
    )
    .map_err(|diagnostics| PartImportError::Compile { diagnostics })?;
    if !compiled.parts.contains_key(name) {
        return Err(PartImportError::Compile {
            diagnostics: Vec::new(),
        });
    }
    Ok(compiled)
}

/// The track, and the channel where there is one, of a read issue.
fn read_issue_place(issue: &SmfReadIssue) -> (usize, Option<u8>) {
    match *issue {
        SmfReadIssue::InexactTicks { track, .. } => (track, None),
        SmfReadIssue::UnterminatedNote { track, channel, .. }
        | SmfReadIssue::OrphanNoteOff { track, channel, .. }
        | SmfReadIssue::OverlappingSameKey { track, channel, .. } => (track, Some(channel)),
    }
}

/// Appends one section's declaration: a `score` value, or a `stack` of
/// one per voice, played at the written lengths (`.gate(100%)`), since the
/// file's lengths are already performed.
fn write_part(out: &mut String, name: &str, section: &str, scores: &[Vec<String>], gate: u8) {
    if !out.is_empty() {
        out.push('\n');
    }
    let score = |out: &mut String, bars: &[String], indent: &str| {
        out.push_str("score {\n");
        for bar in bars {
            out.push_str(indent);
            out.push_str("  | ");
            out.push_str(bar);
            out.push_str(" |\n");
        }
        out.push_str(indent);
        out.push('}');
    };
    out.push_str(&format!("part {name} in {section} : Poly = "));
    match scores {
        [one] => score(out, one, ""),
        _ => {
            out.push_str("stack([\n");
            for (i, bars) in scores.iter().enumerate() {
                out.push_str("  ");
                score(out, bars, "  ");
                out.push_str(if i + 1 < scores.len() { ",\n" } else { "\n" });
            }
            out.push_str("])");
        }
    }
    out.push_str(&format!(".gate({gate}%)\n"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::CANONICAL_PPQ;

    #[test]
    fn overlapping_notes_split_into_voices_and_chords_stay_together() {
        let b = |beats: f64| ScoreTick((beats * CANONICAL_PPQ as f64) as i64);
        let notes = [
            (b(0.0), b(1.0), 60, 0.8),
            (b(0.0), b(1.0), 64, 0.8),
            (b(0.5), b(2.0), 67, 0.8),
            (b(1.0), b(2.0), 72, 0.5),
        ];
        let v = voices(&notes);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].len(), 2);
        assert_eq!(v[0][0].keys, [60, 64]);
        assert_eq!(v[0][1].keys, [72]);
        assert_eq!(v[1][0].keys, [67]);
    }

    /// The written part is compiled with the piece before it is handed back.
    #[test]
    fn a_part_that_does_not_compile_is_an_error() {
        let ws = muz_score::compile_source_str(
            "piece.mz",
            "piece p\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n",
        )
        .unwrap();
        let good = "part x in a#1 : Poly = score {\n  | c4:w |\n}.gate(100%)\n";
        assert!(verify(&ws, "x", good).is_ok());
        let unknown_section = good.replace("a#1", "b#1");
        assert!(matches!(
            verify(&ws, "x", &unknown_section),
            Err(PartImportError::Compile { diagnostics }) if !diagnostics.is_empty()
        ));
    }
}
