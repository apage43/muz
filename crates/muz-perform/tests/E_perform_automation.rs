//! Automation shapes, automation and transport through the export tail, and the state
//! chased on a seek.
#![allow(non_snake_case)]

use muz_perform::{
    GestureSchedule, PerformedPart, PerformedTone, TempoMap, frame_to_transport_slice,
    lower_part_performed, seconds_to_tick,
};
use muz_score::{CompiledWorkspace, ExpressCurve, TonePerformanceMeta, compile_source_str};
use muz_types::{
    AutomationSegment, CANONICAL_PPQ, DefId, FormSpine, GestureEvent, GestureKind, Meter, NodeId,
    ParamIdx, ScoreTick, Seconds, SectionSpine, TempoCurve, TickSpan, TieFrom, TransportSlice,
};
use std::collections::BTreeMap;

const BEAT: i64 = CANONICAL_PPQ;
const RATE: u32 = 1000;

/// Two 4/4 bars at 120 bpm: the form ends at beat 8, 4 s in.
const HEAD: &str = "piece auto\nmeter 4/4\ntempo 120bpm\nform a:2\npart lead in a : Poly {\n  score { | c4:w | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\n";

fn compile(automate: &str) -> CompiledWorkspace {
    compile_source_str("auto.mz", &format!("{HEAD}{automate}\n"))
        .unwrap_or_else(|d| panic!("{d:#?}"))
}

/// The schedule of the piece's single automation lane, with its node and events.
fn lane(automate: &str) -> (GestureSchedule, NodeId, Vec<GestureEvent>) {
    let ws = compile(automate);
    let topo = &ws.topology;
    assert_eq!(topo.automations.len(), 1);
    let node = topo.automations[0].target_node;
    let schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    let mut events = Vec::new();
    schedule.events_for_block(node, 0, 60 * RATE, &mut events);
    (schedule, node, events)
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

fn ramps(events: &[GestureEvent]) -> Vec<(u32, f32, u32)> {
    events
        .iter()
        .filter_map(|e| match e.kind {
            GestureKind::ParamLinearRamp {
                target,
                duration_frames,
                ..
            } => Some((e.sample_offset, target, duration_frames)),
            _ => None,
        })
        .collect()
}

fn sets(events: &[GestureEvent]) -> Vec<(u32, f32)> {
    events
        .iter()
        .filter_map(|e| match e.kind {
            GestureKind::ParamSet { value, .. } => Some((e.sample_offset, value)),
            _ => None,
        })
        .collect()
}

#[test]
fn linear_is_a_straight_ramp_across_the_span() {
    for shape in ["linear", ""] {
        let (schedule, node, events) = lane(&format!(
            "automate t.instrument.cutoff_hz in a [bars 1..3]: 200Hz -> 1000Hz {shape}"
        ));
        assert_eq!(ramps(&events), [(0, 1000.0, 4000)], "`{shape}`");
        for (frame, value) in [(1000, 400.0), (2000, 600.0), (3000, 800.0)] {
            assert!((chased(&schedule, node, frame) - value).abs() < 1e-3);
        }
    }
}

#[test]
fn smooth_eases_in_and_out() {
    let (schedule, node, events) =
        lane("automate t.instrument.cutoff_hz in a [bars 1..3]: 200Hz -> 1000Hz smooth");
    assert!(ramps(&events).len() >= 8);
    // smoothstep(1/4) = 0.15625, smoothstep(1/2) = 0.5, smoothstep(3/4) = 0.84375
    for (frame, eased) in [(1000, 0.15625), (2000, 0.5), (3000, 0.84375)] {
        let value = 200.0 + 800.0 * eased;
        assert!((chased(&schedule, node, frame) - value).abs() < 2.0);
    }
}

#[test]
fn step_holds_the_first_value_and_jumps_at_the_end() {
    let (schedule, node, events) =
        lane("automate t.instrument.cutoff_hz in a [bars 1..3]: 200Hz -> 1000Hz step");
    assert!(ramps(&events).is_empty());
    assert_eq!(sets(&events), [(0, 200.0), (4000, 1000.0)]);
    assert_eq!(chased(&schedule, node, 3999), 200.0);
    assert_eq!(chased(&schedule, node, 4001), 1000.0);
}

#[test]
fn a_two_point_segment_without_breakpoints_ramps() {
    let spine = compile("").topology.spine.clone();
    let segment = |smooth| AutomationSegment {
        target_node: NodeId(9),
        node_path: "t.x".into(),
        param: ParamIdx(0),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(8 * BEAT),
        },
        from_value: 0.0,
        to_value: 1.0,
        smooth,
        waypoints: Vec::new(),
    };
    let straight = GestureSchedule::new(&[segment(false)], &spine, RATE);
    assert!((chased(&straight, NodeId(9), 1000) - 0.25).abs() < 1e-6);
    let eased = GestureSchedule::new(&[segment(true)], &spine, RATE);
    assert!((chased(&eased, NodeId(9), 1000) - 0.15625).abs() < 0.01);
    assert!(segment(false).ramps());
}

