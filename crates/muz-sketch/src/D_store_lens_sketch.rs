//! The sketch preview is the exact text apply writes.

use crate::*;
use muz_types::{Meter, SectionSpine, TempoCurve};

fn spine() -> FormSpine {
    let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
    FormSpine {
        key: None,
        section_keys: Default::default(),
        sections: vec![SectionSpine {
            id: "verse#1".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(bar * 4),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        part_overrides: Default::default(),
        pickup_ticks: ScoreTick::ZERO,
        tail_s: None,
    }
}

#[test]
fn preview_is_exactly_what_apply_writes_for_every_note() {
    // More than six notes, a chord and a bar crossing: the old preview truncated after six
    // notes, dropped octaves and ran everything into one bar.
    let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
    let q = CANONICAL_PPQ;
    let mut roll = SketchRoll::new(
        "lead",
        OccurrencePath(vec!["verse#1".into()]),
        TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(bar * 2),
        },
        spine(),
        SketchCoordinateSpace::Chromatic,
    );
    for (i, midi) in [60.0, 62.0, 64.0, 65.0, 67.0, 69.0].iter().enumerate() {
        roll.add_note_midi(
            *midi,
            ScoreTick(i as i64 * q / 2),
            ScoreTick(q / 2),
            0.8,
            false,
        )
        .unwrap();
    }
    roll.add_note_midi(48.0, ScoreTick(3 * q), ScoreTick(2 * q), 0.8, false)
        .unwrap();
    roll.add_note_midi(55.0, ScoreTick(3 * q), ScoreTick(2 * q), 0.8, false)
        .unwrap();
    let op = roll.to_score_override_op().unwrap();
    let applied = muz_score::render_score_override(&op, &roll.spine).unwrap();
    assert_eq!(roll.preview_mz_override(), applied.trim_end());
    assert!(
        applied.contains("| c4:e d4:e e4:e f4:e g4:e a4:e [c3~ g3~]:q |\n    | [c3 g3]:q r:h. |"),
        "{applied}"
    );
}

#[test]
fn a_note_tied_into_the_span_is_an_incoming_sustain() {
    use muz_score::{PitchSpec, ToneAtom};
    use muz_types::{Seconds, TieFrom};
    let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
    let tone = |id, tie: Option<u64>| ToneAtom {
        id: DefId(id),
        pitch: PitchSpec::Midi(71.0),
        velocity: 0.8,
        tie_from: tie.map(|p| TieFrom {
            prev_tone: DefId(p),
            glide: Seconds(0.0),
        }),
    };
    let voicing = |id, at, tie| ScoreEvent::Voicing {
        voicing_id: DefId(100 + id),
        at: ScoreTick(at),
        dur: ScoreTick(bar),
        tones: vec![tone(id, tie)],
        strum: None,
        gate: 1.0,
    };
    // `b4~:w | b4:w`: two events, the second tied from the first.
    let part = PartScore {
        part_id: "lead".into(),
        events: vec![voicing(1, 0, None), voicing(2, bar, Some(1))],
        syllables: Vec::new(),
    };
    let span = TickSpan {
        start: ScoreTick(bar),
        end: ScoreTick(bar * 2),
    };
    let sustains = detect_incoming_sustains(&part, span, &spine());
    assert_eq!(sustains.len(), 1, "{sustains:?}");
    assert_eq!(sustains[0].tone_id, DefId(1));
    assert_eq!(sustains[0].ends_at, ScoreTick(bar * 2));
    let mut roll = SketchRoll::from_part_score(
        &part,
        OccurrencePath(vec!["verse#1".into()]),
        span,
        spine(),
        SketchCoordinateSpace::Chromatic,
    );
    roll.boundary_policy = BoundaryPolicy::ForbidCrossingSustains;
    assert_eq!(
        roll.to_score_override_op(),
        Err(SketchError::CrossingSustainsForbidden { count: 1 })
    );
    // Nothing is tied into the first bar.
    let first = TickSpan {
        start: ScoreTick(0),
        end: ScoreTick(bar),
    };
    assert!(detect_incoming_sustains(&part, first, &spine()).is_empty());
}

#[test]
fn change_records_can_name_their_target_file() {
    let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
    let roll = SketchRoll::new(
        "lead",
        OccurrencePath(vec!["verse#1".into()]),
        TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(bar),
        },
        spine(),
        SketchCoordinateSpace::Chromatic,
    );
    let rec = roll
        .to_change_record_for(
            "01J00000000000000000000001",
            0,
            "d",
            "s",
            Some("piece.mz".into()),
        )
        .unwrap();
    assert_eq!(rec.target_file.as_deref(), Some("piece.mz"));
    assert_eq!(
        roll.to_change_record("01J00000000000000000000001", 0, "d", "s")
            .unwrap()
            .target_file,
        None
    );
}
