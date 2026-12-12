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
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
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

/// `(pitch, pitch of the tone it continues)` of every tone, by onset then pitch.
fn joins(part: &PerformedPart) -> Vec<(f64, Option<f64>)> {
    let pitch_of = |id| {
        part.tones
            .iter()
            .find(|t| t.tone_id == id)
            .map(|t| t.pitch_midi)
    };
    let mut tones: Vec<_> = part.tones.iter().collect();
    tones.sort_by(|a, b| {
        a.onset
            .0
            .total_cmp(&b.onset.0)
            .then(a.pitch_midi.total_cmp(&b.pitch_midi))
    });
    tones
        .iter()
        .map(|t| (t.pitch_midi, t.tie_from.and_then(|f| pitch_of(f.prev_tone))))
        .collect()
}

fn slurred(notes: &str) -> PerformedPart {
    let ws = compile(&format!(
        "{HEAD}part v in a : Poly = from_notes([{notes}], 4beats)\ntrack t = v -> synth.studio() -> master\n"
    ));
    perform(&ws, "v")
}

/// A slurred note that overlaps a long note takes over that note's voice and cuts it off.
/// A second slurred note later in the long note used to join it again, although its voice
/// had already ended with the first slur; it now joins only a voice that still sounds.
#[test]
fn W_vm_a_slur_joins_only_a_voice_no_other_slur_took_over() {
    // C4 is taken over by D4 on beat 1, which ends on beat 1.5: nothing sounds on beat 2,
    // so E4 attacks.
    assert_eq!(
        joins(&slurred(
            "{at: 0beats, dur: 3beats, pitch: C4}, {at: 1beats, dur: 0.5beats, pitch: D4, slur: true}, {at: 2beats, dur: 1.5beats, pitch: E4, slur: true}"
        )),
        [(60.0, None), (62.0, Some(60.0)), (64.0, None)]
    );
    // D4 still sounds on beat 2, so E4 continues D4's voice.
    assert_eq!(
        joins(&slurred(
            "{at: 0beats, dur: 3beats, pitch: C4}, {at: 1beats, dur: 1.5beats, pitch: D4, slur: true}, {at: 2beats, dur: 1.5beats, pitch: E4, slur: true}"
        )),
        [(60.0, None), (62.0, Some(60.0)), (64.0, Some(62.0))]
    );
}

/// A slurred note that follows a rest joins nothing, even when another note of the part
/// (a held pad, the other hand of a keyboard part) is sounding: it used to take over that
/// note's voice and cut it off.
#[test]
fn W_vm_a_slur_after_a_rest_never_cuts_off_another_held_note() {
    let part = |pattern: &str| {
        let ws = compile(&format!(
            "{HEAD}part v in a : Poly = {pattern}\ntrack t = v -> synth.studio() -> master\n"
        ));
        perform(&ws, "v")
    };
    // A slur over a rest in the melody, over a whole-note pad that starts with it.
    let p = part("stack([note(C3, 4beats), score { | e4:q( r:q d4:q) r:q | }])");
    assert_eq!(
        joins(&p),
        [(48.0, None), (64.0, None), (62.0, None)],
        "{:?}",
        p.tones
    );
    // The same with records: the slurred D4 follows a gap after E4.
    assert_eq!(
        joins(&slurred(
            "{at: 0beats, dur: 4beats, pitch: C3}, {at: 0beats, dur: 1beats, pitch: E4}, {at: 2beats, dur: 1beats, pitch: D4, slur: true}"
        )),
        [(48.0, None), (64.0, None), (62.0, None)]
    );
    // An overlapping slurred note joins the melody note it overlaps, not the pad that
    // started with it: of the two, the one that ends soonest.
    assert_eq!(
        joins(&slurred(
            "{at: 0beats, dur: 4beats, pitch: C3}, {at: 0beats, dur: 1.25beats, pitch: E4}, {at: 1beats, dur: 1beats, pitch: D4, slur: true}"
        )),
        [(48.0, None), (64.0, None), (62.0, Some(64.0))]
    );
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
