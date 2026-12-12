//! `mz import midi`: a part exported to a Standard MIDI File and imported
//! back into the same piece plays the same notes.

use super::*;
use crate::{PartImportError, PartImportIssue, PartImportOptions, import_part, read_smf};

const SPINE: &str = r#"piece importable
meter 4/4
tempo 100bpm
key C major
form a:2 b:1
"#;

/// Chords, rests, a velocity change, a tie across a barline and a second
/// voice that overlaps the first.
const LEAD: &str = r#"
part lead : Poly = stack([
  score {
    | c4:q [e4 g4]:q@vel(60%) r:e a4:e b4~:q | b4:e c5:e d5:h. | [c4 e4 g4]:w |
  },
  score {
    | r:e g3:h.@vel(45%) r:e | c3:w | r:h g2:h |
  }
])
"#;

const TRACK: &str = "\ntrack lead_trk = lead -> synth.studio () -> master @ -3dB\n";

/// `(start, end, key, velocity)` of every note the SMF export of `ws` writes
/// for `track`.
#[allow(clippy::type_complexity)] // the file's bytes and its (start, end, key, velocity) rows
fn smf_notes(ws: &CompiledWorkspace, track: &str) -> (Vec<u8>, Vec<(i64, i64, u8, f32)>) {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("take.mid");
    export_smf(
        &muz_perform::PerformancePlan::new(ws, &ws.topology),
        &out,
        false,
    )
    .unwrap();
    let bytes = std::fs::read(&out).unwrap();
    let smf = read_smf(&bytes).unwrap();
    let track = smf
        .tracks
        .iter()
        .find(|t| t.name.as_deref() == Some(track))
        .unwrap();
    let mut notes: Vec<_> = track
        .notes
        .iter()
        .map(|n| {
            (
                n.start.0,
                n.end.0,
                n.key,
                (n.velocity * 1000.0).round() / 1000.0,
            )
        })
        .collect();
    notes.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (bytes, notes)
}

#[test]
fn an_exported_part_imports_back_to_the_same_notes() {
    let original = compile(&format!("{SPINE}{LEAD}{TRACK}"));
    let (bytes, exported) = smf_notes(&original, "lead_trk");
    assert_eq!(exported.len(), 13);

    let piece = compile(SPINE);
    let smf = read_smf(&bytes).unwrap();
    let lead_track = smf
        .tracks
        .iter()
        .find(|t| t.name.as_deref() == Some("lead_trk"))
        .unwrap()
        .index;
    // The conductor track holds no notes, so the one note track is found.
    let imported = import_part(
        &smf,
        &piece,
        &PartImportOptions {
            part: "lead",
            track: None,
            channel: None,
        },
    )
    .unwrap();
    assert_eq!(imported.track, lead_track);
    assert_eq!(imported.notes, 13);
    // The tied b4 crosses no section boundary; nothing is lost.
    assert!(imported.issues.is_empty(), "{:?}", imported.issues);

    let reimported = compile(&format!("{SPINE}\n{}{TRACK}", imported.source));
    let (_, again) = smf_notes(&reimported, "lead_trk");
    assert_eq!(again, exported, "{}", imported.source);
}

#[test]
fn notes_held_into_the_next_section_are_cut_and_reported() {
    let held = "\npart lead : Poly {\n  score {\n    | c4:w | e4:h g4~:h | g4:w |\n  }\n}\n";
    let original = compile(&format!("{SPINE}{held}{TRACK}"));
    let (bytes, _) = smf_notes(&original, "lead_trk");
    let smf = read_smf(&bytes).unwrap();
    let imported = import_part(
        &smf,
        &compile(SPINE),
        &PartImportOptions {
            part: "lead",
            track: None,
            channel: None,
        },
    )
    .unwrap();
    assert_eq!(
        imported.issues,
        [PartImportIssue::CutAtSectionEnd {
            section: "a#1".to_owned(),
            count: 1,
        }]
    );
    let reimported = compile(&format!("{SPINE}\n{}{TRACK}", imported.source));
    let (_, notes) = smf_notes(&reimported, "lead_trk");
    // The held g4 now ends with section `a` (bar 3 starts at beat 8).
    assert!(
        notes.contains(&(6 * CANONICAL_PPQ, 8 * CANONICAL_PPQ, 67, 0.8)),
        "{notes:?}"
    );
    assert_eq!(notes.len(), 3);
}

