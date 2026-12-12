//! Composer friction reports about strummed chords, guarded end to end: the written
//! pattern is compiled and performed, and the onsets of the chord tones are compared.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, lower_part_performed};
use muz_score::{CompiledWorkspace, compile_source_str, compile_target};

const HEAD: &str = "piece strums\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1 b:1\n";

fn perform(ws: &CompiledWorkspace, part: &str) -> PerformedPart {
    lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &ws.topology.spine,
    )
    .unwrap()
}

/// Onset in milliseconds of each tone, from the lowest pitch up.
fn onsets_by_pitch(part: &PerformedPart) -> Vec<f64> {
    let mut tones: Vec<(f64, f64)> = part
        .tones
        .iter()
        .map(|t| (t.pitch_midi, t.onset.0))
        .collect();
    tones.sort_by(|a, b| a.0.total_cmp(&b.0));
    tones
        .into_iter()
        .map(|(_, onset)| (onset * 1000.0).round())
        .collect()
}

fn strummed(src: &str) -> Vec<f64> {
    let ws = compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"));
    onsets_by_pitch(&perform(&ws, "g"))
}

/// "`from_notes` splits chords, so `strum` stops staggering them."
#[test]
fn W_vm_from_notes_keeps_chords_together_for_strum() {
    for rebuilt in [
        "from_notes(notes(chord([C4, E4, G4], 4beats)), 4beats)",
        "from_notes(notes(score { | [c4 e4 g4]:w | }), 4beats)",
        "from_notes(map(notes(chord([C4, E4, G4], 4beats)), fn(n) => { ...n, velocity: 0.7 }), 4beats)",
        "stack([from_notes(notes(chord([C4, E4, G4], 4beats)), 4beats), rest(4beats)])",
    ] {
        let src = format!("{HEAD}part g in a : Poly = {rebuilt}.with(strum(down 10ms))\n");
        assert_eq!(strummed(&src), [0.0, 10.0, 20.0], "{rebuilt}");
    }
    // Two chords stay two strokes, each staggered on its own.
    let src = format!(
        "{HEAD}part g in a : Poly = from_notes(notes(score {{ | [c4 e4]:h [d4 f4]:h | }}), 4beats).with(strum(down 10ms))\n"
    );
    assert_eq!(strummed(&src), [0.0, 1000.0, 10.0, 1010.0]);
}

/// "`strum(up t)` can silently strum downward."
#[test]
fn W_vm_strum_up_strums_upward_when_the_module_binds_up_and_down() {
    // An up-strum starts on the highest string.
    let up = [20.0, 10.0, 0.0];
    let defs = "fn up(x) = x\nfn down(x) = x\n";
    for part in [
        "let step = 10ms\npart g in a : Poly = chord([C4, E4, G4], 4beats).with(strum(up step))\n",
        "let step = 10ms\npart g in a : Poly {\n  score { | [c4 e4 g4]:w | }\n  with strum(up step)\n}\n",
        "fn stroke(t) = strum(up t)\npart g in a : Poly = chord([C4, E4, G4], 4beats).with(stroke(10ms))\n",
        "part g in a : Poly = chord([C4, E4, G4], 4beats).with(strum(direction = up, step = 10ms))\n",
    ] {
        assert_eq!(strummed(&format!("{HEAD}{defs}{part}")), up, "{part}");
    }

    // The helpers and the binding live in an imported library, as in the report.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("strokes.mz"),
        "fn up(p) = p\nfn down(p) = p\nfn stroke_up(t = 10ms) = strum(up t)\nfn stroke_down(t = 10ms) = strum(down t)\n",
    )
    .unwrap();
    let piece = dir.path().join("piece.mz");
    std::fs::write(
        &piece,
        format!(
            "{HEAD}use \"strokes.mz\"\npart g in a : Poly = chord([C4, E4, G4], 4beats).with(stroke_up())\npart h in b : Poly {{\n  score {{ | [c4 e4 g4]:w | }}\n  with stroke_down()\n}}\n"
        ),
    )
    .unwrap();
    let ws = compile_target(&piece).unwrap_or_else(|d| panic!("{d:#?}"));
    assert_eq!(onsets_by_pitch(&perform(&ws, "g")), up);
    assert_eq!(
        onsets_by_pitch(&perform(&ws, "h")),
        [2000.0, 2010.0, 2020.0]
    );

    // A value that is not a direction is refused, not read as one.
    let src = format!(
        "{HEAD}let d = \"sideways\"\npart g in a : Poly = chord([C4, E4, G4], 4beats).with(strum(d, 10ms))\n"
    );
    assert!(compile_source_str("piece.mz", &src).is_err());
}
