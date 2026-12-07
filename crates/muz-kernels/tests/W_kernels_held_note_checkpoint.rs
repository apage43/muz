#![allow(non_snake_case)]
//! A note held across a checkpoint continues from the kernel's restored state instead of being
//! struck again. Exact section renders restore every node from its snapshot at the block that
//! holds the section start, so each built-in device must round-trip its whole state (voices,
//! envelopes, delay lines, modulator phases, random generators) through `SnapshotBlob`.

mod W_kernels_support;

use W_kernels_support::{RATE, device_instance};
use muz_kernels::*;
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::{
    devices::{BUILTIN_DEVICES, param::*},
    *,
};

const BLOCK: usize = 256;
const FRAMES: usize = 38_400;
/// The checkpoint: 50 blocks in, while both notes are held and the effects' input is loud.
const CUT: usize = 12_800;

fn note(at: usize, on: bool, slot: u16, pitch: f64) -> (usize, GestureKind) {
    let tone_id = DefId(u64::from(slot) + 100);
    let kind = if on {
        GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(u64::from(slot) + 1),
            tone_id,
            pitch_midi: pitch,
            velocity: 0.8,
        }
    } else {
        GestureKind::NoteOff {
            voice_slot: slot,
            tone_id,
            release_velocity: 0.,
        }
    };
    (at, kind)
}

/// Two notes held across the checkpoint and released after it.
fn score() -> Vec<(usize, GestureKind)> {
    vec![
        note(0, true, 0, 60.),
        note(3_000, true, 1, 64.),
        note(20_000, false, 1, 64.),
        note(25_600, false, 0, 60.),
    ]
}

/// The same input an effect hears in a full render, by timeline frame.
fn input(frame: usize, ch: usize) -> f32 {
    let t = frame as f32 / RATE as f32;
    let env = if (6_000..24_000).contains(&frame) {
        0.9
    } else {
        0.1
    };
    let w = std::f32::consts::TAU * t;
    env * ((220. * w).sin() + 0.4 * (1750. * w + ch as f32).sin() + 0.2 * (61. * w).sin())
        * if ch == 0 { 1. } else { 0.6 }
}

/// Renders blocks `from..to` (in frames), sending each block the events that fall in it.
fn run(
    k: &mut dyn AudioKernel,
    instrument: bool,
    events: &[(usize, GestureKind)],
    from: usize,
    to: usize,
) -> Vec<f32> {
    let mut out = Vec::with_capacity((to - from) * 2);
    for start in (from..to).step_by(BLOCK) {
        let x: [Vec<f32>; 2] =
            std::array::from_fn(|ch| (0..BLOCK).map(|i| input(start + i, ch)).collect());
        let (mut l, mut r) = (vec![0.; BLOCK], vec![0.; BLOCK]);
        let block: Vec<GestureEvent> = events
            .iter()
            .filter(|(at, _)| (start..start + BLOCK).contains(at))
            .map(|&(at, kind)| GestureEvent {
                sample_offset: (at - start) as u32,
                kind,
            })
            .collect();
        let inputs: [&[f32]; 2] = [&x[0], &x[1]];
        let _ = k.process(
            TransportSlice {
                start_frame: start as u64,
                frames: BLOCK as u32,
                start_tick: ScoreTick(0),
                end_tick: ScoreTick(0),
            },
            &block,
            &mut AudioBlock {
                inputs: if instrument { &[] } else { &inputs },
                sidechain: &[],
                outputs: &mut [&mut l, &mut r],
                frames: BLOCK,
            },
        );
        out.extend(l.iter().zip(&r).flat_map(|(&a, &b)| [a, b]));
    }
    out
}

fn first_difference(a: &[f32], b: &[f32]) -> Option<(usize, f32, f32)> {
    a.iter()
        .zip(b)
        .position(|(x, y)| x.to_bits() != y.to_bits())
        .map(|i| (i / 2, a[i], b[i]))
}