#[test]
fn import_refuses_what_it_cannot_write() {
    let original = compile(&format!("{SPINE}{LEAD}{TRACK}"));
    let (bytes, _) = smf_notes(&original, "lead_trk");
    let smf = read_smf(&bytes).unwrap();
    let import = |ws: &CompiledWorkspace, part: &str, track: Option<usize>| {
        import_part(
            &smf,
            ws,
            &PartImportOptions {
                part,
                track,
                channel: None,
            },
        )
    };
    assert!(matches!(
        import(&original, "lead", None),
        Err(PartImportError::PartExists { .. })
    ));
    let piece = compile(SPINE);
    assert!(matches!(
        import(&piece, "two words", None),
        Err(PartImportError::InvalidPartName { .. })
    ));
    assert!(matches!(
        import(&piece, "lead", Some(0)),
        Err(PartImportError::EmptyTrack { track: 0 })
    ));
    assert!(matches!(
        import(&piece, "lead", Some(9)),
        Err(PartImportError::TrackNotFound { track: 9, .. })
    ));
    // A form too short for the take.
    let short = compile(&SPINE.replace("form a:2 b:1", "form a:1"));
    assert!(matches!(
        import(&short, "lead", None),
        Err(PartImportError::OutsideForm { .. })
    ));
}

/// One track of quarter notes on beats 0 to 9, with the given tempo and
/// meter events.
fn take(tempo: Vec<SmfTempo>, meters: Vec<SmfMeter>) -> SmfImport {
    let beat = |b: i64| ScoreTick(b * CANONICAL_PPQ);
    SmfImport {
        format: 1,
        ticks_per_beat: 960,
        tempo,
        meters,
        tracks: vec![SmfTrack {
            index: 0,
            notes: (0..10)
                .map(|b| SmfNote {
                    channel: 0,
                    key: 60,
                    velocity: 0.8,
                    start: beat(b),
                    end: beat(b + 1),
                })
                .collect(),
            ..SmfTrack::default()
        }],
        issues: Vec::new(),
    }
}

fn import_issues(smf: &SmfImport, spine: &str) -> Vec<PartImportIssue> {
    import_part(
        smf,
        &compile(spine),
        &PartImportOptions {
            part: "lead",
            track: None,
            channel: None,
        },
    )
    .unwrap()
    .issues
}

/// The file's tempo and meter are compared with the piece's wherever either
/// changes, and a file without a tempo or time signature plays at the
/// Standard MIDI File defaults (120 bpm, 4/4).
#[test]
fn tempo_and_meter_differences_are_reported_wherever_they_begin() {
    let at = |beats: i64| ScoreTick(beats * CANONICAL_PPQ);
    let tempo = |bpm: f64| SmfTempo {
        at: at(0),
        micros_per_beat: (60e6 / bpm) as u32,
    };
    // No tempo event: the file plays at 120 bpm, the piece at 100.
    assert_eq!(
        import_issues(&take(Vec::new(), Vec::new()), SPINE),
        [PartImportIssue::Tempo {
            at: at(0),
            file_bpm: 120.0,
        }]
    );
    // The same tempo at the start: nothing to report.
    assert!(import_issues(&take(vec![tempo(100.0)], Vec::new()), SPINE).is_empty());
    // The piece slows down in `b`; the file does not.
    let slower = SPINE.replace("tempo 100bpm", "tempo 100bpm, b: 80bpm");
    assert_eq!(
        import_issues(&take(vec![tempo(100.0)], Vec::new()), &slower),
        [PartImportIssue::Tempo {
            at: at(8),
            file_bpm: 100.0,
        }]
    );
    // The piece is in 3/4 from `b`; the file stays in 4/4.
    let waltz = SPINE.replace("meter 4/4", "meter 4/4, b: 3/4");
    assert_eq!(
        import_issues(&take(vec![tempo(100.0)], Vec::new()), &waltz),
        [PartImportIssue::Meter {
            at: at(8),
            beats: 4,
            unit: 4,
        }]
    );
    // The file starts in 3/4 and turns to 4/4 where the piece turns to 3/4.
    let meter = |beats: i64, n: u8| SmfMeter {
        at: at(beats),
        beats: n,
        unit: 4,
    };
    assert_eq!(
        import_issues(
            &take(vec![tempo(100.0)], vec![meter(0, 3), meter(8, 4)]),
            &waltz
        ),
        [
            PartImportIssue::Meter {
                at: at(0),
                beats: 3,
                unit: 4,
            },
            PartImportIssue::Meter {
                at: at(8),
                beats: 4,
                unit: 4,
            },
        ]
    );
}