#[test]
fn automation_keeps_moving_through_the_export_tail() {
    // The last breakpoint is 4 beats (2 s) past the end of the form.
    let (schedule, node, events) = lane(
        "automate t.instrument.cutoff_hz = curve([[0beats, 1000Hz], [8beats, 1000Hz], [12beats, 200Hz]])",
    );
    assert_eq!(
        ramps(&events).last(),
        Some(&(4000, 200.0, 2000)),
        "a fade across the tail"
    );
    assert_eq!(sets(&events).last(), Some(&(6000, 200.0)));
    assert!((chased(&schedule, node, 5000) - 600.0).abs() < 1e-3);
    assert_eq!(schedule.last_event_frame(), Some(6000));
}

#[test]
fn transport_position_keeps_moving_through_the_export_tail() {
    let spine = compile("").topology.spine.clone();
    let ten_beats = ScoreTick(10 * BEAT);
    assert_eq!(
        TempoMap::new(&spine).seconds_to_tick(Seconds(5.0)),
        ten_beats
    );
    assert_eq!(seconds_to_tick(&spine, Seconds(5.0)), ten_beats);
    assert_eq!(spine.ticks_to_seconds(ScoreTick(12 * BEAT)), Seconds(6.0));
    // Inside the form nothing changes.
    assert_eq!(spine.ticks_to_seconds(ScoreTick(6 * BEAT)), Seconds(3.0));
    let slice = frame_to_transport_slice(&spine, RATE, 4500, 500);
    assert_eq!(
        (slice.start_tick, slice.end_tick),
        (ScoreTick(9 * BEAT), ten_beats)
    );

    // The tail carries on at the tempo the form ends with.
    let slowing = FormSpine {
        sections: vec![SectionSpine {
            id: "s".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(4 * BEAT),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::LinearRamp {
                start_bpm: 120.0,
                end_bpm: 60.0,
            },
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        }],
        ..Default::default()
    };
    let end_s = slowing.ticks_to_seconds(ScoreTick(4 * BEAT)).0;
    let one_beat_on = ScoreTick(5 * BEAT);
    assert_eq!(slowing.ticks_to_seconds(one_beat_on), Seconds(end_s + 1.0));
    assert_eq!(
        TempoMap::new(&slowing).seconds_to_tick(Seconds(end_s + 1.0)),
        one_beat_on
    );
}

fn tone(id: u64, onset: f64, release: f64, pitch: f64) -> PerformedTone {
    PerformedTone {
        tone_id: DefId(id),
        voicing_id: DefId(100 + id),
        tick_span: TickSpan::default(),
        onset: Seconds(onset),
        release: Seconds(release),
        pitch_midi: pitch,
        velocity: 0.75,
        tie_from: None,
        phones: Vec::new(),
        lyric: String::new(),
    }
}

/// A part with a long note, a shorter one over it, a slurred pair later on, a latched
/// keyswitch, a mod wheel move, a sustain pedal that is later lifted, and a pitch bend.
fn chase_part() -> PerformedPart {
    let mut tied = tone(4, 3.5, 4.0, 67.0);
    tied.tie_from = Some(TieFrom {
        prev_tone: DefId(3),
        glide: Seconds(0.03),
    });
    let mut tone_meta = BTreeMap::new();
    tone_meta.insert(
        DefId(1),
        TonePerformanceMeta {
            express: [("pressure".to_owned(), ExpressCurve::Scalar(0.5))].into(),
            ..Default::default()
        },
    );
    PerformedPart {
        tones: vec![
            tone(1, 0.0, 2.0, 60.0),
            tone(2, 0.5, 1.0, 64.0),
            tone(3, 3.0, 3.5, 65.0),
            tied,
        ],
        allocations: vec![(0, false), (1, false), (2, false), (2, true)],
        tone_meta,
        extra_gestures: vec![
            (Seconds(0.0), GestureKind::Keyswitch { key: 24 }),
            (
                Seconds(0.1),
                GestureKind::ControlChange { cc: 64, value: 1.0 },
            ),
            (
                Seconds(0.2),
                GestureKind::ControlChange { cc: 1, value: 0.7 },
            ),
            (Seconds(0.3), GestureKind::PitchBend { semitones: -2.0 }),
            (
                Seconds(2.5),
                GestureKind::ControlChange { cc: 64, value: 0.0 },
            ),
        ],
        ..Default::default()
    }
}

