#![allow(non_snake_case)]
//! The performed tones (seconds, levels) of the notation for drum-lane
//! barlines, per-step level and flam, grace notes, repeat endings, hairpins
//! and fermatas, through the same lowering `mz render` uses.

use muz_perform::lower_part_performed;
use muz_score::{CompiledWorkspace, compile_source_str};

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("notation.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// (onset s, release s, MIDI pitch, velocity) of every performed tone of `part`.
fn performed(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, f64, f64, f32)> {
    let p = lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &ws.topology.spine,
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
    p.tones
        .iter()
        .map(|t| (t.onset.0, t.release.0, t.pitch_midi, t.velocity))
        .collect()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

const HEAD: &str = "piece n\nmeter 4/4\ntempo 120bpm\n";

#[test]
fn a_two_bar_drum_lane_and_a_flam_perform_where_they_are_written() {
    let ws = compile(&format!(
        "{HEAD}form a:2\npart d : Drums {{ drums {{\n\
         | kick: x . . . | x . x . |\n\
         | snare: . . x@flam . | . . X@pp . |\n}} }}\n\
         track t = d -> synth.drums() -> master\n"
    ));
    let t = performed(&ws, "d");
    let kick: Vec<f64> = t.iter().filter(|x| x.2 == 36.0).map(|x| x.0).collect();
    // Half a second per beat.
    assert_eq!(kick, [0.0, 2.0, 3.0]);
    let snare: Vec<_> = t.iter().filter(|x| x.2 == 38.0).collect();
    assert_eq!(snare.len(), 3, "{snare:?}");
    // The flam's grace is 0.04 beats (20 ms) before its hit, at half its level.
    assert!(close(snare[0].0, 1.0 - 0.02), "{snare:?}");
    assert!(close(snare[1].0, 1.0), "{snare:?}");
    assert!((snare[0].3 - 0.5 * snare[1].3).abs() < 1e-6, "{snare:?}");
    // `X@pp` is played at `pp`, not at an accent's level.
    assert!(close(snare[2].0, 3.0) && snare[2].3 < 0.4, "{snare:?}");
}

#[test]
fn a_grace_note_leads_into_its_note_on_the_beat() {
    let ws = compile(&format!(
        "{HEAD}form a:1\npart p : Mono {{ score {{ | c4:h d4:g e4:h | }} }}\n\
         track t = p -> synth.studio() -> master\n"
    ));
    let t = performed(&ws, "p");
    assert_eq!(t.len(), 3);
    // e4 is written on beat 3 (1 s); its grace takes a thirty-second (62.5 ms).
    assert!(close(t[1].0, 1.0) && t[1].2 == 62.0, "{t:?}");
    assert!(close(t[2].0, 1.0625) && t[2].2 == 64.0, "{t:?}");
    assert!(t[1].1 <= t[2].0 + 1e-9, "{t:?}");
}

#[test]
fn a_volta_and_a_hairpin_perform_in_order() {
    let ws = compile(&format!(
        "{HEAD}form a:4\npart p {{ score {{ | c4:q@pp@< d4:q e4:q f4:q |1 g4:w@ff |2 a4:w@mp | * 2 }} }}\n\
         track t = p -> synth.studio() -> master\n"
    ));
    let t = performed(&ws, "p");
    let pitches: Vec<f64> = t.iter().map(|x| x.2).collect();
    assert_eq!(
        pitches,
        [60.0, 62.0, 64.0, 65.0, 67.0, 60.0, 62.0, 64.0, 65.0, 69.0]
    );
    // Pass 1 climbs from pp to ff; pass 2 restarts at pp and moves to mp.
    let v: Vec<f32> = t.iter().map(|x| x.3).collect();
    assert!(
        v[0] < v[1] && v[1] < v[2] && v[2] < v[3] && v[3] < v[4],
        "{v:?}"
    );
    assert!((v[5] - v[0]).abs() < 1e-6, "{v:?}");
    assert!(v[8] < v[4] && v[9] > v[8], "{v:?}");
    // The first ending fills bar 2 (2 s); the second pass starts at bar 3 (4 s)
    // and its ending fills bar 4 (6 s).
    assert!(
        close(t[4].0, 2.0) && close(t[5].0, 4.0) && close(t[9].0, 6.0),
        "{t:?}"
    );
}

#[test]
fn a_fermata_lengthens_its_note_and_delays_everything_after_it() {
    let ws = compile(&format!(
        "{HEAD}form a:2\npart p {{ score {{ | c4:h d4:h@fermata | e4:w | }} }}\n\
         part b {{ score {{ | c3:w | c3:h c3:h | }} }}\n\
         track t = p -> synth.studio() -> master\ntrack u = b -> synth.studio() -> master\n"
    ));
    let t = performed(&ws, "p");
    // d4 starts at 1 s and is held for 2 s instead of 1; e4 comes at 3 s.
    assert!(close(t[1].0, 1.0), "{t:?}");
    assert!(close(t[2].0, 3.0), "{t:?}");
    assert!(t[1].1 > 2.5, "{t:?}");
    // The other part holds with it: its bar-two notes come after the fermata.
    let b = performed(&ws, "b");
    assert!(close(b[1].0, 3.0) && close(b[2].0, 4.0), "{b:?}");
    assert!(b[0].1 > 2.5, "{b:?}");
}
