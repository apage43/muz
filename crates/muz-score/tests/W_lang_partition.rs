#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ as BEAT, ScoreTick, TickSpan};

fn events(ws: &CompiledWorkspace, name: &str) -> Vec<(i64, i64)> {
    ws.parts[name]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, dur, .. }| (at.0, at.0 + dur.0))
        .collect()
}

fn compile(source: &str) -> CompiledWorkspace {
    compile_source_str("time.mz", source).unwrap_or_else(|d| panic!("{d:#?}"))
}

#[test]
fn notation_and_fitted_attacks_stay_together_across_pickup_meter_change_and_ramp() {
    for n in [7, 11, 13] {
        let beat = format!("c4:q/{n} {}", "c4 ".repeat(n - 1));
        let mut bars = String::from("| ");
        let mut beats = 0;
        for width in [1].into_iter().chain([4; 16]).chain([3; 16]) {
            bars.push_str(&beat.repeat(width));
            bars.push_str("| ");
            beats += width;
        }
        let ws = compile(&format!(
            "piece partition\npickup 1beats\nmeter 4/4, b: 3/4\n\
            tempo ramp(120bpm -> 84bpm)\nform a:16 b:16\n\
            part written {{ score {{ {bars} }} }}\n\
            part fitted = note(C4, 1beats).repeat({n}, span = 1beats).repeat({beats})\n"
        ));
        assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
        let hits = events(&ws, "written");
        assert_eq!(hits, events(&ws, "fitted"));
        assert_eq!(hits.len(), beats * n);
        let mut cursor = 0;
        for (i, (at, end)) in hits.into_iter().enumerate() {
            assert_eq!(cursor, at);
            assert!(end > at);
            assert_eq!(end, ((i + 1) as i64 * BEAT + n as i64 / 2) / n as i64);
            cursor = end;
        }
        assert_eq!(cursor, BEAT * beats as i64);
    }
}

#[test]
fn fitted_and_literal_copies_have_different_clocks() {
    let ws = compile(
        "piece clocks\nform a:1\n\
        let cell = note(C4, 1beats / 7)\n\
        part copies = cell.repeat(7)\npart product = cell * 7\n\
        part fitted = cell.repeat(7, span = 1beats)\n\
        part hits = drums({kick: \"xxxxxxx\"}, 1beats)\n",
    );
    assert_eq!(events(&ws, "copies"), events(&ws, "product"));
    assert_eq!(events(&ws, "copies")[6].1, 960_001);
    assert_eq!(events(&ws, "fitted")[6].1, 960_000);
    assert_eq!(events(&ws, "hits"), events(&ws, "fitted"));
}

#[test]
fn rejects_sub_tick_durations_and_wrong_units() {
    for expr in [
        "note(C4, 1beats).repeat(7, span = 6ticks)",
        "note(C4, 1beats).repeat(0, span = 1beats)",
        "note(C4, 1beats).repeat(7, span = 1s)",
        "score { | c4:1/65535/65535 | }",
        "drums({kick: \"xxxxxxx\"}, 6ticks)",
    ] {
        let source = format!("piece too_short\nform a:1\npart keys = {expr}\n");
        let errs = compile_source_str("time.mz", &source).unwrap_err();
        assert!(
            errs.iter()
                .any(|d| matches!(d.code.as_str(), "E0346" | "E0347")),
            "{expr} {errs:?}"
        );
    }
}

#[test]
fn signed_and_wide_spans_share_a_boundary() {
    let span = TickSpan {
        start: ScoreTick(i64::MIN),
        end: ScoreTick(i64::MAX),
    };
    assert_eq!(span.partition(0, 1, 2).unwrap().end, ScoreTick(0));
    assert_eq!(span.partition(1, 2, 2).unwrap().start, ScoreTick(0));
    assert_eq!(span.boundary(i64::MAX, i64::MAX).unwrap(), span.end);
    assert!(span.boundary(1, 0).is_err());
    assert!(span.partition(1, 1, 2).is_err());
}

#[test]
fn rests_chords_drums_and_lanes_use_the_same_boundaries() {
    let ws = compile(
        r#"piece grouping
meter 1/4
form a:1
part chordal { score { | [c4 e4]:q/7 r d4 r f4:2/7 g4:q/7 | } }
part kit_part { drums { | kick: x x x x x x x | } }
let hit = note(C4, 2beats).lane("dynamic", curve([[0beats, 0.1], [2beats, 0.9]]))
part pulse = hit.repeat(7, span = 1beats)
"#,
    );
    let grid = events(&ws, "pulse");
    assert_eq!(events(&ws, "kit_part"), grid);
    assert_eq!(
        events(&ws, "chordal"),
        vec![grid[0], grid[2], (grid[4].0, grid[5].1), grid[6]]
    );
    let gestures = &ws.parts["pulse"].performance.gestures;
    assert_eq!(gestures.len(), 7);
    for (lane, (at, end)) in gestures.iter().zip(grid) {
        assert_eq!(lane.ticks(), [ScoreTick(at), ScoreTick(end)]);
    }
}
