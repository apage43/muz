//! The sketch preview is the exact text apply writes.

use crate::*;
use muz_types::{Meter, SectionSpine, TempoCurve};

fn spine() -> FormSpine {
    let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
    FormSpine {
        key: None,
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
