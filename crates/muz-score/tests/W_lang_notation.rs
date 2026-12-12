#![allow(non_snake_case)]
//! Pitch and notation semantics of pattern values: degree notes under
//! `transpose`, reading an unplaced degree note, pitch-shaped binding names.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::Diagnostic;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

/// MIDI pitches of every tone of a part, in order.
fn pitches(ws: &CompiledWorkspace, part: &str) -> Vec<f64> {
    ws.parts[part]
        .score
        .events
        .iter()
        .flat_map(|ScoreEvent::Voicing { tones, .. }| {
            tones.iter().map(|t| match &t.pitch {
                PitchSpec::Midi(m) => *m,
                other => panic!("unexpected pitch {other:?}"),
            })
        })
        .collect()
}

#[track_caller]
fn all_checks_pass(ws: &CompiledWorkspace) {
    assert!(!ws.check_assertions.is_empty());
    for c in &ws.check_assertions {
        assert!(c.passed, "line {}: {:?}", c.line, c.comparison);
    }
}

#[test]
fn transpose_moves_degree_notes_and_they_still_follow_the_chord() {
    let src = "piece t\nmeter 4/4\nform a:1 b:1\nharmony a = | Am |\nharmony b = | F |\n\
               let m = score { | ^1:q ^3:q ^5:q c4:q | }\n\
               part x in a = m.transpose(12st)\n\
               part x in b = m.transpose(-2st)\n";
    let ws = ok(src);
    assert_eq!(
        pitches(&ws, "x"),
        vec![
            // Over Am, an octave up: A5 C6 E6, and the plain c4 moves too.
            81.0, 84.0, 88.0, 72.0, //
            // Over F, a whole tone down: Eb4 G4 Bb4.
            63.0, 67.0, 70.0, 58.0,
        ]
    );
}

#[test]
fn a_fractional_transpose_applies_to_degree_notes_too() {
    let src = "piece t\nmeter 4/4\nform a:1\nharmony a = | C |\n\
               part x in a = score { | ^1:h c4:h | }.transpose(0.5st)\n";
    let ws = ok(src);
    assert_eq!(pitches(&ws, "x"), vec![60.5, 60.5]);
}

#[test]
fn an_unplaced_degree_note_reads_in_the_pieces_key() {
    // `^1` is the tonic in the written octave, `^3` the key's third above it.
    let src = "piece k\nmeter 4/4\nkey A minor\nform a:1\nharmony a = | Am |\n\
               let m = score { | ^1:q ^3:q ^5:q ^8:q | }\n\
               check notes(m)[0].pitch == a4\n\
               check notes(m)[1].pitch == c5\n\
               check notes(m)[3].pitch == a5\n\
               check notes(m.transpose(12st))[1].pitch == c6\n\
               check m.notes[2].pitch == e5\n\
               check get(m, \"notes\")[2].pitch == e5\n\
               check len(m.filter_notes(fn(n) => n.pitch == c5).notes) == 1\n\
               part x in a = m\n";
    all_checks_pass(&ok(src));
    // Without a `key`, C major.
    let src = "piece k\nmeter 4/4\nform a:1\n\
               let m = score { | ^3:w | }\ncheck notes(m)[0].pitch == e4\n";
    all_checks_pass(&ok(src));
}

#[test]
fn a_mapped_degree_note_with_its_pitch_unchanged_still_follows_the_chord() {
    let src = "piece k\nmeter 4/4\nkey C major\nform a:1 b:1\n\
               harmony a = | Am |\nharmony b = | G |\n\
               let m = score { | ^1:h ^3:h | }.map_notes(fn(n) => { ...n, velocity: 0.5 })\n\
               let moved = score { | ^1:w | }.map_notes(fn(n) => { ...n, pitch: n.pitch + 1st })\n\
               part x in a = m\npart x in b = m\npart y in a = moved\n";
    let ws = ok(src);
    // Over Am then G, as the unmapped pattern would be.
    assert_eq!(pitches(&ws, "x"), vec![69.0, 72.0, 67.0, 71.0]);
    // A pitch the function changed is that pitch: C#4, not a degree over Am.
    assert_eq!(pitches(&ws, "y"), vec![61.0]);
    let ScoreEvent::Voicing { tones, .. } = &ws.parts["x"].score.events[0];
    assert_eq!(tones[0].velocity, 0.5);
}

#[test]
fn pitch_shaped_names_bind_and_read_as_names() {
    // The reported shape: variants named like pitches, then used.
    let src = "piece n\nmeter 4/4\nform a:1\n\
               let F1 = [1, 2]\nlet G2 = [3]\nlet B1 = [4]\n\
               let all = [F1, G2, B1]\n\
               check len(all) == 3\ncheck all[0][1] == 2\n\
               fn bump(C4) = C4 + 1\ncheck bump(1) == 2\n\
               check notes(note(C4, 1beats))[0].pitch == 60\n\
               let y = Bb3 + 0\nlet Bb3 = 7\ncheck y == 7\n\
               part x in a { score { | F1:w | } }\n";
    let ws = ok(src);
    all_checks_pass(&ws);
    // Score text keeps its own lexing: `F1` there is the note F1.
    assert_eq!(pitches(&ws, "x"), vec![29.0]);
}

#[test]
fn parenthesized_chord_extensions_reach_the_harmony() {
    // The reported shape: a minor chord with an added ninth, in a harmony block.
    let src = "piece c\nmeter 4/4\nkey A minor\nform a:2\n\
               harmony a = | Am(add9) | G7(b9, #11) |\n\
               part x in a { score { | ^9:w | ^9:h ^11:h | } }\n";
    let ws = ok(src);
    // The added ninth of Am is B; the flat ninth and sharp eleventh of G7.
    assert_eq!(pitches(&ws, "x"), vec![83.0, 80.0, 85.0]);
}
