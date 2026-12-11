//! What `Muz2.clap` makes of controllers, pitch wheel, aftertouch and note
//! expressions: MIDI decoding, the gestures they become, the renderer's
//! same-frame order and voice allocation.

use super::{device, synth};
use crate::{midi, *};
use muz_interchange::DeviceState;
use muz_types::*;

fn plugin(instance: &DeviceInstanceSpec) -> Muz2ClapInstance {
    let chunk = DeviceState::from_instance(instance).to_chunk().unwrap();
    let mut plugin = Muz2ClapInstance::new(Muz2PluginKind::Instrument, 48_000).unwrap();
    plugin.load_state(&chunk).unwrap();
    plugin
}

fn key(key: i16) -> NoteAddress {
    NoteAddress {
        note_id: -1,
        port: 0,
        channel: 0,
        key,
    }
}

fn on(key_: i16) -> Muz2EventKind {
    Muz2EventKind::NoteOn {
        note: key(key_),
        velocity: 0.5,
    }
}

fn off(key_: i16) -> Muz2EventKind {
    Muz2EventKind::NoteOff {
        note: key(key_),
        velocity: 0.,
    }
}

fn expression(expression: Muz2Expression, value: f64) -> Muz2EventKind {
    Muz2EventKind::NoteExpression {
        note: key(60),
        expression,
        value,
    }
}

fn cc(cc: u8, steps: u8) -> Muz2EventKind {
    Muz2EventKind::ControlChange {
        cc,
        value: f64::from(steps) / 127.,
    }
}

/// The gestures `events` (at frame 0 unless given) queue for one block.
fn queue(plugin: &mut Muz2ClapInstance, events: &[(u32, Muz2EventKind)]) -> Vec<GestureEvent> {
    for &(offset, kind) in events {
        plugin.push_event(Muz2Event { offset, kind }, 1024);
    }
    let queued = plugin.queued().to_vec();
    let mut out = [vec![0.; 1024], vec![0.; 1024]];
    let [left, right] = &mut out;
    plugin.process(&[], None, None, [left, right]);
    queued
}

fn kinds(gestures: &[GestureEvent]) -> Vec<GestureKind> {
    gestures.iter().map(|g| g.kind).collect()
}

fn lane(tone_id: DefId, param: u16, value: f32) -> GestureKind {
    GestureKind::StringLaneRamp {
        target: StringLaneTarget::ToneExpression(tone_id),
        param: ParamIdx(param),
        value,
        duration_frames: 0,
    }
}

#[test]
fn midi_1_messages_decode_to_notes_controllers_wheel_and_aftertouch() {
    let at = |channel: i16, key: i16| NoteAddress {
        note_id: -1,
        port: 2,
        channel,
        key,
    };
    let decode = |data| midi::midi1(2, data);
    assert_eq!(
        decode([0x93, 60, 127]),
        Some(Muz2EventKind::NoteOn {
            note: at(3, 60),
            velocity: 1.
        })
    );
    // A note-on with velocity 0 is a release.
    assert_eq!(
        decode([0x90, 60, 0]),
        Some(Muz2EventKind::NoteOff {
            note: at(0, 60),
            velocity: 0.
        })
    );
    assert_eq!(
        decode([0xB0, 74, 127]),
        Some(Muz2EventKind::ControlChange { cc: 74, value: 1. })
    );
    let wheel = |lsb, msb| match decode([0xE0, lsb, msb]) {
        Some(Muz2EventKind::PitchWheel { value }) => value,
        other => panic!("{other:?}"),
    };
    assert_eq!(wheel(0, 0x40), 0.);
    assert_eq!(wheel(0, 0), -1.);
    assert_eq!(wheel(0, 0x60), 0.5);
    assert_eq!(
        decode([0xA1, 64, 127]),
        Some(Muz2EventKind::PolyPressure {
            note: at(1, 64),
            value: 1.
        })
    );
    // Channel aftertouch reaches every held key.
    assert_eq!(
        decode([0xD0, 0, 0]),
        Some(Muz2EventKind::PolyPressure {
            note: at(0, -1),
            value: 0.
        })
    );
    // Program change and system messages are not read.
    assert_eq!(decode([0xC0, 5, 0]), None);
    assert_eq!(decode([0xF8, 0, 0]), None);
}

