//! Composer friction report "No continuous, phrase-long control of a mono instrument from
//! the score": a part carries control lanes (`lane(name, curve)`, `pattern.lane(name,
//! curve)`) that drive the parameter of that name on the devices of the track that plays
//! it. They run before the first note, across notes and through the gaps between them, and
//! move with the pattern like its notes.
#![allow(non_snake_case)]

use muz_perform::{GestureSchedule, lower_part_performed};
use muz_score::{CompiledWorkspace, compile_source_str};
use muz_types::{
    AutomationSegment, CANONICAL_PPQ, Diagnostic, GestureEvent, GestureKind, NodeId, ParamIdx,
};

const RATE: u32 = 48_000;
/// At 120 bpm a beat is half a second.
const BEAT_FRAMES: u64 = RATE as u64 / 2;

const HEAD: &str = "piece lanes
meter 4/4
tempo 120bpm
key C major
form a:2 b:2

patch reed(air: Ratio = 0.0, level: Ratio = 1.0, bend: Semitones = 0st) : Instrument {
  node tone = osc.saw(note.freq * exp2(bend / 12st))
  node breath = noise.white()
  node env = env.adsr(5ms, 10ms, 100%, 50ms)
  out stereo(tone * env * level + breath * air * env)
}

patch breath_layer(air: Ratio = 0.0) : Fx {
  node hiss = noise.white()
  out stereo(audio.in_l + hiss * air, audio.in_r + hiss * air)
}
";

fn compile(body: &str) -> CompiledWorkspace {
    let src = format!("{HEAD}{body}\n");
    compile_source_str("piece.mz", &src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn compile_err(body: &str) -> Vec<Diagnostic> {
    let src = format!("{HEAD}{body}\n");
    match compile_source_str("piece.mz", &src) {
        Ok(_) => panic!("expected an error for {body}"),
        Err(d) => d,
    }
}

fn device(ws: &CompiledWorkspace, path: &str) -> (NodeId, ParamIdx) {
    let dev = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| {
            let paths: Vec<_> = ws.topology.devices.iter().map(|d| &d.path).collect();
            panic!("no device `{path}` in {paths:?}")
        });
    (dev.node_id, ParamIdx(0))
}

/// The lane automation driving parameter `param` of the device with node `node`.
fn lanes_on<'a>(
    ws: &'a CompiledWorkspace,
    node: NodeId,
    param: &str,
) -> Vec<&'a AutomationSegment> {
    ws.topology
        .automations
        .iter()
        .filter(|a| a.target_node == node && a.node_path.ends_with(&format!(".{param}")))
        .collect()
}

fn points(seg: &AutomationSegment) -> Vec<(f64, f32)> {
    seg.waypoints
        .iter()
        .map(|w| (w.0.0 as f64 / CANONICAL_PPQ as f64, w.1))
        .collect()
}

/// Every event the instrument node receives, with its absolute frame.
fn events(ws: &CompiledWorkspace, node: NodeId) -> Vec<(u64, GestureKind)> {
    let mut schedule = GestureSchedule::new(&ws.topology.automations, &ws.topology.spine, RATE);
    for track in &ws.topology.tracks {
        if let (Some(part), Some(inst)) = (&track.part_id, track.instrument_node) {
            let performed = lower_part_performed(
                &ws.parts[part].score,
                Some(&ws.parts[part].performance),
                &ws.topology.spine,
            )
            .unwrap();
            schedule.add_part(inst, &performed);
        }
    }
    let mut out: Vec<GestureEvent> = Vec::new();
    schedule.events_for_block(node, 0, (BEAT_FRAMES * 20) as u32, &mut out);
    out.into_iter()
        .map(|e| (u64::from(e.sample_offset), e.kind))
        .collect()
}

