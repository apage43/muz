#![allow(non_snake_case)]
//! A grace note sings into the syllable of the note it leads into, but the
//! syllable's text goes to that note, never to the grace.

use muz_perform::lower_part;
use muz_score::compile_source_str;

#[test]
fn a_grace_note_never_takes_the_syllable_text() {
    let src = "piece g\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               part v : Poly {\n  score { | c4:g d4:q e4:q f4:q g4:q | }\n  lyrics \"la di da do\"\n}\n\
               track t = v -> synth.studio() -> master\n";
    let ws = compile_source_str("g.mz", src).unwrap_or_else(|d| panic!("{d:#?}"));
    let mut tones = lower_part(&ws.parts["v"].score, &ws.topology.spine).unwrap();
    tones.sort_by_key(|t| t.tick_span.start);
    let lyrics: Vec<&str> = tones.iter().map(|t| t.lyric.as_str()).collect();
    assert_eq!(lyrics, ["", "la", "di", "da", "do"]);
    // The grace still sings the onset of `la`.
    assert_eq!(tones[0].phones.first().map(String::as_str), Some("L"));
    assert!(!tones[1].phones.iter().any(|p| p == "L"));
}