#[test]
fn W_kernels_held_notes_continue_from_every_built_in_kernels_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut wrong = Vec::new();
    // Every device at its defaults, plus modes that carry more state: a four-player
    // ensemble, a stutter switched on before the cut so it repeats a held slice across it,
    // and upward compression.
    let stutter_on = (
        9_000,
        GestureKind::ParamSet {
            param: ParamIdx(fx_stutter::ACTIVE as u16),
            value: 1.,
        },
    );
    #[allow(clippy::type_complexity)] // a literal table of test rows
    let modes: [(&str, &[(usize, f32)], Vec<(usize, GestureKind)>); 3] = [
        (
            synth_string_instrument::TYPE_ID,
            &[(synth_string_instrument::PLAYERS, 4.)],
            vec![],
        ),
        (
            fx_stutter::TYPE_ID,
            &[(fx_stutter::SLICE_S, 0.05)],
            vec![stutter_on],
        ),
        (fx_comp::TYPE_ID, &[(fx_comp::UPWARD, 1.)], vec![]),
    ];
    let cases = BUILTIN_DEVICES
        .iter()
        .map(|d| (d, &[][..], vec![]))
        .chain(modes.iter().map(|(id, params, events)| {
            let device = BUILTIN_DEVICES.iter().find(|d| d.type_id == *id).unwrap();
            (device, *params, events.clone())
        }));
    for (device, params, extra) in cases {
        let instrument = device.audio_in_channels() == 0;
        let spec = device_instance(dir.path(), device.type_id, params);
        let name = format!("{} {params:?}", device.type_id);
        let fresh = || {
            let mut k = instantiate_kernel(&spec, RATE).unwrap_or_else(|e| panic!("{name}: {e}"));
            k.reset(RATE);
            k
        };
        let mut events = if instrument { score() } else { vec![] };
        events.extend(extra);

        // The uninterrupted render, checkpointed at the cut on the way.
        let mut full = fresh();
        run(full.as_mut(), instrument, &events, 0, CUT);
        let mut blob = vec![0; full.snapshot_byte_len()];
        let len = match full.write_snapshot(RATE, &mut blob) {
            Ok(len) => len,
            Err(e) => {
                wrong.push(format!("{}: snapshot failed: {e:?}", name));
                continue;
            }
        };
        let reference = run(full.as_mut(), instrument, &events, CUT, FRAMES);
        assert!(
            reference.iter().any(|v| v.abs() > 1e-4),
            "{}: silent after the cut, so the test proves nothing",
            name
        );

        // A section render: a reset kernel restored from the checkpoint.
        let mut restored = fresh();
        if let Err(e) = restored.read_snapshot(RATE, &blob[..len]) {
            wrong.push(format!("{}: restore failed: {e:?}", name));
            continue;
        }
        let section = run(restored.as_mut(), instrument, &events, CUT, FRAMES);
        if let Some((frame, want, got)) = first_difference(&reference, &section) {
            wrong.push(format!(
                "{}: restored state diverges {frame} frames after the cut ({want} vs {got})",
                name
            ));
            continue;
        }

        // Control: chasing the held notes on a reset kernel strikes them again, which is
        // what the checkpoint avoids.
        if instrument {
            let mut chased = fresh();
            let mut events = events.clone();
            events.insert(0, note(CUT, true, 1, 64.));
            events.insert(0, note(CUT, true, 0, 60.));
            let chase = run(chased.as_mut(), instrument, &events, CUT, FRAMES);
            assert!(
                first_difference(&reference, &chase).is_some(),
                "{}: a re-struck note sounds identical to the held one",
                name
            );
        }
    }
    assert!(
        wrong.is_empty(),
        "kernels that do not continue from their checkpoint:\n  {}",
        wrong.join("\n  ")
    );
}