#[test]
fn W_vm_a_lane_drives_the_instrument_before_across_and_between_notes() {
    // Air rises from beat 0, before the first note on beat 1, and keeps moving through
    // the rest between the two notes; the level dips between them without a new note.
    let ws = compile(
        "part v in a : Mono = score { | r:q c4:q r:q d4:q | r:w | }
  .lane(\"air\", curve([[0beats, 0.0], [1beats, 0.4], [2.5beats, 0.1], [4beats, 0.3]], \"linear\"))
  .lane(\"level\", curve([[1beats, 1.0], [2.5beats, 0.2], [3beats, 1.0]], \"smooth\"))
track t = v -> reed() -> master",
    );
    let (inst, _) = device(&ws, "t.instrument");
    let air = lanes_on(&ws, inst, "air");
    assert_eq!(air.len(), 1);
    assert_eq!(
        points(air[0]),
        [(0.0, 0.0), (1.0, 0.4), (2.5, 0.1), (4.0, 0.3)]
    );
    let level = lanes_on(&ws, inst, "level");
    assert_eq!(level.len(), 1);
    assert!(level[0].smooth);

    let evs = events(&ws, inst);
    let first_note = evs
        .iter()
        .find(|e| matches!(e.1, GestureKind::NoteOn { .. }))
        .unwrap()
        .0;
    assert_eq!(first_note, BEAT_FRAMES);
    let air_param = air[0].param;
    let air_moves: Vec<u64> =
        evs.iter()
            .filter(|e| match e.1 {
                GestureKind::ParamSet { param, .. }
                | GestureKind::ParamLinearRamp { param, .. } => param == air_param,
                _ => false,
            })
            .map(|e| e.0)
            .collect();
    // Starts before the first note and moves again inside the rest after it.
    assert_eq!(air_moves.first(), Some(&0));
    assert!(
        air_moves
            .iter()
            .any(|&f| f > 2 * BEAT_FRAMES && f < 3 * BEAT_FRAMES)
    );
    // Two notes, two attacks: the lanes add no notes.
    let ons = evs
        .iter()
        .filter(|e| matches!(e.1, GestureKind::NoteOn { .. }))
        .count();
    assert_eq!(ons, 2);
}

#[test]
fn W_vm_lanes_move_with_the_pattern_and_are_cut_at_the_place() {
    let ws = compile(
        "let phrase = score { | c4:h d4:h | }.lane(\"air\", curve([[0, 0.0], [2, 0.5], [6, 0.9]]))
part v : Mono = seq([rest(4beats), phrase, phrase.slice(1beats, 3beats)])
track t = v -> reed() -> master",
    );
    let (inst, _) = device(&ws, "t.instrument");
    let mut air: Vec<Vec<(f64, f32)>> =
        lanes_on(&ws, inst, "air").into_iter().map(points).collect();
    air.sort_by(|a, b| a[0].0.total_cmp(&b[0].0));
    assert_eq!(
        air,
        [
            // The whole phrase starts on beat 4; its lane runs on past the phrase's end
            // into the next one, until the next phrase's lane takes over on beat 8.
            vec![(4.0, 0.0), (6.0, 0.5), (8.0, 0.7)],
            // The slice keeps beats 1..3 of the lane, with its values at the cuts.
            vec![(8.0, 0.25), (9.0, 0.5), (10.0, 0.6)],
        ]
    );
}

#[test]
fn W_vm_a_lane_is_placed_in_each_section_the_part_covers() {
    // A part in `b` (bars 3..4, beats 8..16) placed from a pattern with a lane, and a block
    // part splicing a lane into its score.
    let ws = compile(
        "part v in b : Mono = score { | c4:w | d4:w | }.lane(\"air\", curve([[0, 0.2], [8, 0.6]]))
part w in a : Mono { score { | #{lane(\"air\", curve([[1, 0.1], [3, 0.7]], \"step\"))} e4:w | f4:w | } }
track t = v -> reed() -> master
track u = w -> reed() -> master",
    );
    let (v_inst, _) = device(&ws, "t.instrument");
    let (w_inst, _) = device(&ws, "u.instrument");
    let v_air = lanes_on(&ws, v_inst, "air");
    assert_eq!(points(v_air[0]), [(8.0, 0.2), (16.0, 0.6)]);
    let w_air = lanes_on(&ws, w_inst, "air");
    assert_eq!(points(w_air[0]), [(1.0, 0.1), (3.0, 0.7)]);
    // A step lane holds each value until the next breakpoint.
    assert!(w_air[0].waypoints.iter().all(|w| !w.2));
    // The block part's notes still start on beat 0: the lane takes no time.
    let notes = &ws.parts["w"].score.events;
    assert_eq!(notes.len(), 2);
}

#[test]
fn W_vm_a_lane_reaches_every_device_of_the_track_with_that_parameter() {
    // The breath layer is an insert that sounds without notes, so air before the first
    // note is heard; both it and the instrument read `air`.
    let ws = compile(
        "part v in a : Mono = score { | r:h c4:h | r:w | }.lane(\"air\", curve([[0, 0.3], [2, 0.0]]))
track t = v -> reed() -> [breath_layer()] -> master",
    );
    let (inst, _) = device(&ws, "t.instrument");
    assert_eq!(lanes_on(&ws, inst, "air").len(), 1);
    let fx = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "patch.breath_layer")
        .unwrap();
    let on_fx = lanes_on(&ws, fx.node_id, "air");
    assert_eq!(on_fx.len(), 1);
    assert_eq!(points(on_fx[0]), [(0.0, 0.3), (2.0, 0.0)]);
}

#[test]
fn W_vm_lane_values_are_read_in_the_parameter_unit() {
    // `bend` is a semitone parameter: `2st` and a plain `2` are the same, `200Hz` is not.
    let ws = compile(
        "part v in a : Mono = score { | c4:w | r:w | }.lane(\"bend\", curve([[0, 0st], [4, 2st]]))
track t = v -> reed() -> master",
    );
    let (inst, _) = device(&ws, "t.instrument");
    assert_eq!(
        points(lanes_on(&ws, inst, "bend")[0]),
        [(0.0, 0.0), (4.0, 2.0)]
    );
    let err = compile_err(
        "part v in a : Mono = score { | c4:w | r:w | }.lane(\"bend\", curve([[0, 0Hz], [4, 200Hz]]))
track t = v -> reed() -> master",
    );
    assert!(err.iter().any(|d| d.message.contains("bend")), "{err:#?}");
}

#[test]
fn W_vm_a_lane_that_drives_nothing_is_an_error_at_the_track() {
    let src_body = "part v in a : Mono = score { | c4:w | r:w | }.lane(\"breath\", curve([[0, 0.0], [4, 1.0]]))
track t = v -> reed() -> master";
    let err = compile_err(src_body);
    let d = err
        .iter()
        .find(|d| d.code == "E0556")
        .unwrap_or_else(|| panic!("{err:#?}"));
    assert!(
        d.message.contains("`breath`") && d.message.contains("air"),
        "{}",
        d.message
    );
    let src = format!("{HEAD}{src_body}\n");
    assert!(src[d.span.start as usize..d.span.end as usize].starts_with("track t"));
}

#[test]
fn W_vm_a_lane_and_an_automation_of_one_parameter_conflict() {
    let err = compile_err(
        "part v in a : Mono = score { | c4:w | r:w | }.lane(\"air\", curve([[0, 0.0], [4, 1.0]]))
track t = v -> reed() -> master
automate t.reed.air = curve([[2beats, 0.5], [6beats, 0.0]])",
    );
    assert!(err.iter().any(|d| d.code == "E0557"), "{err:#?}");
    // Two lanes of one name that start together conflict too.
    let err = compile_err(
        "part v in a : Mono = stack([score { | c4:w | r:w | }, lane(\"air\", curve([[0, 0.0], [4, 1.0]])), lane(\"air\", curve([[0, 0.5], [2, 0.0]]))])
track t = v -> reed() -> master",
    );
    assert!(err.iter().any(|d| d.code == "E0557"), "{err:#?}");
}

#[test]
fn W_vm_lane_arguments_are_checked() {
    for (lane, code) in [
        ("lane(\"air\", curve([]))", "E0339"),
        ("lane(\"air\", curve([[2, 0.0], [1, 1.0]]))", "E0354"),
        ("lane(\"air\", [[0, 0.0]])", "E0327"),
        ("lane(\"two words\", curve([[0, 0.0]]))", "E0327"),
    ] {
        let err = compile_err(&format!(
            "part v in a : Mono = stack([score {{ | c4:w | r:w | }}, {lane}])
track t = v -> reed() -> master"
        ));
        assert!(err.iter().any(|d| d.code == code), "{lane}: {err:#?}");
    }
}