/// The lens writer lays a section out in one bar length, so a section whose
/// meter changes inside it is refused as a typed write error, not written
/// on the wrong bars.
#[test]
fn a_meter_change_inside_a_section_is_refused() {
    let mixed = SPINE.replace("meter 4/4", "meter 4/4, a#1 [bar 2]: 3/4");
    let result = import_part(
        &take(Vec::new(), Vec::new()),
        &compile(&mixed),
        &PartImportOptions {
            part: "lead",
            track: None,
            channel: None,
        },
    );
    assert!(
        matches!(
            &result,
            Err(PartImportError::Write { section, error: muz_score::LensEditError::SpanNotBarAligned { .. } })
                if section == "a#1"
        ),
        "{result:?}"
    );
}

/// A format-0 file holds every instrument in one track, told apart by
/// channel: notes on several channels are not merged into one part.
#[test]
fn notes_on_several_channels_need_a_channel() {
    let mut smf = take(Vec::new(), Vec::new());
    let track = &mut smf.tracks[0];
    for note in track.notes.iter_mut().step_by(2) {
        note.channel = 9;
    }
    track.controls.push(SmfControl {
        at: ScoreTick(0),
        channel: 0,
        cc: 7,
        value: 0.5,
    });
    let import = |channel: Option<u8>| {
        import_part(
            &smf,
            &compile(SPINE),
            &PartImportOptions {
                part: "lead",
                track: None,
                channel,
            },
        )
    };
    assert_eq!(
        import(None),
        Err(PartImportError::SeveralChannels {
            track: 0,
            channels: vec![0, 9],
        })
    );
    assert_eq!(
        import(Some(3)),
        Err(PartImportError::EmptyChannel {
            track: 0,
            channel: 3,
        })
    );
    let drums = import(Some(9)).unwrap();
    assert_eq!(drums.notes, 5);
    // The controller is on the other channel.
    assert!(
        !drums
            .issues
            .iter()
            .any(|i| matches!(i, PartImportIssue::Controllers { .. })),
        "{:?}",
        drums.issues
    );
    let keys = import(Some(0)).unwrap();
    assert_eq!(keys.notes, 5);
    assert!(
        keys.issues
            .contains(&PartImportIssue::Controllers { count: 1 })
    );
}

#[test]
fn readable_measures_each_compiled_note_and_enforces_both_edges() {
    let example = compile(&format!(
        "{SPINE}\npart lead in a : Poly = score {{ | [c4 e4]:q g4:q r:h | c5:w | }}\n{TRACK}"
    ));
    let (bytes, _) = smf_notes(&example, "lead_trk");
    let mut smf = read_smf(&bytes).unwrap();
    let piece = compile(SPINE);
    let opts = PartImportOptions {
        part: "copy",
        track: None,
        channel: None,
    };
    let read =
        |smf: &crate::SmfImport, limit| crate::import_readable_part(smf, &piece, &opts, limit);
    assert!(
        read(&smf, 0)
            .unwrap()
            .timing
            .iter()
            .all(|n| n.gate_percent == 92)
    );
    let track = smf.tracks.iter().position(|t| !t.notes.is_empty()).unwrap();
    let notes = &mut smf.tracks[track].notes;
    notes[2].start.0 += 37;
    notes[2].end.0 -= 45;
    let result = read(&smf, 45).unwrap();
    assert_eq!(result.timing.len(), 4);
    assert_eq!(
        (result.timing[2].onset_error, result.timing[2].release_error),
        (-37, 45)
    );
    assert!(read(&smf, 44).is_err());
    smf.tracks[track].notes[2].start.0 += 10;
    assert!(read(&smf, 45).is_err());
    smf.tracks[track].notes[3].end.0 = 9 * muz_types::CANONICAL_PPQ;
    assert!(read(&smf, u64::MAX).is_err());
}
