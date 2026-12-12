//! `float`, `num` and `int` of score time in a per-note function read beats,
//! as they do outside one, never raw ticks.
#![allow(non_snake_case)]

use muz_perform::lower_part_performed;
use muz_score::compile_source_str;

#[test]
fn a_per_note_function_reads_score_time_magnitudes_in_beats() {
    let src = "piece m\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               fn ramp(n) = { velocity: clamp(float(n.in_bar) / 4.0 + int(n.dur) / 8.0, 0.0, 1.0) }\n\
               part lead in a : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n  with ramp\n}\n";
    let ws = compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"));
    let part = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let mut tones: Vec<(f64, f32)> = part.tones.iter().map(|t| (t.onset.0, t.velocity)).collect();
    tones.sort_by(|a, b| a.0.total_cmp(&b.0));
    let velocities: Vec<f32> = tones.iter().map(|t| t.1).collect();
    // Beats 0..3 of the bar over four, plus one beat of length over eight.
    assert_eq!(velocities, [0.125, 0.375, 0.625, 0.875]);
}