#[test]
fn midi_2_packets_keep_their_resolution_and_set_the_wheel_range() {
    let decode = |words| midi::midi2(0, words);
    // MIDI 1.0 in UMP.
    assert_eq!(
        decode([0x20B0_4A7F, 0, 0, 0]),
        Some(Muz2EventKind::ControlChange { cc: 74, value: 1. })
    );
    assert_eq!(
        decode([0x4090_3C00, 0xFFFF_0000, 0, 0]),
        Some(Muz2EventKind::NoteOn {
            note: key(60),
            velocity: 1.
        })
    );
    assert_eq!(
        decode([0x40B0_0100, 0x8000_0000, 0, 0]),
        Some(Muz2EventKind::ControlChange {
            cc: 1,
            value: f64::from(0x8000_0000_u32) / f64::from(u32::MAX)
        })
    );
    assert_eq!(
        decode([0x40E0_0000, 0xC000_0000, 0, 0]),
        Some(Muz2EventKind::PitchWheel { value: 0.5 })
    );
    assert_eq!(
        decode([0x4020_0000, 12 << 25 | 50 << 18, 0, 0]),
        Some(Muz2EventKind::BendRange {
            semitones: 12,
            cents: 50
        })
    );
    // Other registered controllers are not read.
    assert_eq!(decode([0x4020_0001, 0, 0, 0]), None);
}

#[test]
fn controllers_and_the_wheel_become_channel_gestures() {
    let mut plugin = plugin(&synth());
    assert_eq!(plugin.pitch_bend_range(), 2.);
    let wheel = |value| Muz2EventKind::PitchWheel { value };
    assert_eq!(
        kinds(&queue(&mut plugin, &[(0, cc(11, 127)), (5, wheel(0.5))])),
        [
            GestureKind::ControlChange { cc: 11, value: 1. },
            GestureKind::PitchBend { semitones: 1. },
        ]
    );
    // RPN 0 by controllers: select, data entry, then the null RPN.
    let rpn = [
        cc(101, 0),
        cc(100, 0),
        cc(6, 12),
        cc(38, 0),
        cc(101, 127),
        cc(100, 127),
    ];
    let mut events: Vec<_> = rpn.iter().map(|&k| (0, k)).collect();
    events.push((0, wheel(0.5)));
    assert_eq!(
        kinds(&queue(&mut plugin, &events)),
        [GestureKind::PitchBend { semitones: 6. }]
    );
    assert_eq!(plugin.pitch_bend_range(), 12.);
    // Data entry after the null RPN, or for an NRPN, changes nothing.
    let nrpn = [cc(6, 24), cc(99, 0), cc(98, 0), cc(6, 24)];
    let events: Vec<_> = nrpn.iter().map(|&k| (0, k)).collect();
    assert!(queue(&mut plugin, &events).is_empty());
    assert_eq!(plugin.pitch_bend_range(), 12.);
    // MIDI 2.0 sets it directly.
    let range = Muz2EventKind::BendRange {
        semitones: 1,
        cents: 50,
    };
    queue(&mut plugin, &[(0, range)]);
    assert_eq!(plugin.pitch_bend_range(), 1.5);
}

