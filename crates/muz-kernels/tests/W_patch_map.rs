#![allow(non_snake_case)]
//! `map` in a patch plays what the same graph written out by hand plays, in both backends.

use muz_kernels::{PatchJitKernel, VoicePatchKernel};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_sema::QueryDb;
use muz_types::*;

const RATE: u32 = 48_000;
const BANDS: usize = 22;

/// A vocoder: the left input is the voice, the right input the carrier.
const VOCODER: &str = "\
patch vocoder(q: Scalar = 6, release: Time = 30ms) : Fx {
  node bands = map(range(22), fn(i) {
    let hz = 110Hz * pow(1.25, i)
    node level = slew(abs(filter.svf_bp(audio.in_l, hz, q)), 3ms, release)
    filter.svf_bp(audio.in_r, hz, q) * level
  })
  out stereo(sum(bands) * 40.0)
}
";

fn by_hand() -> String {
    let mut s = String::from("patch vocoder(q: Scalar = 6, release: Time = 30ms) : Fx {\n");
    for i in 0..BANDS {
        let hz = 110.0 * 1.25_f64.powf(i as f64);
        s += &format!(
            "  node level{i} = slew(abs(filter.svf_bp(audio.in_l, {hz}Hz, q)), 3ms, release)\n  \
             node band{i} = filter.svf_bp(audio.in_r, {hz}Hz, q) * level{i}\n"
        );
    }
    let bands: Vec<String> = (0..BANDS).map(|i| format!("band{i}")).collect();
    s + &format!("  out stereo(({}) * 40.0)\n}}\n", bands.join(" + "))
}

fn program(src: &str, name: &str) -> PatchProgram {
    let a = QueryDb::check_source_once("v.mz", src);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.patches[name].program.clone()
}

/// A voice-like pulse train that starts late, and a buzzing carrier.
fn input(n: usize) -> [f32; 2] {
    let voice = if n > 2000 && n % 311 < 9 { 0.8 } else { 0. };
    [voice, (n % 218) as f32 / 109. - 1.]
}

fn render(
    k: &mut dyn AudioKernel,
    start: usize,
    frames: usize,
    events: &[GestureEvent],
) -> Vec<f32> {
    let x: Vec<[f32; 2]> = (start..start + frames).map(input).collect();
    let [l, r] = [0, 1].map(|c| x.iter().map(|v| v[c]).collect::<Vec<_>>());
    let [mut a, mut b] = [vec![0.; frames], vec![0.; frames]];
    let _ = k.process(
        TransportSlice {
            start_frame: start as u64,
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            frames: frames as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[&l, &r],
            sidechain: &[],
            outputs: &mut [&mut a, &mut b],
            frames,
        },
    );
    a
}

fn bits(x: &[f32]) -> Vec<u32> {
    x.iter().map(|v| v.to_bits()).collect()
}

/// What the kernel is sent in `block`: a chord, a note that takes a sounding voice, a
/// release, and automation of the first parameter.
fn events(block: usize) -> Vec<GestureEvent> {
    let on = |slot: u16, tone: u64, pitch_midi| GestureKind::NoteOn {
        voice_slot: slot,
        voicing_id: DefId(tone),
        tone_id: DefId(tone),
        pitch_midi,
        velocity: 0.8,
    };
    let kinds = match block {
        0 => vec![on(0, 1, 48.), on(1, 2, 55.)],
        3 => vec![on(0, 3, 60.)],
        4 => vec![GestureKind::ParamLinearRamp {
            param: ParamIdx(0),
            target: 2.,
            duration_frames: 700,
        }],
        8 => vec![GestureKind::NoteOff {
            voice_slot: 1,
            tone_id: DefId(2),
            release_velocity: 0.,
        }],
        _ => vec![],
    };
    let at = |kind| GestureEvent {
        sample_offset: 100,
        kind,
    };
    kinds.into_iter().map(at).collect()
}

fn play(p: &PatchProgram) -> Vec<f32> {
    let mut interpreted = VoicePatchKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut compiled = PatchJitKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    assert_eq!(compiled.jit_report().interpreted_ops, 0);
    let mut out = vec![];
    for block in 0..12 {
        let (a, b) = (
            render(&mut interpreted, block * 512, 512, &events(block)),
            render(&mut compiled, block * 512, 512, &events(block)),
        );
        assert_eq!(bits(&a), bits(&b), "block {block}");
        out.extend(a);
        if block == 6 {
            // Each backend goes on from the other's state.
            let mut state = vec![0; interpreted.snapshot_byte_len()];
            interpreted.write_snapshot(RATE, &mut state).unwrap();
            compiled.read_snapshot(RATE, &state).unwrap();
        }
    }
    out
}

