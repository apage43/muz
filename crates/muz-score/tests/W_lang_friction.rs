//! Guards for friction reports that were already fixed when this lane started,
//! written in the shape each report describes.
#![allow(non_snake_case)]

use muz_score::{PitchSpec, ScoreEvent, compile_source_str};

#[test]
fn a_block_part_splicing_a_whole_song_pattern_without_in_covers_every_section() {
    // `part x : Poly { score { #{full_song_pattern} } }` over a several-section
    // form used to keep only the first section's notes.
    let src = "piece p\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2 b:2 a:2\n\
               let song = score { | c4:w | d4:w | e4:w | f4:w | g4:w | a4:w | }\n\
               part x : Poly { score { #{song} } }\n\
               track t = x -> synth.studio() -> master\n";
    let ws = compile_source_str("p.mz", src).expect("compiles");
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
    let pitches: Vec<i32> = ws.parts["x"]
        .score
        .events
        .iter()
        .flat_map(|ScoreEvent::Voicing { tones, .. }| {
            tones.iter().map(|t| match &t.pitch {
                PitchSpec::Midi(m) => *m as i32,
                other => panic!("unexpected pitch {other:?}"),
            })
        })
        .collect();
    assert_eq!(pitches, vec![60, 62, 64, 65, 67, 69]);
}

#[test]
fn guards_over_a_let_list_of_parts_see_the_parts_notes() {
    let src = "piece p\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2\n\
               part pa in a { score { | c4:w | c4:w | } }\n\
               part pb in a { score { | d4:h d4:h | d4:w | } }\n\
               let ALL = [pa, pb]\n\
               check all(ALL, fn(p) => len(notes(p)) > 0)\n\
               check len(notes(ALL[1])) == 3\n\
               check span(ALL[0]) == 8beats\n\
               track t = pa -> synth.studio() -> master\n\
               track u = pb -> synth.studio() -> master\n";
    let ws = compile_source_str("p.mz", src).expect("compiles");
    assert_eq!(ws.check_assertions.len(), 3);
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
}