fn note_on(slot: u16, id: u64, pitch: f64) -> GestureKind {
    GestureKind::NoteOn {
        voice_slot: slot,
        voicing_id: DefId(100 + id),
        tone_id: DefId(id),
        pitch_midi: pitch,
        velocity: 0.75,
    }
}

#[test]
fn a_seek_chases_held_notes_controllers_bend_keyswitch_and_expression() {
    let spine = compile("").topology.spine.clone();
    let node = NodeId(3);
    let fade = AutomationSegment {
        target_node: node,
        node_path: "t.x".into(),
        param: ParamIdx(5),
        span: TickSpan {
            start: ScoreTick(0),
            end: ScoreTick(8 * BEAT),
        },
        from_value: 0.0,
        to_value: 4.0,
        smooth: false,
        waypoints: Vec::new(),
    };
    let mut schedule = GestureSchedule::new(&[fade], &spine, RATE);
    schedule.add_part(node, &chase_part());
    let kinds = |frame| -> Vec<GestureKind> {
        let state = schedule.initial_state_at(node, frame);
        assert!(state.iter().all(|e| e.sample_offset == 0));
        state.into_iter().map(|e| e.kind).collect()
    };

    assert!(kinds(0).is_empty(), "nothing precedes the start");

    // 0.75 s: both notes are held, the pedal is down and the fade is under way.
    assert_eq!(
        kinds(750),
        vec![
            GestureKind::Keyswitch { key: 24 },
            GestureKind::ControlChange { cc: 1, value: 0.7 },
            GestureKind::ControlChange { cc: 64, value: 1.0 },
            GestureKind::PitchBend { semitones: -2.0 },
            GestureKind::ParamSet {
                param: ParamIdx(5),
                value: 0.75
            },
            GestureKind::ParamLinearRamp {
                param: ParamIdx(5),
                target: 4.0,
                duration_frames: 3250
            },
            note_on(0, 1, 60.0),
            note_on(1, 2, 64.0),
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(7),
                value: 0.5
            },
        ]
    );

    // 1.5 s: the shorter note has ended.
    let at_1500 = kinds(1500);
    assert!(at_1500.contains(&note_on(0, 1, 60.0)));
    assert!(!at_1500.iter().any(|k| *k == note_on(1, 2, 64.0)));

    // 2.7 s: no note sounds and the pedal has been lifted; the keyswitch stays latched.
    let at_2700 = kinds(2700);
    assert!(
        !at_2700
            .iter()
            .any(|k| matches!(k, GestureKind::NoteOn { .. }))
    );
    assert!(at_2700.contains(&GestureKind::ControlChange { cc: 64, value: 0.0 }));
    assert!(at_2700.contains(&GestureKind::Keyswitch { key: 24 }));
    assert!(
        !at_2700
            .iter()
            .any(|k| matches!(k, GestureKind::VoiceExpression { .. }))
    );

    // 3.7 s: the slurred second note sounds on the first one's slot at its own pitch.
    let at_3700 = kinds(3700);
    let notes: Vec<_> = at_3700
        .iter()
        .filter(|k| matches!(k, GestureKind::NoteOn { .. }))
        .collect();
    assert_eq!(notes, [&note_on(2, 4, 67.0)]);
}