#[test]
fn W_patch_map_vocoder_of_22_bands_equals_the_patch_written_out() {
    let p = program(VOCODER, "vocoder");
    let filters = |p: &PatchProgram| {
        let is_filter = |op: &&PatchOp| matches!(op, PatchOp::FilterSvfBp { .. });
        p.ops.iter().filter(is_filter).count()
    };
    assert_eq!(filters(&p), 2 * BANDS);
    // Band frequencies are fixed when the patch is compiled, not raised on every sample.
    assert!(!p.ops.iter().any(|op| matches!(op, PatchOp::Pow(..))));

    let y = play(&p);
    assert_eq!(bits(&y), bits(&play(&program(&by_hand(), "vocoder"))));
    // Silent until the voice speaks, then the carrier sounds through it.
    assert!(y[..2000].iter().all(|v| v.abs() < 1e-6));
    assert!(y[3000..].iter().any(|v| v.abs() > 0.05));
}

#[test]
fn W_patch_map_elements_own_their_delay_lines() {
    let mapped = program(
        "patch combs() : Fx {
  let times = [11ms, 13ms, 17ms]
  node combs = map(range(3), fn(i) {
    node d = delay.read(times[i], 50ms)
    delay.write(d, audio.in_l, feedback = 0.6 + 0.1 * i)
    d
  })
  out stereo(combs[0] + combs[1], combs[-1])
}
",
        "combs",
    );
    assert_eq!(mapped.delay_line_slots, 3);
    let mut lines = String::new();
    for (i, (ms, feedback)) in [(11, 0.6), (13, 0.7), (17, 0.8)].into_iter().enumerate() {
        lines += &format!(
            "  node d{i} = delay.read({ms}ms, 50ms)\n  \
             delay.write(d{i}, audio.in_l, feedback = {feedback})\n"
        );
    }
    let by_hand = format!("patch combs() : Fx {{\n{lines}  out stereo(d0 + d1, d2)\n}}\n");
    let y = play(&mapped);
    assert!(y.iter().any(|v| v.abs() > 0.1));
    assert_eq!(bits(&y), bits(&play(&program(&by_hand, "combs"))));
}

#[test]
fn W_patch_map_modal_bank_plays_notes_and_automation_like_the_patch_written_out() {
    let head = "patch bank(bright: Scalar = 1, ring: Time = 300ms) : Instrument {\n";
    let mapped = format!(
        "{head}  let ratios = [1.0, 2.76, 5.4]\n  node modes = map(range(3), fn(i) {{\n    \
         node x = resonator(note.gate, note.freq * ratios[i], ring)\n    \
         x * exp(-bright * i) * env.adsr(5ms, 90ms, 50%, 30ms)\n  }})\n  \
         out stereo(sum(modes))\n}}\n"
    );
    let mut by_hand = head.to_owned();
    for (i, ratio) in ["1.0", "2.76", "5.4"].into_iter().enumerate() {
        by_hand += &format!(
            "  node x{i} = resonator(note.gate, note.freq * {ratio}, ring)\n  \
             node m{i} = x{i} * exp(-bright * {i}) * env.adsr(5ms, 90ms, 50%, 30ms)\n"
        );
    }
    by_hand += "  out stereo(m0 + m1 + m2)\n}\n";
    let y = play(&program(&mapped, "bank"));
    assert!(y.iter().any(|v| v.abs() > 1e-3));
    assert_eq!(bits(&y), bits(&play(&program(&by_hand, "bank"))));
    // The parameter is heard, so the automation above moved it.
    let fixed = program(&mapped.replace("-bright", "-1.0"), "bank");
    assert_ne!(bits(&y), bits(&play(&fixed)));
}

/// Constants worked out in `map` are what the engine makes of the same expression, also
/// where it guards an operator.
#[test]
fn W_patch_map_constants_follow_the_engine() {
    let play = |expr: &str| {
        let src = format!("patch v() : Fx {{\n  out stereo({expr})\n}}\n");
        play(&program(&src, "v"))[0]
    };
    // `X` is 1, and the result is of moderate size.
    for body in [
        "exp(100 * X) * exp(-69 * X)",
        "exp(-1000 * X) * exp(69 * X)",
        "exp2(500 * X) / exp2(99 * X)",
        "db_to_lin(-9000 * X) * exp2(99 * X)",
        "pow(-2 * X, 0.5)",
        "pow(0 * X, -1)",
        "recip(1.0e-15 * X * 1.0e-15) + 0.25",
        "!(0.5 * X)",
        "tanh(!0.5)",
        "1 / (0.1 * X * 3 - 0.3) * 1.0e-9",
        "tanh(0.5 * X)",
        "midi_to_hz(60 * X) / 100Hz",
        "110 * pow(1.25, 3 * X) - 4.0",
        "sqrt(2 * X) + db_to_lin(-6 * X)",
    ] {
        let mapped = play(&format!(
            "sum(map(range(1, 2), fn(x) => {}))",
            body.replace('X', "x")
        ));
        let written = play(&body.replace('X', "1"));
        assert!(
            (mapped - written).abs() <= written.abs() * 1e-5,
            "{body}: {mapped} in `map`, {written} written out"
        );
    }
}
