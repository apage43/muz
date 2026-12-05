//! Embedded QWERTY piano & isomorphic performance keyboard controller,
//! `FormSpine` scale/chord guide, visual key-cap layout model, Rune UI strip,
//! device-free MIDI decoding and routing, and optional ALSA MIDI sequencer helper for
//! `mz desk`.

pub mod keyboard;
#[cfg(feature = "alsa-midi")]
pub mod midi;
pub mod midi_route;
pub mod ui;

pub use midi_route::{
    MidiChannelFilter, MidiConnect, MidiInputOptions, MidiInputRouter, MidiMsg, MidiRoute,
    MidiSourcePort, decode_raw_bytes,
};

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_midi_tests;

pub use keyboard::{
    BaseOctave, ChordLatch, DEFAULT_BASE_OCTAVE, ISO_KEYS, InputOutcome, KeyCapLayout, KeyCapRect,
    KeyboardEvent, KeyboardLayout, KeyboardState, KeyboardTheme, MOUSE_SOURCE, PIANO_BINDINGS,
    PIANO_KEYS, ScaleGuide, VelocityLayer, handle_code, handle_key_event_parts,
    handle_physical_input, note_name,
};

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{
        ChordSpec, FormSpine, KeyMode, KeySignature, Meter, PitchClass, ScoreTick, SectionSpine,
        TempoCurve, TickSpan,
    };
    use rune::PhysicalKeyCode as Code;
    use std::collections::BTreeMap;

    fn sample_spine() -> FormSpine {
        let bar = Meter { beats: 4, unit: 4 }.bar_ticks().0;
        FormSpine {
            key: Some(KeySignature {
                root: PitchClass::E,
                mode: KeyMode::Minor,
            }),
            sections: vec![SectionSpine {
                id: "chorus#1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(bar * 4),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(124.0),
                harmony: vec![(
                    ScoreTick(0),
                    Some(ChordSpec {
                        symbol: "Cmaj7".into(),
                        root: PitchClass::C,
                        intervals_semitones: vec![0, 4, 7, 11],
                        bass: PitchClass::C,
                    }),
                )],
                meter_changes: Vec::new(),
            }],
            part_overrides: BTreeMap::new(),
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
        }
    }

    #[test]
    fn octave_shift_while_holding_releases_original_pitch() {
        let mut kb = KeyboardState::new();
        assert_eq!(kb.base_midi(), 60);

        let on = kb.press(0, 0);
        assert_eq!(
            on,
            vec![KeyboardEvent::NoteOn {
                pitch: 60,
                velocity: VelocityLayer::Mf.velocity()
            }]
        );

        kb.shift_octave(2);
        assert_eq!(kb.base_midi(), 84);
        assert_eq!(kb.release(0), vec![KeyboardEvent::NoteOff { pitch: 60 }]);
    }

    #[test]
    fn sustain_pedal_holds_released_notes_until_pedal_up() {
        let mut kb = KeyboardState::new();
        assert_eq!(
            kb.set_sustain(true),
            vec![KeyboardEvent::SustainPedal { down: true }]
        );

        let on = kb.press(0, 4); // E4 = 64
        assert_eq!(
            on,
            vec![KeyboardEvent::NoteOn {
                pitch: 64,
                velocity: 96
            }]
        );

        // Releasing key while sustain is down keeps note sounding
        assert!(kb.release(0).is_empty());
        assert!(kb.sustained_pitches.contains(&64));
        assert!(kb.is_active(64));

        // Releasing sustain pedal flushes NoteOff
        let up = kb.set_sustain(false);
        assert_eq!(
            up,
            vec![
                KeyboardEvent::SustainPedal { down: false },
                KeyboardEvent::NoteOff { pitch: 64 }
            ]
        );
        assert!(!kb.is_active(64));
    }

    #[test]
    fn velocity_layers_and_isomorphic_4ths_layout() {
        let mut kb = KeyboardState::new();
        assert_eq!(kb.velocity(), 96);
        let down = handle_code(&mut kb, Code::KeyC, true, false);
        assert!(down.handled);
        assert_eq!(kb.velocity_layer, VelocityLayer::Mp);
        assert_eq!(kb.velocity(), 64);

        let _ = kb.set_layout(KeyboardLayout::Isomorphic);
        // Bottom row 'A' -> offset 0 (C4 = 60); Middle row 'Q' -> offset +5 (F4 = 65); Top row '2' -> offset +10 (A#4 = 70)
        let ev_a = handle_code(&mut kb, Code::KeyA, true, false);
        let ev_q = handle_code(&mut kb, Code::KeyQ, true, false);
        let ev_2 = handle_code(&mut kb, Code::Digit2, true, false);
        assert_eq!(
            ev_a.events,
            vec![KeyboardEvent::NoteOn {
                pitch: 60,
                velocity: 64
            }]
        );
        assert_eq!(
            ev_q.events,
            vec![KeyboardEvent::NoteOn {
                pitch: 65,
                velocity: 64
            }]
        );
        assert_eq!(
            ev_2.events,
            vec![KeyboardEvent::NoteOn {
                pitch: 70,
                velocity: 64
            }]
        );

        let layout = kb.visual_layout(480.0, 96.0);
        assert_eq!(layout.caps.len(), 24);
        assert_eq!(layout.hit_test(10.0, 80.0), Some(0)); // Bottom-left pad 'A'
    }

    #[test]
    fn form_spine_sync_and_chord_degree_latch() {
        let spine = sample_spine();
        let mut kb = KeyboardState::new();
        kb.sync_from_spine(&spine, "gtr", ScoreTick(0));
        assert_eq!(kb.guide.key_label(), "E minor");
        assert_eq!(kb.guide.active_chord_symbol.as_deref(), Some("Cmaj7"));
        assert!(kb.guide.in_chord(60)); // C
        assert!(kb.guide.in_chord(64)); // E
        assert!(kb.guide.in_chord(67)); // G
        assert!(kb.guide.in_chord(71)); // B
        assert!(kb.guide.is_chord_root(60));

        // Latch active chord (root position Cmaj7: 60, 64, 67, 71)
        let _ = kb.set_chord_latch(true);
        let on = kb.trigger_chord_degree(0);
        assert_eq!(on.len(), 4);
        assert_eq!(
            kb.chord_latch.latched_pitches,
            [60u8, 64, 67, 71].into_iter().collect()
        );

        // First inversion shifts C4 up an octave to C5 (72)
        let inv1 = kb.trigger_chord_degree(1);
        assert!(inv1.contains(&KeyboardEvent::NoteOff { pitch: 60 }));
        assert!(inv1.contains(&KeyboardEvent::NoteOn {
            pitch: 72,
            velocity: 96
        }));
        assert_eq!(
            kb.chord_latch.latched_pitches,
            [64u8, 67, 71, 72].into_iter().collect()
        );
    }

    #[test]
    fn visual_piano_layout_hit_tests_black_over_white() {
        let kb = KeyboardState::new();
        let layout = kb.visual_layout(550.0, 80.0);
        assert_eq!(layout.caps.len(), 18);
        // Unit = 50px; C#4 black key sits around x=35..65, y=0..48
        assert_eq!(layout.hit_test(48.0, 20.0), Some(1)); // C#4
        // Below black key at same x hits C4 white key
        assert_eq!(layout.hit_test(48.0, 65.0), Some(0)); // C4
    }

    #[cfg(feature = "alsa-midi")]
    #[test]
    fn midi_raw_decode_without_opening_hardware_ports() {
        use crate::midi::{MidiMsg, decode_raw_bytes};

        assert_eq!(
            decode_raw_bytes(&[0x90, 64, 100]),
            Some(MidiMsg::NoteOn {
                channel: 0,
                pitch: 64,
                velocity: 100
            })
        );
        assert_eq!(
            decode_raw_bytes(&[0x90, 64, 0]),
            Some(MidiMsg::NoteOff {
                channel: 0,
                pitch: 64
            })
        );
        assert_eq!(
            decode_raw_bytes(&[0xB0, 64, 127]),
            Some(MidiMsg::Cc {
                channel: 0,
                controller: 64,
                value: 127
            })
        );
        assert_eq!(
            MidiMsg::from(KeyboardEvent::SustainPedal { down: true }),
            MidiMsg::Cc {
                channel: 0,
                controller: 64,
                value: 127
            }
        );
    }
}