/// The sampler configurations the default sweep does not reach: a `sampler.clean_strat` playing
/// an SFZ program (its per-voice studio envelope and filter), legato and mono voice modes, and a
/// device pan ramp in progress across the cut, and a patch instrument.
#[test]
fn W_kernels_sampler_modes_and_patches_continue_from_their_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let pan_ramp = vec![
        (
            10_000,
            GestureKind::ParamSet {
                param: ParamIdx(sampler_sfz::PAN as u16),
                value: -0.8,
            },
        ),
        (
            10_000,
            GestureKind::ParamLinearRamp {
                param: ParamIdx(sampler_sfz::PAN as u16),
                target: 0.9,
                duration_frames: 9_000,
            },
        ),
    ];
    let program = || {
        let spec = device_instance(dir.path(), sampler_sfz::TYPE_ID, &[]);
        spec.asset_path.clone()
    };
    let mut cases = Vec::new();
    let mut strat = device_instance(
        dir.path(),
        sampler_clean_strat::TYPE_ID,
        &[(sampler_clean_strat::SUSTAIN, 0.5)],
    );
    strat.asset_path = program();
    cases.push(("clean_strat with a program", strat, vec![]));
    for mode in [
        VoiceMode::PolyLegato,
        VoiceMode::Mono,
        VoiceMode::MonoLegato,
    ] {
        let mut sfz = device_instance(dir.path(), sampler_sfz::TYPE_ID, &[]);
        sfz.voice_mode = mode.clone();
        cases.push(("sfz", sfz, vec![]));
        let mut zones = device_instance(dir.path(), "sampler.zones", &[]);
        zones.voice_mode = mode;
        cases.push(("zones", zones, vec![]));
    }
    cases.push((
        "sfz pan ramp",
        device_instance(dir.path(), sampler_sfz::TYPE_ID, &[]),
        pan_ramp,
    ));
    // A patch instrument: a saw through an ADSR, a voice per note.
    let mut patch = device_instance(dir.path(), "synth.studio", &[]);
    patch.patch = Some(PatchProgram {
        name: "saw".into(),
        state_f32_slots: 8,
        ops: vec![
            PatchOp::NoteFreq,
            PatchOp::OscSaw {
                state_slot: 0,
                freq: 0,
            },
            PatchOp::EnvAdsr {
                state_slot: 2,
                attack_s: 0.05,
                decay_s: 0.3,
                sustain: 0.6,
                release_s: 0.2,
                one_shot: false,
            },
            PatchOp::Mul(1, 2),
        ],
        out_left: 3,
        out_right: 3,
        ..PatchProgram::default()
    });
    cases.push(("patch instrument", patch, vec![]));
    let mut wrong = Vec::new();
    for (name, spec, extra) in cases {
        let name = format!("{name} {:?}", spec.voice_mode);
        let fresh = || {
            let mut k = instantiate_kernel(&spec, RATE).unwrap_or_else(|e| panic!("{name}: {e}"));
            k.reset(RATE);
            k
        };
        let mut events = score();
        events.extend(extra);
        events.sort_by_key(|e| e.0);
        let mut full = fresh();
        run(full.as_mut(), true, &events, 0, CUT);
        let mut blob = vec![0; full.snapshot_byte_len()];
        let len = full.write_snapshot(RATE, &mut blob).unwrap();
        let reference = run(full.as_mut(), true, &events, CUT, FRAMES);
        assert!(
            reference.iter().any(|v| v.abs() > 1e-4),
            "{name}: silent after the cut"
        );
        let mut restored = fresh();
        restored.read_snapshot(RATE, &blob[..len]).unwrap();
        let section = run(restored.as_mut(), true, &events, CUT, FRAMES);
        if let Some((frame, want, got)) = first_difference(&reference, &section) {
            wrong.push(format!(
                "{name}: diverges {frame} frames after the cut ({want} vs {got})"
            ));
        }
    }
    assert!(wrong.is_empty(), "\n  {}", wrong.join("\n  "));
}
