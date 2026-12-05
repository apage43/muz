//! The per-note `pan` lane runs from -1 (left) to 1 (right) with 0 centred,
//! as the native kernels read it; a plugin receives it as CLAP pan, 0 to 1
//! with 0.5 centred.

use super::*;

#[test]
fn the_pan_lane_is_centred_for_plugins() {
    let (controller, received) = mock();
    let mut host = MainThreadHost::new();
    let handle = host.attach(controller).unwrap();
    let mut kernel = host.activate(handle, config(512), NodeId(1), 1).unwrap();
    let pan = |at, value| {
        gesture(
            at,
            GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(1),
                value,
            },
        )
    };
    let events = [
        gesture(
            0,
            GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(1),
                pitch_midi: 60.0,
                velocity: 0.8,
            },
        ),
        pan(1, 0.0),
        pan(2, -1.0),
        pan(3, 0.5),
        pan(4, 3.0),
    ];
    let mut left = vec![0.0; 64];
    run(&mut kernel, &events, &mut left);
    drop(kernel);
    let seen = received.recv().unwrap();
    let pans: Vec<_> = seen
        .iter()
        .filter_map(|s| match s.event {
            PluginEvent::NoteExpression {
                kind: NoteExpressionKind::Pan,
                value,
                ..
            } => Some((s.at, value)),
            _ => None,
        })
        .collect();
    assert_eq!(pans, [(1, 0.5), (2, 0.0), (3, 0.75), (4, 1.0)]);
}