#[test]
fn the_chase_fits_the_reserved_block_capacity_and_reaches_a_render_from_mid_piece() {
    let spine = compile("").topology.spine.clone();
    let node = NodeId(3);
    let mut schedule = GestureSchedule::new(&[], &spine, RATE);
    schedule.add_part(node, &chase_part());

    let mut block = Vec::with_capacity(schedule.block_capacity(node, 256));
    let reserved = block.capacity();
    for start in (0..4096).step_by(256) {
        block.clear();
        schedule.append_initial_state(node, start, &mut block);
        schedule.events_for_block(node, start, 256, &mut block);
        assert_eq!(block.capacity(), reserved, "no growth at frame {start}");
    }

    // A render that starts inside the long note begins with that note sounding.
    let mut read = schedule.render_events();
    let mut first = Vec::new();
    let slice = |start_frame| TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(0),
        start_frame,
        frames: 256,
    };
    read(node, slice(1500), &mut first);
    assert!(first.iter().any(|e| e.kind == note_on(0, 1, 60.0)));
    // Later blocks of the same render are not chased again.
    let mut second = Vec::new();
    read(node, slice(1756), &mut second);
    assert!(
        !second
            .iter()
            .any(|e| matches!(e.kind, GestureKind::NoteOn { .. }))
    );
}

