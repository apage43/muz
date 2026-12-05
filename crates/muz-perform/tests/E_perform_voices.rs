//! Voice allocation: a slot stays busy through its release tail, and the cap steals by rule.
#![allow(non_snake_case)]

use muz_perform::{
    DEFAULT_MAX_VOICES, PerformWarning, PerformedTone, StolenVoice, VoicePolicy, allocate_voices,
    allocate_voices_with, lower_part_performed,
};
use muz_score::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, Meter, ScoreTick, Seconds, SectionSpine, TempoCurve, TickSpan,
    TieFrom,
};

fn tone(id: u64, onset: f64, release: f64) -> PerformedTone {
    PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(100 + id),
        tick_span: TickSpan::default(),
        onset: Seconds(onset),
        release: Seconds(release),
        pitch_midi: 60.0 + id as f64,
        velocity: 0.8,
        tie_from: None,
        phones: Vec::new(),
        lyric: String::new(),
    }
}

fn slots(allocations: &[(u16, bool)]) -> Vec<u16> {
    allocations.iter().map(|a| a.0).collect()
}

#[test]
fn a_released_note_keeps_its_slot_while_other_slots_are_unused() {
    // Three notes one after another, each released before the next begins.
    let line = [tone(1, 0.0, 0.25), tone(2, 0.5, 0.75), tone(3, 1.0, 1.25)];
    assert_eq!(slots(&allocate_voices(&line)), [0, 1, 2]);
}

#[test]
fn a_slot_is_free_again_once_its_release_tail_has_ended() {
    let policy = VoicePolicy {
        max_voices: 8,
        release_tail: Seconds(0.5),
    };
    let line = [
        tone(1, 0.0, 1.0),
        // 0.2 s after the first note-off: its release is still ringing.
        tone(2, 1.2, 1.4),
        // 1.0 s after it: slot 0 is free; slot 1 (released at 1.4) is not yet.
        tone(3, 2.0, 2.2),
    ];
    let allocation = allocate_voices_with(&line, &policy);
    assert_eq!(slots(&allocation.allocations), [0, 1, 0]);
    assert!(allocation.stolen.is_empty());
}

#[test]
fn the_cap_steals_a_ringing_slot_before_a_held_one_and_the_oldest_first() {
    let policy = VoicePolicy {
        max_voices: 2,
        ..Default::default()
    };
    let tones = [
        tone(1, 0.0, 1.0),
        tone(2, 0.5, 3.0),
        // Both slots are in use; slot 0 is only ringing out, so it goes first.
        tone(3, 2.0, 4.0),
        // Both are held now; the one that started earliest (tone 2) is cut.
        tone(4, 2.5, 5.0),
    ];
    let allocation = allocate_voices_with(&tones, &policy);
    assert_eq!(slots(&allocation.allocations), [0, 1, 0, 1]);
    assert_eq!(
        allocation.stolen,
        vec![
            StolenVoice {
                slot: 0,
                tone_id: DefId(1),
                by: DefId(3),
                at: Seconds(2.0),
                held: false
            },
            StolenVoice {
                slot: 1,
                tone_id: DefId(2),
                by: DefId(4),
                at: Seconds(2.5),
                held: true
            },
        ]
    );
}

#[test]
fn a_tied_tone_still_glides_in_its_predecessors_slot() {
    let mut tones = vec![tone(1, 0.0, 0.5), tone(2, 0.0, 0.5), tone(3, 0.5, 1.0)];
    tones[2].tie_from = Some(TieFrom {
        prev_tone: DefId(2),
        glide: Seconds(0.03),
    });
    assert_eq!(allocate_voices(&tones), [(0, false), (1, false), (1, true)]);
}

#[test]
fn more_simultaneous_notes_than_voices_is_reported_and_stays_inside_the_cap() {
    let beat = CANONICAL_PPQ;
    let spine = FormSpine {
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(16 * beat),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..Default::default()
    };
    // 17 two-bar notes, each its own voicing, entering a sixteenth apart.
    let events = (0..17)
        .map(|i| ScoreEvent::Voicing {
            voicing_id: DefId(100 + i),
            at: ScoreTick(i as i64 * beat / 4),
            dur: ScoreTick(8 * beat),
            tones: vec![ToneAtom {
                id: DefId(1 + i),
                pitch: PitchSpec::Midi(48.0 + i as f64),
                velocity: 0.8,
                tie_from: None,
            }],
            strum: None,
            gate: 1.0,
        })
        .collect();
    let part = PartScore {
        part_id: "pad".into(),
        events,
        syllables: Vec::new(),
    };
    let performed = lower_part_performed(&part, None, &spine).unwrap();
    assert!(
        performed
            .allocations
            .iter()
            .all(|a| a.0 < DEFAULT_MAX_VOICES)
    );
    // The seventeenth note takes the slot of the first, which is still held.
    assert_eq!(performed.allocations[16], (0, false));
    assert_eq!(
        performed.warnings,
        vec![PerformWarning::VoiceStolen {
            tone_id: DefId(1),
            by: DefId(17),
            at_s: 2.0
        }]
    );
}
