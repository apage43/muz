//! `group_by` returns a list of groups, so the std helpers built on it
//! (`pat.arpeggiate`, `piano.accompaniment`, `piano.arrange`, `piano.pedal`,
//! `chk.max_simultaneous`) produce real notes instead of MIDI-0 ones.
#![allow(non_snake_case)]

use muz_score::compile_target;
use muz_types::Diagnostic;

fn compile_piece(body: &str) -> muz_score::CompiledWorkspace {
    let tmp = tempfile::tempdir().expect("temp dir");
    let piece = tmp.path().join("groups.mz");
    std::fs::write(
        &piece,
        format!(
            "piece groups\nuse \"std/patterns.mz\" as pat\nuse \"std/piano.mz\" as piano\n\
             use \"std/voicings.mz\" as voicings\ntempo 120bpm\nmeter 4/4\nkey C major\nform a:2\n{body}"
        ),
    )
    .expect("write piece");
    compile_target(&piece).unwrap_or_else(|errors: Vec<Diagnostic>| {
        panic!(
            "should compile:\n{}",
            errors
                .iter()
                .map(|d| format!("{} {}", d.code, d.message))
                .collect::<Vec<_>>()
                .join("\n")
        )
    })
}

#[test]
fn accompaniment_and_arrange_play_the_chord_tones() {
    let ws = compile_piece(
        "let ch = seq([chord([c3, e3, g3], 4beats), chord([f3, a3, c4], 4beats)])\n\
         let mel = seq([note(e5, 4beats), note(f5, 4beats)])\n\
         let acc = piano.accompaniment(ch)\n\
         check len(notes(acc)) == 8\n\
         check all(notes(acc), fn(n) => n.pitch >= 48 && n.velocity == 0.52 && any(n.tags, fn(t) => t == \"left\"))\n\
         check map(notes(acc), fn(n) => n.pitch) == [48, 55, 52, 55, 53, 60, 57, 60]\n\
         let both = piano.arrange(ch, mel)\n\
         check len(notes(both)) == 10\n\
         check all(notes(both), fn(n) => n.pitch >= 36)\n\
         part p in a : Poly = both\n\
         track t = p -> synth.studio() -> master\n",
    );
    assert_eq!(ws.check_assertions.len(), 5);
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
}

#[test]
fn the_reference_arpeggiate_example_plays_real_pitches_on_the_beat_grid() {
    let ws = compile_piece(
        "harmony a = | Cmaj7 | Cmaj7 |\n\
         let motif = score { | [c4 e4 g4 b4]:w | }\n\
         let arp_line = pat.arpeggiate(voicings.drop2(motif), [0, 2, 1, 3], 0.5beats)\n  \
           .express({ brightness: [[0.0, 0.3], [1.0, 0.85]] })\n\
         check len(notes(arp_line)) == 8\n\
         check all(notes(arp_line), fn(n) => n.pitch > 40)\n\
         check map(notes(arp_line), fn(n) => n.at) == map(range(8), fn(i) => i * 0.5beats)\n\
         part lead_arp in a : Poly = arp_line\n\
         track t = lead_arp -> synth.studio() -> master\n",
    );
    assert!(
        ws.check_assertions.iter().all(|c| c.passed),
        "{:?}",
        ws.check_assertions
    );
}