#[test]
fn the_wheel_range_survives_a_snapshot_and_a_reset_drops_the_selection() {
    let mut plugin = plugin(&synth());
    queue(
        &mut plugin,
        &[(0, cc(101, 0)), (0, cc(100, 0)), (0, cc(6, 7))],
    );
    let saved = plugin.save_state_with_snapshot().unwrap();
    let mut restored = Muz2ClapInstance::new(Muz2PluginKind::Instrument, 48_000).unwrap();
    restored.load_state(&saved).unwrap();
    assert_eq!(restored.pitch_bend_range(), 7.);
    // The RPN selection travelled too, so data entry still lands.
    queue(&mut restored, &[(0, cc(6, 3))]);
    assert_eq!(restored.pitch_bend_range(), 3.);
    restored.reset();
    queue(&mut restored, &[(0, cc(6, 9))]);
    assert_eq!(restored.pitch_bend_range(), 3.);
}

#[test]
fn note_expressions_reach_the_lane_of_the_same_name() {
    for (expression, name) in [
        (Muz2Expression::Volume, "volume"),
        (Muz2Expression::Pan, "pan"),
        (Muz2Expression::Tuning, "tuning"),
        (Muz2Expression::Vibrato, "vibrato"),
        (Muz2Expression::Expression, "expression"),
        (Muz2Expression::Brightness, "brightness"),
        (Muz2Expression::Pressure, "pressure"),
    ] {
        assert_eq!(
            muz_kernels::EXPRESSION_LANES[usize::from(expression.lane().0)],
            name
        );
    }
    let mut plugin = plugin(&device("synth.string_instrument", &[]));
    let gestures = queue(
        &mut plugin,
        &[
            (0, on(60)),
            (0, expression(Muz2Expression::Volume, 1.5)),
            (0, expression(Muz2Expression::Pan, 0.25)),
            (0, expression(Muz2Expression::Tuning, -0.5)),
            (0, expression(Muz2Expression::Brightness, 0.75)),
            (
                1,
                Muz2EventKind::PolyPressure {
                    note: key(60),
                    value: 0.5,
                },
            ),
            (
                2,
                Muz2EventKind::PolyPressure {
                    note: key(-1),
                    value: 1.,
                },
            ),
        ],
    );
    let GestureKind::NoteOn { tone_id, .. } = gestures[0].kind else {
        panic!("an attack must precede its live expressions")
    };
    assert_eq!(
        kinds(&gestures[1..]),
        [
            // Volume is the lane's linear gain, not folded into velocity.
            lane(tone_id, 0, 1.5),
            // CLAP pans 0..1 about 0.5; the lane runs -1..1.
            lane(tone_id, 1, -0.5),
            lane(tone_id, 3, -0.5),
            lane(tone_id, 6, 0.75),
            lane(tone_id, 7, 0.5),
            lane(tone_id, 7, 1.),
        ]
    );
}

#[test]
fn live_string_expression_follows_the_note_when_the_host_reuses_a_slot() {
    use muz_types::devices::param::synth_string_instrument as string;
    let address = |id| NoteAddress {
        note_id: id,
        ..key(62)
    };
    let on = |note| Muz2EventKind::NoteOn {
        note,
        velocity: 0.72,
    };
    let off = |note| Muz2EventKind::NoteOff {
        note,
        velocity: 0.0,
    };
    let mut warmup = Vec::new();
    for i in 0..MUZ2_VOICES as u32 {
        let note = address(i as i32);
        warmup.push((2 * i, on(note)));
        warmup.push((2 * i + 1, off(note)));
    }
    let replacement = address(MUZ2_VOICES as i32);
    let render = |expression_note| {
        let mut plugin = plugin(&device(string::TYPE_ID, &[]));
        let warmup_gestures = queue(&mut plugin, &warmup);
        let GestureKind::NoteOn {
            voice_slot: original_slot,
            tone_id: original_id,
            ..
        } = warmup_gestures[0].kind
        else {
            panic!("missing first attack")
        };
        let frames = 4096;
        plugin.push_event(
            Muz2Event {
                offset: 0,
                kind: on(replacement),
            },
            frames,
        );
        if let Some(note) = expression_note {
            plugin.push_event(
                Muz2Event {
                    offset: 0,
                    kind: Muz2EventKind::NoteExpression {
                        note,
                        expression: Muz2Expression::Volume,
                        value: 0.05,
                    },
                },
                frames,
            );
        }
        assert!(
            matches!(plugin.queued()[0].kind, GestureKind::NoteOn { voice_slot, tone_id, .. }
            if voice_slot == original_slot && tone_id != original_id)
        );
        let mut left = vec![0.0; frames as usize];
        let mut right = vec![0.0; frames as usize];
        plugin.process(&[], None, None, [&mut left, &mut right]);
        left
    };
    let baseline = render(None);
    let stale = render(Some(address(0)));
    let scoped = render(Some(replacement));
    let energy = |signal: &[f32]| signal.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let normal = energy(&baseline);
    assert!(normal > 1e-8, "replacement must sound");
    assert_eq!(
        stale, baseline,
        "the released note's expression must not affect its replacement"
    );
    assert!(
        energy(&scoped) < 0.1 * normal,
        "the replacement's expression must attenuate it"
    );
}

