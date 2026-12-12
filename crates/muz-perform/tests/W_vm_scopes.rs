//! Modifier scopes on pattern values: a pattern combined from patterns with their own
//! `.with(...)`, or a part used as a pattern, performs each clause on its own notes only,
//! once, and an enclosing clause then reaches everything inside it.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, lower_part_performed};
use muz_score::{CompiledWorkspace, compile_source_str};

const HEAD: &str = "piece scopes\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1 b:1 a:1\n";

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace, part: &str) -> PerformedPart {
    lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &ws.topology.spine,
    )
    .unwrap()
}

/// `(pitch, onset ms, release ms, velocity)` of every tone, by onset then pitch.
fn sounding(part: &PerformedPart) -> Vec<(f64, f64, f64, f32)> {
    let ms = |s: f64| (s * 1e6).round() / 1e3;
    let mut out: Vec<_> = part
        .tones
        .iter()
        .map(|t| (t.pitch_midi, ms(t.onset.0), ms(t.release.0), t.velocity))
        .collect();
    out.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0)));
    out
}

/// Onset in ms of the tones of each pitch, by pitch.
fn onsets(part: &PerformedPart) -> Vec<(f64, f64)> {
    let mut out: Vec<_> = sounding(part).into_iter().map(|t| (t.0, t.1)).collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    out
}

#[test]
fn W_vm_a_part_used_as_a_pattern_performs_each_declaration_clause_on_its_own_notes() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with displace(10ms), roll(2)\n}}\npart lead in b : Poly {{\n  score {{ | g4:q a4:q b4:q c5:q | }}\n}}\npart echo : Poly = lead\n"
    );
    let ws = compile(&src);
    let lead = perform(&ws, "lead");
    let echo = perform(&ws, "echo");
    // Section `b` is neither displaced nor rolled, in `lead` or in `echo`.
    let b_notes: Vec<_> = sounding(&echo)
        .into_iter()
        .filter(|t| (2000.0..4000.0).contains(&t.1))
        .collect();
    assert_eq!(
        b_notes.iter().map(|t| t.1).collect::<Vec<_>>(),
        [2000.0, 2500.0, 3000.0, 3500.0]
    );
    // `echo` sounds exactly as `lead` does: each occurrence of `a` displaced once and
    // rolled once.
    assert_eq!(sounding(&echo), sounding(&lead));
    assert_eq!(echo.tones.len(), 4 + 2 * 4 * 2);
}

#[test]
fn W_vm_combined_patterns_keep_each_modifier_to_its_own_notes() {
    const ONCE: &str = "piece scopes\nmeter 4/4\ntempo 120bpm\nform a:1\n";
    let part = |pattern: &str| {
        let ws = compile(&format!("{ONCE}part g in a : Poly = {pattern}\n"));
        onsets(&perform(&ws, "g"))
    };
    let c = "seq([rest(1beats), note(C4, 1beats)])";
    let e = "seq([rest(1beats), note(E4, 1beats)])";
    // Only the displaced item moves.
    assert_eq!(
        part(&format!("stack([{c}.with(displace(10ms)), {e}])")),
        [(60.0, 510.0), (64.0, 500.0)]
    );
    // The same clause on two items is applied to each once, never twice to both.
    assert_eq!(
        part(&format!(
            "stack([{c}.with(displace(10ms)), {e}.with(displace(10ms))])"
        )),
        [(60.0, 510.0), (64.0, 510.0)]
    );
    // `seq` likewise.
    assert_eq!(
        part(&format!("seq([{c}.with(displace(10ms)), {e}])")),
        [(60.0, 510.0), (64.0, 1500.0)]
    );
    // An enclosing clause reaches everything inside, after the inner one.
    assert_eq!(
        part(&format!(
            "stack([{c}.with(displace(10ms)), {e}]).with(displace(5ms))"
        )),
        [(60.0, 515.0), (64.0, 505.0)]
    );
    // Including the notes an inner modifier added: the flam's grace note moves too.
    assert_eq!(
        part(&format!(
            "stack([{c}.with(flam(20ms)), {e}]).with(displace(5ms))"
        )),
        [(60.0, 485.0), (60.0, 505.0), (64.0, 505.0)]
    );
    // A pattern spliced into a score block keeps its modifiers to its own notes.
    let ws = compile(&format!(
        "{ONCE}let lick = {c}.with(displace(10ms))\npart g in a : Poly {{\n  score {{ | #{{lick}} e4:h | }}\n}}\n"
    ));
    assert_eq!(onsets(&perform(&ws, "g")), [(60.0, 510.0), (64.0, 1000.0)]);
}

#[test]
fn W_vm_an_override_clause_stays_with_the_override_notes_in_the_part_pattern() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n}}\noverride a#1 / lead {{\n  score {{ | g4:q a4:q b4:q c5:q | }}\n  with displace(10ms)\n}}\npart echo : Poly = lead\n"
    );
    let ws = compile(&src);
    assert_eq!(
        sounding(&perform(&ws, "echo")),
        sounding(&perform(&ws, "lead"))
    );
    let displaced = sounding(&perform(&ws, "echo"))
        .into_iter()
        .filter(|t| t.1.fract() != 0.0 || (t.1 % 500.0) != 0.0)
        .count();
    assert_eq!(displaced, 4);
}
