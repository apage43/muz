//! A part is published to the piece's modules only when something can observe it. These
//! guard that a later declaration (or override) of a part still reads what the part holds
//! so far, directly or through a function, and that other parts see the whole part.

#![allow(non_snake_case)]

use muz_score::{PitchSpec, ScoreEvent, compile_source_str};

fn pitches(src: &str, part: &str) -> Vec<f64> {
    let ws = compile_source_str("publish.mz", src).unwrap_or_else(|e| panic!("{e:?}"));
    let mut out = Vec::new();
    for ev in &ws.parts[part].events {
        let ScoreEvent::Voicing { tones, .. } = ev;
        for t in tones {
            if let PitchSpec::Midi(m) = t.pitch {
                out.push(m);
            }
        }
    }
    out
}

const HEAD: &str = "piece publish_probe\n\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2 b:2\n\n";

#[test]
fn W_query_publish_a_later_declaration_reads_the_part_so_far() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:w | d4:w | }}\n}}\n\n\
         part lead in b : Poly = lead.transpose(12st)\n\n\
         part copy : Poly = lead\n"
    );
    assert_eq!(pitches(&src, "lead"), vec![60.0, 62.0, 72.0, 74.0]);
    assert_eq!(pitches(&src, "copy"), vec![60.0, 62.0, 72.0, 74.0]);
}

#[test]
fn W_query_publish_a_later_declaration_reads_the_part_through_a_function() {
    let src = format!(
        "{HEAD}fn up() = lead.transpose(7st)\n\n\
         part lead in a : Poly {{\n  score {{ | c4:w | d4:w | }}\n}}\n\n\
         part lead in b : Poly = up()\n"
    );
    assert_eq!(pitches(&src, "lead"), vec![60.0, 62.0, 67.0, 69.0]);
}