#[test]
fn tuning_glides_a_device_without_a_tuning_lane() {
    let mut plugin = plugin(&synth());
    let gestures = queue(
        &mut plugin,
        &[
            (0, on(60)),
            // The note already plays its key: nothing to glide.
            (0, expression(Muz2Expression::Tuning, 0.)),
            (9, expression(Muz2Expression::Tuning, 4.)),
        ],
    );
    let [
        GestureEvent {
            kind: GestureKind::NoteOn { tone_id, .. },
            ..
        },
        glide,
    ] = gestures[..]
    else {
        panic!("{gestures:?}")
    };
    assert_eq!(
        glide,
        GestureEvent {
            sample_offset: 9,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: tone_id,
                tone_id,
                predecessor_tone_id: tone_id,
                target_pitch_midi: 64.,
                glide_frames: 0,
                velocity: 0.5,
            }
        }
    );
}

#[test]
fn same_frame_gestures_follow_the_renderers_order() {
    let mut plugin = plugin(&synth());
    let gestures = queue(
        &mut plugin,
        &[
            (0, on(60)),
            (0, cc(1, 127)),
            (0, off(60)),
            (0, Muz2EventKind::PitchWheel { value: 0.5 }),
        ],
    );
    let order: Vec<_> = gestures
        .iter()
        .map(|g| match g.kind {
            GestureKind::ControlChange { .. } => "cc",
            GestureKind::PitchBend { .. } => "bend",
            GestureKind::NoteOn { .. } => "on",
            GestureKind::NoteOff { .. } => "off",
            _ => "other",
        })
        .collect();
    // Controllers move ahead of the attack; the release of the same voice
    // never moves before it.
    assert_eq!(order, ["cc", "bend", "on", "off"]);
}

#[test]
fn voices_ring_out_in_unused_slots_before_any_is_reused() {
    let mut plugin = plugin(&synth());
    let slot = |g: &GestureEvent| match g.kind {
        GestureKind::NoteOn { voice_slot, .. } => Some(voice_slot),
        _ => None,
    };
    let mut events = vec![(0, on(40)), (1, off(40))];
    events.extend((0..MUZ2_VOICES as i16 - 1).map(|i| (2, on(41 + i))));
    let first: Vec<_> = queue(&mut plugin, &events)
        .iter()
        .filter_map(slot)
        .collect();
    assert_eq!(first, (0..MUZ2_VOICES as u16).collect::<Vec<_>>());
    // Every slot used: the one released longest ago goes first, then held
    // notes from the earliest.
    let second: Vec<_> = queue(
        &mut plugin,
        &[(0, off(45)), (1, on(80)), (2, on(81)), (3, on(82))],
    )
    .iter()
    .filter_map(slot)
    .collect();
    assert_eq!(second, [0, 5, 1]);
}