#[test]
fn chase_interpolates_lanes_and_preserves_held_tone_identity() {
    use muz_types::{
        BowDirection, StringConstraint, StringLaneTarget, StringStroke, StringTechnique,
        devices::param::synth_string_instrument as sp,
    };
    let spine = compile("").topology.spine.clone();
    let node = NodeId(4);
    let mut schedule = GestureSchedule::new(&[], &spine, RATE);

    let bowed_tech = StringTechnique {
        stroke: Some(StringStroke::Detache),
        bow_dir: BowDirection::Down,
        bow_span_id: 1,
        string_constraint: StringConstraint::Required(1),
        ..Default::default()
    };
    let companion = StringTechnique {
        stroke: Some(StringStroke::Legato),
        string_constraint: StringConstraint::Required(2),
        ..bowed_tech
    };
    let pizz_tech = StringTechnique {
        stroke: Some(StringStroke::LeftHandPizzicato),
        bow_dir: BowDirection::Auto,
        bow_span_id: 0,
        string_constraint: StringConstraint::Required(1),
        ..Default::default()
    };
    let part = PerformedPart {
        tones: vec![
            tone(1, 0.0, 1.0, 62.0),
            tone(2, 0.0, 2.0, 69.0),
            tone(3, 1.0, 2.0, 62.0),
        ],
        allocations: vec![(0, false), (1, false), (0, false)],
        extra_gestures: vec![
            (
                Seconds(0.0),
                GestureKind::StringTechniqueSet {
                    tone_id: DefId(2),
                    technique: companion,
                },
            ),
            (
                Seconds(0.0),
                GestureKind::StringTechniqueSet {
                    tone_id: DefId(1),
                    technique: bowed_tech,
                },
            ),
            (
                Seconds(1.0),
                GestureKind::StringTechniqueSet {
                    tone_id: DefId(3),
                    technique: pizz_tech,
                },
            ),
            (
                Seconds(0.25),
                GestureKind::StringBowTurn {
                    tone_id: DefId(1),
                    direction: BowDirection::Up,
                },
            ),
            (
                Seconds(0.0),
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(DefId(1)),
                    param: ParamIdx(sp::VIBRATO_DEPTH as u16),
                    value: 0.0,
                    duration_frames: 0,
                },
            ),
            (
                Seconds(0.25),
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(DefId(1)),
                    param: ParamIdx(sp::VIBRATO_DEPTH as u16),
                    value: 40.0,
                    duration_frames: 500,
                },
            ),
            (
                Seconds(1.1),
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(DefId(1)),
                    param: ParamIdx(sp::VIBRATO_DEPTH as u16),
                    value: 55.0,
                    duration_frames: 250,
                },
            ),
            (
                Seconds(1.15),
                GestureKind::StringBowTurn {
                    tone_id: DefId(1),
                    direction: BowDirection::Down,
                },
            ),
            // First StringLaneRamp on DYNAMIC (catalogue default 0.62 -> 1.0 over 1000 frames)
            (
                Seconds(0.0),
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::AllPlayers,
                    param: ParamIdx(sp::DYNAMIC as u16),
                    value: 1.0,
                    duration_frames: 1000,
                },
            ),
            // First VoiceExpressionRamp on volume (default 1.0 -> 0.0 over 1000 frames)
            (
                Seconds(0.0),
                GestureKind::VoiceExpressionRamp {
                    voice_slot: 0,
                    param: ParamIdx(0),
                    target: 0.0,
                    duration_frames: 1000,
                },
            ),
        ],
        string_target: Some(muz_perform::StringPlanTarget::default()),
        ..Default::default()
    };
    schedule.add_part(node, &part);

    let mut at_500 = Vec::with_capacity(schedule.block_capacity(node, 32));
    let capacity = at_500.capacity();
    schedule.append_initial_state(node, 500, &mut at_500);
    schedule.events_for_block(node, 500, 32, &mut at_500);
    assert_eq!(at_500.capacity(), capacity);
    let techs = |events: &[GestureEvent]| {
        events
            .iter()
            .filter_map(|e| match e.kind {
                GestureKind::StringTechniqueSet { tone_id, technique } => {
                    Some((tone_id, technique))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>()
    };
    let turned = StringTechnique {
        bow_dir: BowDirection::Up,
        ..bowed_tech
    };
    let turned_companion = StringTechnique {
        bow_dir: BowDirection::Up,
        ..companion
    };
    assert_eq!(
        techs(&at_500),
        BTreeMap::from([(DefId(1), turned), (DefId(2), turned_companion)])
    );
    let note_lanes = |events: &[GestureEvent]| {
        events
            .iter()
            .filter_map(|e| match e.kind {
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::Tone(id),
                    value,
                    duration_frames,
                    ..
                } => Some((id, value, duration_frames)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        note_lanes(&at_500),
        [(DefId(1), 20.0, 0), (DefId(1), 40.0, 250)]
    );
    let first_note = at_500
        .iter()
        .position(|e| matches!(e.kind, GestureKind::NoteOn { .. }))
        .unwrap();
    assert_eq!(note_lanes(&at_500[..first_note]), note_lanes(&at_500));
    assert!(at_500.iter().any(|e| e.kind == note_on(0, 1, 62.0)));
    assert!(at_500.iter().any(|e| e.kind == note_on(1, 2, 69.0)));

    let reused = schedule.initial_state_at(node, 1250);
    assert_eq!(
        techs(&reused),
        BTreeMap::from([(DefId(2), turned_companion), (DefId(3), pizz_tech)])
    );
    assert!(reused.iter().any(|e| e.kind == note_on(0, 3, 62.0)));
    assert!(note_lanes(&reused).is_empty());

    // Halfway through the first DYNAMIC ramp: 0.62 + 0.5 * (1.0 - 0.62) = 0.81 (NOT 1.0!)
    let dyn_now = at_500
        .iter()
        .find_map(|e| match e.kind {
            GestureKind::StringLaneRamp {
                param,
                value,
                duration_frames: 0,
                ..
            } if param == ParamIdx(sp::DYNAMIC as u16) => Some(value),
            _ => None,
        })
        .expect("dynamic chase point");
    assert!(
        (dyn_now - 0.81).abs() < 1e-4,
        "expected 0.81, got {dyn_now}"
    );

    // Halfway through the first volume ramp: 1.0 + 0.5 * (0.0 - 1.0) = 0.5 (NOT 0.0!)
    let vol_now = at_500
        .iter()
        .find_map(|e| match e.kind {
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(0),
                value,
            } => Some(value),
            _ => None,
        })
        .expect("volume chase point");
    assert!((vol_now - 0.5).abs() < 1e-4, "expected 0.5, got {vol_now}");
}

#[test]
fn tuning_curve_reaches_target_on_point_and_ramp_instruments() {
    use muz_perform::{StringPlanTarget, lower_part_performed_for, lower_performed_to_gestures};

    let ws = compile_source_str(
        "bend.mz",
        r#"piece bend
meter 4/4
tempo 120bpm
form a:1
part lead : Poly = note(E4, 2beats).express({ tuning: [[0, -2], [0.5, 0], [1, 0]] })
track t = lead -> synth.studio() -> master
"#,
    )
    .unwrap();
    let topo = &ws.topology;
    let score = &ws.parts["lead"].score;
    for target in [None, Some(StringPlanTarget::default())] {
        let part = lower_part_performed_for(
            score,
            ws.parts.get("lead").map(|p| &p.performance),
            &topo.spine,
            target,
        )
        .unwrap();
        let events = lower_performed_to_gestures(&part, &[], None, &topo.spine, RATE, 0, RATE + 1);
        let tone = &part.tones[0];
        let midpoint = ((tone.release.0 - tone.onset.0) * 0.5 * f64::from(RATE)).round() as u32;
        if target.is_some() {
            let tuning: Vec<_> = events
                .iter()
                .filter_map(|event| match event.kind {
                    GestureKind::StringLaneRamp {
                        target: muz_types::StringLaneTarget::ToneExpression(id),
                        param: ParamIdx(3),
                        value,
                        duration_frames,
                    } if id == tone.tone_id => Some((event.sample_offset, value, duration_frames)),
                    _ => None,
                })
                .collect();
            assert_eq!(tuning[..2], [(0, -2.0, 0), (0, 0.0, midpoint)]);
            let attack = events
                .iter()
                .position(|e| matches!(e.kind, GestureKind::NoteOn { .. }))
                .unwrap();
            assert!(
                events[..attack]
                    .iter()
                    .filter(|e| matches!(
                        e.kind,
                        GestureKind::StringLaneRamp {
                            target: muz_types::StringLaneTarget::ToneExpression(_),
                            ..
                        }
                    ))
                    .count()
                    >= 2
            );
        } else {
            let points: Vec<_> = events
                .iter()
                .filter_map(|e| match e.kind {
                    GestureKind::VoiceExpression {
                        param: ParamIdx(3),
                        value,
                        ..
                    } => Some((e.sample_offset, value)),
                    _ => None,
                })
                .collect();
            assert_eq!(points.first(), Some(&(0, -2.0)));
            assert!(
                points
                    .iter()
                    .any(|&(f, v)| f > 0 && f < midpoint && v > -2.0 && v < 0.0)
            );
            assert!(points.iter().any(|&(f, v)| f >= midpoint && v == 0.0));
        }
    }
}

#[test]
fn repeated_placements_keep_distinct_tone_and_voicing_ids_through_string_lowering() {
    let src = HEAD.replace("form a:2", "form a:2 a:2");
    let ws = compile_source_str("auto.mz", &src).unwrap();
    let part = muz_perform::lower_part_performed_for(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
        Some(muz_perform::StringPlanTarget::default()),
    )
    .unwrap();
    let authored: Vec<_> = ws.parts["lead"]
        .score
        .events
        .iter()
        .flat_map(|ev| {
            let muz_score::ScoreEvent::Voicing {
                voicing_id, tones, ..
            } = ev;
            tones.iter().map(|tone| (*voicing_id, tone.id))
        })
        .collect();
    assert_eq!(authored.len(), 4);
    assert_ne!(authored[0], authored[2]);
    assert_ne!(authored[1], authored[3]);
    let mut schedule = GestureSchedule::new(&[], &ws.topology.spine, RATE);
    let node = NodeId(7);
    schedule.add_part(node, &part);
    let at_4500 = schedule.initial_state_at(node, 4500);
    assert!(at_4500.iter().any(|event| matches!(
        event.kind,
        GestureKind::NoteOn { voicing_id, tone_id, .. } if (voicing_id, tone_id) == authored[2]
    )));
    assert!(at_4500.iter().any(|event| matches!(
        event.kind, GestureKind::StringTechniqueSet { tone_id, .. } if tone_id == authored[2].1
    )));
}

#[test]
fn seek_does_not_resurrect_a_stale_glide_on_an_empty_or_reused_slot() {
    let spine = compile("").topology.spine.clone();
    let node = NodeId(22);
    let glide = |predecessor_tone_id, tone_id, pitch| GestureKind::NoteGlide {
        voice_slot: 0,
        voicing_id: DefId(100 + tone_id),
        tone_id: DefId(tone_id),
        predecessor_tone_id: DefId(predecessor_tone_id),
        target_pitch_midi: pitch,
        glide_frames: 10,
        velocity: 0.75,
    };
    let mut schedule = GestureSchedule::new(&[], &spine, RATE);
    schedule.add_part(
        node,
        &PerformedPart {
            tones: vec![tone(1, 0.0, 0.25, 60.0), tone(2, 0.5, 1.5, 64.0)],
            allocations: vec![(0, false), (0, false)],
            extra_gestures: vec![
                (Seconds(0.3), glide(1, 3, 69.0)),
                (Seconds(0.8), glide(1, 4, 71.0)),
                (Seconds(1.0), glide(2, 5, 65.0)),
            ],
            ..Default::default()
        },
    );
    let held = |at| {
        schedule
            .initial_state_at(node, at)
            .into_iter()
            .filter_map(|e| match e.kind {
                kind @ GestureKind::NoteOn { .. } => Some(kind),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(held(400).is_empty());
    assert_eq!(held(900), [note_on(0, 2, 64.0)]);
    let mut at_glide = schedule.initial_state_at(node, 1000);
    schedule.events_for_block(node, 1000, 1, &mut at_glide);
    assert_eq!(
        at_glide.iter().map(|e| e.kind).collect::<Vec<_>>(),
        [note_on(0, 2, 64.0), glide(2, 5, 65.0)],
    );
    assert_eq!(held(1001), [note_on(0, 5, 65.0)]);
}

/// A destination that interpolates is sent the written breakpoints, however
/// long the note is; a seek into the curve starts on it.
#[test]
fn a_long_notes_curve_reaches_an_interpolating_destination_whole() {
    let ws = compile_source_str(
        "long_curve.mz",
        r#"piece long_curve
meter 4/4
tempo 120bpm
form a:8
part lead : Mono = seq([note(C4, 32beats).express({ tuning: [[0, 0], [1, 12]] })])
track t = lead -> synth.studio() -> master
"#,
    )
    .unwrap();
    let part = lower_part_performed(
        &ws.parts["lead"].score,
        Some(&ws.parts["lead"].performance),
        &ws.topology.spine,
    )
    .unwrap();
    let node = NodeId(9);
    let mut schedule = GestureSchedule::new(&[], &ws.topology.spine, RATE);
    schedule.add_part_with_ramps(node, &part, &[3]);
    let mut events = Vec::new();
    schedule.events_for_block(node, 0, 20 * RATE, &mut events);
    let length = (part.tones[0].release.0 * f64::from(RATE)).round() as u32;
    let param = ParamIdx(3);
    let expression = |value| GestureKind::VoiceExpression {
        voice_slot: 0,
        param,
        value,
    };
    let ramp = |duration_frames| GestureKind::VoiceExpressionRamp {
        voice_slot: 0,
        param,
        target: 12.0,
        duration_frames,
    };
    assert_eq!(events.len(), 4, "note-on, start, ramp, note-off");
    assert_eq!(events[1].kind, expression(0.0));
    assert_eq!(events[2].kind, ramp(length));

    let middle = schedule.initial_state_at(node, u64::from(length / 2));
    assert_eq!(middle[1].kind, expression(6.0));
    assert_eq!(middle[2].kind, ramp(length - length / 2));
}

#[test]
fn a_seek_into_a_slur_can_resume_its_glide() {
    let node = NodeId(4);
    let slurred = |id, onset, release, pitch, glide| {
        let mut tone = tone(id, onset, release, pitch);
        tone.tie_from = Some(TieFrom {
            prev_tone: DefId(id - 1),
            glide: Seconds(glide),
        });
        tone
    };
    let part = PerformedPart {
        tones: vec![
            tone(1, 0.0, 1.0, 60.0),
            slurred(2, 1.0, 2.0, 72.0, 2.0),
            slurred(3, 2.0, 5.0, 60.0, 1.0),
        ],
        allocations: vec![(0, false), (0, true), (0, true)],
        ..PerformedPart::default()
    };
    let mut schedule = GestureSchedule::new(&[], &compile("").topology.spine, RATE);
    schedule.add_part(node, &part);
    let held = |schedule: &GestureSchedule, frame| -> Vec<(f64, u32)> {
        schedule
            .initial_state_at(node, frame)
            .iter()
            .map(|e| match e.kind {
                GestureKind::NoteOn { pitch_midi, .. } => (pitch_midi, 0),
                GestureKind::NoteGlide {
                    target_pitch_midi,
                    glide_frames,
                    ..
                } => (target_pitch_midi, glide_frames),
                kind => panic!("{kind:?}"),
            })
            .collect()
    };
    let rate = u64::from(RATE);
    assert_eq!(held(&schedule, rate * 3 / 2), [(72.0, 0)]);
    let before = schedule.block_capacity(node, 256);
    schedule.resume_glides(node);
    assert_eq!(schedule.block_capacity(node, 256), before + 1);
    assert_eq!(
        held(&schedule, rate * 3 / 2),
        [(63.0, 0), (72.0, RATE * 3 / 2)]
    );
    // The third tone took over half way up.
    assert_eq!(held(&schedule, rate * 5 / 2), [(63.0, 0), (60.0, RATE / 2)]);
    assert_eq!(held(&schedule, rate * 4), [(60.0, 0)]);
}
