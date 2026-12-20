//! Dry, registered wind voices. No stage, post gain, or pitch correction in the harness.
use muz_gates::strings::{F0Search, estimate_f0, midi_hz};
use muz_kernels::instantiate_kernel;
use muz_rt::AudioBlock;
use muz_types::devices::param::synth_woodwind as p;
use muz_types::*;

const REGISTERS: [[u8; 3]; 5] = [
    [60, 76, 96],
    [58, 74, 91],
    [50, 69, 88],
    [38, 57, 76],
    [34, 53, 72],
];

fn phrase(profile: usize, midi: u8, rate: u32, breath: Option<f32>, brightness: f32) -> Vec<f32> {
    let spec = DeviceInstanceSpec {
        node_id: NodeId(17),
        path: "wind.instrument".into(),
        spec: builtin_device_spec(p::TYPE_ID).unwrap(),
        param_values: vec![
            (ParamIdx(p::PROFILE as u16), profile as f32),
            (ParamIdx(p::VIBRATO_DEPTH as u16), 0.),
        ],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let mut kernel = instantiate_kernel(&spec, rate).unwrap();
    let lane = |at, idx, value| GestureEvent {
        sample_offset: at,
        kind: GestureKind::VoiceExpression {
            voice_slot: 0,
            param: ParamIdx(idx),
            value,
        },
    };
    let mut events = vec![
        GestureEvent {
            sample_offset: 0,
            kind: GestureKind::NoteOn {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                pitch_midi: f64::from(midi),
                velocity: 0.76,
            },
        },
        lane(0, 6, brightness),
    ];
    if let Some(b) = breath {
        events.push(lane(0, 7, b));
    }
    // No note-off: pressure alone must extinguish the source.
    events.push(lane(rate / 2, 7, 0.));
    let mut left = vec![0.; rate as usize];
    let mut right = [0.; 256];
    let mut pending = events.as_mut_slice();
    for (block, buf) in left.chunks_mut(256).enumerate() {
        let at = (block * 256) as u32;
        let frames = buf.len();
        let n = pending.partition_point(|e| e.sample_offset < at + frames as u32);
        let (local, rest) = pending.split_at_mut(n);
        pending = rest;
        for e in local.iter_mut() {
            e.sample_offset -= at;
        }
        let _ = kernel.process(
            TransportSlice {
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
                start_frame: u64::from(at),
                frames: frames as u32,
            },
            local,
            &mut AudioBlock {
                inputs: &[],
                sidechain: &[],
                outputs: &mut [buf, &mut right[..frames]],
                frames,
            },
        );
        assert!(right[..frames].iter().all(|v| v.is_finite()));
    }
    assert!(left.iter().all(|v| v.is_finite() && v.abs() < 1.));
    left
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
}

#[test]
fn all_registers_speak_in_tune_and_decay_under_held_keys() {
    let mut failures = vec![];
    for (profile, keys) in REGISTERS.into_iter().enumerate() {
        for key in keys {
            let expected = midi_hz(f64::from(key));
            let mut previous = None;
            for (sr, breath, lip) in [
                (44_100, None, 0.5),
                (48_000, None, 0.5),
                (96_000, None, 0.5),
                (48_000, Some(0.30), 0.38),
                (48_000, Some(0.86), 0.70),
            ] {
                let x = phrase(profile, key, sr, breath, lip);
                let tone = &x[x.len() / 4..x.len() / 2];
                let level = rms(tone);
                let tail = rms(&x[x.len() * 9 / 10..]);
                let pitch = estimate_f0(
                    tone,
                    sr,
                    F0Search {
                        min_hz: expected * 0.45,
                        max_hz: expected * 2.2,
                    },
                );
                let cents = 1200. * (pitch.hz / expected).log2();
                let drift = if breath.is_none() {
                    cents - previous.replace(cents).unwrap_or(cents)
                } else {
                    0.
                };
                let onset = x
                    .chunks(sr as usize / 100)
                    .position(|b| rms(b) > level * 0.1);
                let report = format!(
                    "profile={profile} key={key} rate={sr} breath={breath:?} onset_10ms={onset:?} rms={level:.5} tail={tail:.6} cents={cents:.2} clarity={:.3}",
                    pitch.clarity
                );
                println!("{report}");
                if !(level > 0.001
                    && tail < level * 0.01
                    && cents.abs() < 30.
                    && drift.abs() < 12.
                    && pitch.clarity > 0.65
                    && onset.is_some_and(|t| t < 20))
                {
                    failures.push(report);
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn breath_changes_level_and_embouchure_changes_colour() {
    for (profile, [_, key, _]) in REGISTERS.into_iter().enumerate() {
        let tone = |b, e| phrase(profile, key, 48_000, Some(b), e);
        let quiet = tone(0.35, 0.5);
        let loud = tone(0.85, 0.5);
        let held = 12_000..24_000;
        let soft = rms(&quiet[held.clone()]);
        let strong = rms(&loud[held.clone()]);
        assert!(
            soft > 0.0001 && strong > 1.2 * soft,
            "profile {profile}: {soft} -> {strong}"
        );
        let colour = |e| {
            let x = tone(0.7, e);
            let s = &x[held.clone()];
            let diff = s.windows(2).map(|w| (w[1] - w[0]).powi(2)).sum::<f32>();
            (diff / s.len() as f32).sqrt() / rms(s)
        };
        let a = colour(0.15);
        let b = colour(0.85);
        println!("profile={profile} soft={soft:.5} loud={strong:.5} colour={a:.5}/{b:.5}");
        assert!((a - b).abs() > 0.005 * a, "profile {profile}: {a} vs {b}");
    }
}
