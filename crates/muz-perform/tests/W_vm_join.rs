//! Composer friction report "No slur or legato join for sampled instruments": a slurred
//! note keeps its own identity in the score and in the performed part, and reaches the
//! instrument as a glide on the sounding voice (no new attack), even when the written
//! notes overlap.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, lower_part_performed, lower_performed_to_gestures};
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::GestureKind;

const HEAD: &str = "piece join\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n";

fn compile(body: &str) -> CompiledWorkspace {
    let src = format!("{HEAD}{body}\ntrack t = v -> synth.studio() -> master\n");
    compile_source_str("piece.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace) -> PerformedPart {
    lower_part_performed(
        &ws.parts["v"].score,
        Some(&ws.parts["v"].performance),
        &ws.topology.spine,
    )
    .unwrap()
}

/// `(on, glide, off)` counts, and the pitches of the tones that never get a note-off.
fn note_events(part: &PerformedPart, ws: &CompiledWorkspace) -> (usize, usize, usize, Vec<f64>) {
    let events =
        lower_performed_to_gestures(part, &[], None, &ws.topology.spine, 48_000, 0, 480_000);
    let (mut on, mut glide, mut off) = (0, 0, 0);
    let mut released = Vec::new();
    for e in &events {
        match e.kind {
            GestureKind::NoteOn { .. } => on += 1,
            GestureKind::NoteGlide { .. } => glide += 1,
            GestureKind::NoteOff { tone_id, .. } => {
                off += 1;
                released.push(tone_id);
            }
            _ => {}
        }
    }
    let held = part
        .tones
        .iter()
        .filter(|t| !released.contains(&t.tone_id))
        .map(|t| t.pitch_midi)
        .collect();
    (on, glide, off, held)
}

#[test]
fn W_vm_a_slurred_note_that_overlaps_the_one_before_joins_it() {
    for pattern in [
        // Overlapping notes rebuilt from records, the second flagged as slurred.
        "from_notes([{at: 0beats, dur: 1.5beats, pitch: C4}, {at: 1beats, dur: 1beats, pitch: D4, slur: true}], 4beats)",
        // The same with `note(..., slur = true)`.
        "stack([note(C4, 1.5beats), seq([rest(1beats), note(D4, 1beats, slur = true)])])",
        // Adjacent written notes under a slur, as before.
        "score { | c4:q( d4:q) r:h | }",
    ] {
        let ws = compile(&format!("part v in a : Poly = {pattern}"));
        let part = perform(&ws);
        // Both notes stay in the performed part, each with its own pitch and identity.
        let mut pitches: Vec<f64> = part.tones.iter().map(|t| t.pitch_midi).collect();
        pitches.sort_by(f64::total_cmp);
        assert_eq!(pitches, [60.0, 62.0], "{pattern}");
        assert_ne!(part.tones[0].tone_id, part.tones[1].tone_id);
        let second = part.tones.iter().find(|t| t.pitch_midi == 62.0).unwrap();
        let first = part.tones.iter().find(|t| t.pitch_midi == 60.0).unwrap();
        assert_eq!(
            second.tie_from.map(|t| t.prev_tone),
            Some(first.tone_id),
            "{pattern}"
        );
        // One attack; the second note glides on the first one's voice, which it ends.
        assert_eq!(
            note_events(&part, &ws),
            (1, 1, 1, vec![60.0]),
            "{pattern}: (on, glide, off, never released)"
        );
    }
}

#[test]
fn W_vm_overlapping_notes_without_a_slur_still_attack_each() {
    let ws = compile(
        "part v in a : Poly = from_notes([{at: 0beats, dur: 1.5beats, pitch: C4}, {at: 1beats, dur: 1beats, pitch: D4}], 4beats)",
    );
    let part = perform(&ws);
    assert!(part.tones.iter().all(|t| t.tie_from.is_none()));
    assert_eq!(note_events(&part, &ws), (2, 0, 2, vec![]));
}

#[test]
fn W_vm_note_slur_must_be_a_boolean() {
    let src = format!(
        "{HEAD}part v in a : Poly = note(C4, 1beats, slur = 1)\ntrack t = v -> synth.studio() -> master\n"
    );
    let err = compile_source_str("piece.mz", &src).unwrap_err();
    assert!(err.iter().any(|d| d.message.contains("slur")), "{err:#?}");
}
