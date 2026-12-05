//! Repairs found while verifying the performance-VM lane: each test failed before its fix.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, lower_part_performed};
use muz_score::{CompiledWorkspace, compile_source_str};

const HEAD: &str = "piece verify\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n";

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace, part: &str) -> PerformedPart {
    lower_part_performed(
        &ws.parts[part],
        ws.part_performance.get(part),
        &ws.topology.spine,
    )
    .unwrap()
}

/// `(pitch, onset ms)` of every tone, by pitch then onset.
fn onsets(part: &PerformedPart) -> Vec<(f64, f64)> {
    let mut out: Vec<_> = part
        .tones
        .iter()
        .map(|t| (t.pitch_midi, (t.onset.0 * 1e6).round() / 1e3))
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    out
}

const REED: &str = "patch reed(air: Ratio = 0.0) : Instrument {\n  node tone = osc.saw(note.freq)\n  node env = env.adsr(5ms, 10ms, 100%, 50ms)\n  out stereo(tone * env * (1.0 + air))\n}\n";

/// The automation points `(beat, value)` and smoothness of the lane `air` on track `t`.
fn air(ws: &CompiledWorkspace) -> (Vec<(f64, f32)>, bool) {
    let seg = ws
        .topology
        .automations
        .iter()
        .find(|a| a.node_path == "t.instrument.air")
        .expect("an air lane");
    let points = seg
        .waypoints
        .iter()
        .map(|w| (w.0.0 as f64 / muz_types::CANONICAL_PPQ as f64, w.1))
        .collect();
    (points, seg.smooth)
}

/// A smooth lane cut part-way through a ramp (here where its place ends) keeps the shape
/// it was written with up to the cut. It used to restart as a new smoothstep from the
/// last breakpoint to the cut, so beat 2 of a 0..8-beat swell read 0.25 instead of 0.156.
#[test]
fn W_vm_a_smooth_lane_cut_part_way_keeps_its_shape() {
    let ws = compile(&format!(
        "{HEAD}{REED}part v in a : Mono = score {{ | c4:w | }}.lane(\"air\", curve([[0, 0.0], [8, 1.0]], \"smooth\"))\ntrack t = v -> reed() -> master\n"
    ));
    let (points, smooth) = air(&ws);
    // Followed with straight pieces, as finely as a renderer plays a smooth ramp.
    assert!(!smooth);
    assert!(points.len() > 8, "{points:?}");
    let smoothstep = |u: f64| u * u * (3.0 - 2.0 * u);
    for &(beat, value) in &points {
        assert!(beat <= 4.0, "{points:?}");
        let expected = smoothstep(beat / 8.0);
        assert!(
            (f64::from(value) - expected).abs() < 1e-6,
            "{beat}: {value}"
        );
    }
    assert_eq!(points.last().unwrap().0, 4.0);
    assert!(points.iter().any(|p| p.0 == 2.0));

    // A smooth lane that is not cut stays a smooth lane with its own breakpoints.
    let ws = compile(&format!(
        "{HEAD}{REED}part v in a : Mono = score {{ | c4:w | }}.lane(\"air\", curve([[0, 0.0], [4, 1.0]], \"smooth\"))\ntrack t = v -> reed() -> master\n"
    ));
    assert_eq!(air(&ws), (vec![(0.0, 0.0), (4.0, 1.0)], true));
}

/// A pattern returned from `flat_map_notes` keeps its own modifiers to its own notes, and
/// the modifiers that reached the note it replaces reach it too. Its scopes used to be
/// read as the outer pattern's, so a flam inside it came out as the outer displacement.
#[test]
fn W_vm_a_pattern_returned_by_flat_map_notes_keeps_its_modifier_scopes() {
    let part = |map: &str| {
        let ws = compile(&format!(
            "{HEAD}let a = seq([rest(1beats), note(C4, 1beats)]).with(displace(10ms))\nlet b = seq([rest(1beats), note(E4, 1beats)])\npart g in a : Poly = stack([a, b]).flat_map_notes({map})\n"
        ));
        onsets(&perform(&ws, "g"))
    };
    // E4 (outside the displaced item) becomes a flammed G4: a grace note 20 ms early.
    assert_eq!(
        part(
            "fn(n) => if n.pitch == 64 { seq([note(G4, 1beats).with(flam(20ms))]).shift(n.at) } else { n }"
        ),
        [(60.0, 510.0), (67.0, 480.0), (67.0, 500.0)]
    );
    // C4 (inside it) becomes a flammed G4, which is then displaced with the rest of `a`.
    assert_eq!(
        part(
            "fn(n) => if n.pitch == 60 { seq([note(G4, 1beats).with(flam(20ms))]).shift(n.at) } else { n }"
        ),
        [(64.0, 500.0), (67.0, 490.0), (67.0, 510.0)]
    );
    // A returned pattern without modifiers simply joins the scope of the note it replaces.
    assert_eq!(
        part("fn(n) => if n.pitch == 60 { seq([note(G4, 1beats)]).shift(n.at) } else { n }"),
        [(64.0, 500.0), (67.0, 510.0)]
    );
}
