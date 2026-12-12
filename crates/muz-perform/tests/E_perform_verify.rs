//! Verification probes: variations of the original perform-layer defects.
#![allow(non_snake_case)]

use muz_perform::{GestureSchedule, PerformError, lower_part_performed, performance_diagnostics};
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::{CANONICAL_PPQ, GestureKind, NodeId};

const BEAT: i64 = CANONICAL_PPQ;
const RATE: u32 = 1000;

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("verify.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn chased(schedule: &GestureSchedule, node: NodeId, frame: u64) -> f32 {
    schedule
        .initial_state_at(node, frame)
        .into_iter()
        .find_map(|e| match e.kind {
            GestureKind::ParamSet { value, .. } => Some(value),
            _ => None,
        })
        .expect("a chased parameter value")
}

/// Two ramps on one parameter meet at a section boundary with a jump. Whatever order the
/// lines are written in, the later ramp must not be cancelled by the earlier one's end.
#[test]
fn ramps_that_meet_at_a_boundary_do_not_cancel_each_other() {
    let head = "piece verify\nmeter 4/4\ntempo 120bpm\nform a:1 a:1\npart lead in a : Poly {\n  score { | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\n";
    let first = "automate t.instrument.cutoff_hz in a#1: 200Hz -> 800Hz";
    let second = "automate t.instrument.cutoff_hz in a#2: 300Hz -> 1000Hz";
    for lines in [[first, second], [second, first]] {
        let ws = compile(&format!("{head}{}\n{}\n", lines[0], lines[1]));
        let topo = &ws.topology;
        let node = topo.automations[0].target_node;
        let schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
        // One bar is 2 s; the second ramp is half-way at 3 s.
        assert!(
            (chased(&schedule, node, 1000) - 500.0).abs() < 1e-3,
            "{lines:?}"
        );
        let mid = chased(&schedule, node, 3000);
        assert!((mid - 650.0).abs() < 1e-3, "{lines:?}: {mid}");

        // The block events end on the second ramp, not on the first ramp's last value.
        let mut events = Vec::new();
        schedule.events_for_block(node, 2000, 1, &mut events);
        let last = events.iter().rev().find_map(|e| match e.kind {
            GestureKind::ParamLinearRamp { target, .. } => Some(("ramp", target)),
            GestureKind::ParamSet { value, .. } => Some(("set", value)),
            _ => None,
        });
        assert_eq!(last, Some(("ramp", 1000.0)), "{lines:?}: {events:?}");
    }
}

/// `mute ... during` windows past the end of the form fade inside the export tail instead
/// of collapsing onto the form's last frame.
#[test]
fn a_mute_window_in_the_tail_is_not_clamped_to_the_form_end() {
    // A two-bar form ends at beat 8, 4 s in; the mute runs from beat 9 to beat 11.
    let ws = compile(
        "piece verify\nmeter 4/4\ntempo 120bpm\nform a:2\npart lead in a : Poly {\n  score { | c4:w | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\nmute [t] during (9beats, 11beats)\n",
    );
    let topo = &ws.topology;
    let mute = topo
        .automations
        .iter()
        .find(|a| a.node_path.ends_with(".mute.gain_db"))
        .expect("a mute lane");
    let schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    // Half-way through the window, 5 s in, the track is at the mute floor.
    let floor = mute.waypoints.iter().map(|w| w.1).fold(0.0_f32, f32::min);
    assert!(floor < -60.0);
    assert_eq!(chased(&schedule, mute.target_node, 5000), floor);
    assert_eq!(chased(&schedule, mute.target_node, 6000), 0.0);
    assert!(schedule.last_event_frame().unwrap() >= 5500);
}

/// A displacement that would start the first note well before the piece is refused, and
/// `mz check` gets the error with the source span of the modifier that asked for it.
#[test]
fn a_push_before_the_start_is_refused_with_the_modifier_span() {
    let src = "piece verify\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n  with swing(60%), displace(-100ms)\n}\n";
    let ws = compile(src);
    let err = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            PerformError::InClause {
                scope: 0,
                modifier: Some(1),
                ..
            }
        ),
        "{err:?}"
    );
    assert!(
        matches!(
            err.cause(),
            PerformError::OnsetBeforeStart {
                modifier: "displace",
                ..
            }
        ),
        "{err:?}"
    );
    let found = performance_diagnostics(&ws);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].code, "E0518");
    let at = &src[found[0].span.start as usize..found[0].span.end as usize];
    assert_eq!(at, "displace(-100ms)");
}

/// A hairpin written on a section that recurs runs across each occurrence on its own.
#[test]
fn a_hairpin_runs_once_per_occurrence() {
    let ws = compile(
        "piece verify\nmeter 4/4\ntempo 120bpm\nform a:1 a:1\npart lead in a : Poly {\n  score { | c4:q d4:q e4:q f4:q | }\n  with dynamics(0.5, 1.0)\n}\n",
    );
    let part = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let velocity_at = |beat: i64| {
        part.tones
            .iter()
            .find(|t| t.tick_span.start.0 == beat * BEAT)
            .map(|t| t.velocity)
            .unwrap()
    };
    // Each occurrence starts at half and ends at full, from the same written velocity.
    assert!((velocity_at(0) - velocity_at(4)).abs() < 1e-6);
    assert!((velocity_at(3) - velocity_at(7)).abs() < 1e-6);
    assert!(velocity_at(0) < velocity_at(3));
}

/// Swing in a part whose section recurs keeps its bar phase in every occurrence.
#[test]
fn swing_in_a_recurring_section_after_an_odd_bar_keeps_its_phase() {
    let ws = compile(
        "piece verify\nmeter 4/4, b#1: 7/8\ntempo 120bpm\nform a:1 b:1 a:1\npart lead in a : Poly {\n  score { | c4:e d4:e e4:e f4:e g4:e a4:e b4:e c5:e | }\n  with swing(66%)\n}\n",
    );
    let part = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    // The second `a` starts after 4 + 3.5 beats = 3.75 s.
    let start = 4 * BEAT + 7 * BEAT / 2;
    let onset = |tick: i64| {
        part.tones
            .iter()
            .find(|t| t.tick_span.start.0 == tick)
            .map(|t| t.onset.0)
            .unwrap()
    };
    assert!((onset(start) - 3.75).abs() < 1e-9);
    assert!((onset(start + BEAT / 2) - (3.75 + 0.33)).abs() < 1e-9);
}
