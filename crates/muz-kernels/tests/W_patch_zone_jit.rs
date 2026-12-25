#![allow(non_snake_case)]
//! Sample zones read by native code are bit-identical to the interpreter, on the shape of
//! the sampler-pack patches (two channel readers over a key- and velocity-split zone table,
//! filtered and enveloped) and on every zone option: loops, reverse, one-shot, stretch,
//! offsets and ends, a file at another sample rate, and out-of-range pitch and speed.

use muz_kernels::{PatchJitKernel, VoicePatchKernel, write_wav_stereo};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_sema::QueryDb;
use muz_types::*;
use std::path::Path;

const RATE: u32 = 48_000;

fn noise(i: usize) -> f32 {
    let mut x = (i as u32).wrapping_mul(0x9E37_79B9) ^ 0x85eb_ca6b;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2c1b_3c6d);
    x ^= x >> 12;
    (x as f32 / u32::MAX as f32) * 2. - 1.
}

/// Three sample files: 48 kHz, 44.1 kHz and a longer 48 kHz one.
fn files(dir: &Path) -> Vec<String> {
    [(3000usize, RATE), (1700, 44_100), (5000, RATE)]
        .into_iter()
        .enumerate()
        .map(|(k, (len, rate))| {
            let path = dir.join(format!("z{k}.wav"));
            let l: Vec<f32> = (0..len).map(|i| noise(i + k * 7919)).collect();
            let r: Vec<f32> = l.iter().map(|x| 0.3 - x * 0.7).collect();
            write_wav_stereo(&path, rate, &l, &r).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect()
}

fn note_on(at: usize, slot: u16, tone: u64, pitch: f64, velocity: f32) -> GestureEvent {
    GestureEvent {
        sample_offset: at as u32,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(tone),
            tone_id: DefId(tone),
            pitch_midi: pitch,
            velocity,
        },
    }
}

fn note_off(at: usize, slot: u16, tone: u64) -> GestureEvent {
    GestureEvent {
        sample_offset: at as u32,
        kind: GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(tone),
            release_velocity: 0.,
        },
    }
}

fn render(k: &mut dyn AudioKernel, frame: usize, n: usize, events: &[GestureEvent]) -> Vec<u32> {
    let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
    let z = vec![0f32; n];
    let _ = k.process(
        TransportSlice {
            start_frame: frame as u64,
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            frames: n as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[&z, &z],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames: n,
        },
    );
    l.iter().chain(&r).map(|x| x.to_bits()).collect()
}

fn snapshot<K: SnapshotBlob>(k: &K) -> Vec<u8> {
    let mut bytes = vec![0; k.snapshot_byte_len()];
    k.write_snapshot(RATE, &mut bytes).unwrap();
    bytes
}

/// Plays a phrase through both backends and requires identical output and state. Halfway,
/// each backend continues from the other's snapshot.
fn same(name: &str, p: &PatchProgram) {
    let mut interpreted = VoicePatchKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut compiled = PatchJitKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    assert_eq!(compiled.jit_report().interpreted_ops, 0, "{name}");
    // Velocities either side of the 89/90 layer split, rounding included.
    let notes = [
        (40.2, 0.5),
        (50.0, 0.95),
        (44.5, 89. / 127.),
        (45.5, 89.5 / 127.),
        (46.0, 89.49 / 127.),
        (47.4, 90. / 127.),
        (61.0, 0.6),
        (66.7, 0.3),
        (75.0, 0.8),
        (120.0, 1.0),
        (-3.0, 0.2),
        (f64::from(f32::MAX), 0.7),
    ];
    let (mut frame, mut sounding) = (0, 0usize);
    for block in 0..144 {
        let n = [256, 7, 1024, 1, 129, 640][block % 6];
        let mut events = vec![];
        if block % 6 == 0 {
            let (pitch, velocity) = notes[(block / 6) % notes.len()];
            let slot = (block / 6) as u16 % 3;
            events.push(note_on(0, slot, block as u64, pitch, velocity));
        }
        if block % 6 == 3 && block >= 6 {
            let slot = ((block - 3) / 6) as u16 % 3;
            events.push(note_off(0, slot, (block - 3) as u64));
        }
        let a = render(&mut interpreted, frame, n, &events);
        let b = render(&mut compiled, frame, n, &events);
        if let Some(i) = (0..a.len()).find(|&i| a[i] != b[i]) {
            panic!(
                "{name}: block {block} sample {i}: interpreted {:?}, compiled {:?}",
                f32::from_bits(a[i]),
                f32::from_bits(b[i])
            );
        }
        sounding += a.iter().filter(|&&x| x != 0).count();
        frame += n;
        if block == 72 {
            let (sa, sb) = (snapshot(&interpreted), snapshot(&compiled));
            assert_eq!(sa, sb, "{name}: snapshots");
            interpreted.read_snapshot(RATE, &sb).unwrap();
            compiled.read_snapshot(RATE, &sa).unwrap();
        }
    }
    assert_eq!(snapshot(&interpreted), snapshot(&compiled), "{name}: state");
    assert!(
        sounding > 1000,
        "{name}: the phrase sounds ({sounding} samples)"
    );
}

#[test]
fn W_patch_sampler_pack_patch_reads_zones_natively() {
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    let src = format!(
        "patch expressive(tone: Freq = 6.0kHz) : Instrument {{\n  \
         let zones = [\n    \
         {{ path: \"{a}\", root_midi: 40.002353, lokey: 0, hikey: 47, lovel: 0, hivel: 89, offset_s: 0.004955, gain_db: 22.3459 }},\n    \
         {{ path: \"{b}\", root_midi: 43.996735, lokey: 0, hikey: 47, lovel: 90, hivel: 127, gain_db: 16.2637 }},\n    \
         {{ path: \"{c}\", root_midi: 60.000794, lokey: 48, hikey: 67, offset_s: 0.029898, gain_db: 26.0151 }},\n    \
         {{ path: \"{a}\", root_midi: 72.5, lokey: 68, hikey: 127, gain_db: 13.1672 }}\n  \
         ]\n  \
         node sig_l = zone_reader(zones, channel = 0, speed = 1.0)\n  \
         node sig_r = zone_reader(zones, channel = 1, speed = 1.0)\n  \
         node cut = clamp(tone * exp2(note.pressure * 1.2 + note.brightness * 0.8), 180Hz, 14kHz)\n  \
         node flt_l = filter.svf_lp(sig_l, cut, q = 0.72)\n  \
         node flt_r = filter.svf_lp(sig_r, cut, q = 0.72)\n  \
         node env = env.adsr(25ms, 220ms, 86%, 240ms)\n  \
         out stereo(flt_l * env * note.vel, flt_r * env * note.vel)\n}}\n",
        a = f[0],
        b = f[1],
        c = f[2],
    );
    let a = QueryDb::check_source_once("pack.mz", &src);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let program = &a.patches["expressive"].program;
    // Both readers read one copy of the zone list.
    assert_eq!(program.sample_zones.len(), 4);
    same("pack", program);
}

#[test]
fn W_patch_every_zone_option_reads_natively() {
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    let zone = |k: usize| SampleZoneSpec {
        path: f[k].clone(),
        ..SampleZoneSpec::default()
    };
    let zones = vec![
        SampleZoneSpec {
            hikey: 59,
            hivel: 89,
            root_midi: 57.3,
            offset_s: 0.004,
            end_s: Some(0.03),
            gain_db: 6.5,
            ..zone(0)
        },
        SampleZoneSpec {
            hikey: 59,
            lovel: 90,
            root_midi: 55.,
            loop_bounds_s: Some((0.01, 0.03)),
            ..zone(1)
        },
        SampleZoneSpec {
            lokey: 60,
            hikey: 64,
            root_midi: 62.,
            reverse: true,
            end_s: Some(0.08),
            ..zone(2)
        },
        SampleZoneSpec {
            lokey: 65,
            hikey: 70,
            root_midi: 66.5,
            one_shot: true,
            loop_bounds_s: Some((0.02, 0.05)),
            stretch: 1.7,
            ..zone(2)
        },
        SampleZoneSpec {
            lokey: 71,
            root_midi: 90.,
            reverse: true,
            loop_bounds_s: Some((0.005, 0.02)),
            stretch: 0.,
            ..zone(0)
        },
    ];
    for speed in [1., 0.37, 1.6, 2.9, -1., 80., f32::NAN] {
        let p = PatchProgram {
            state_f32_slots: 12,
            ops: vec![
                PatchOp::Const(speed),
                PatchOp::ZoneReader {
                    state_slot: 0,
                    first_zone: 0,
                    zone_count: 5,
                    channel: 0,
                    speed: 0,
                },
                PatchOp::ZoneReader {
                    state_slot: 4,
                    first_zone: 0,
                    zone_count: 5,
                    channel: 1,
                    speed: 0,
                },
                PatchOp::ZoneReader {
                    state_slot: 8,
                    first_zone: 0,
                    zone_count: 5,
                    channel: 2,
                    speed: 0,
                },
                PatchOp::Add(1, 2),
                PatchOp::Add(4, 3),
            ],
            out_left: 5,
            out_right: 3,
            sample_zones: zones.clone(),
            ..PatchProgram::default()
        };
        same(&format!("speed {speed}"), &p);
    }
}

/// Readers of one zone list at one speed share a position in native code, whatever their
/// channels; other readers keep their own. The interpreter moves each one itself.
#[test]
fn W_patch_readers_at_several_speeds_read_natively() {
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    for oversample in ["", "  oversample(2)\n"] {
        let src = format!(
            "patch v() : Instrument {{\n{oversample}  \
             let a = [{{ path: \"{}\", root_midi: 50, hikey: 59 }}]\n  \
             let b = [{{ path: \"{}\", root_midi: 57, offset_s: 0.01 }}]\n  \
             node sp = 1.0 + 0.5 * osc.sine(3Hz)\n  \
             node al = zone_reader(a, channel = 1)\n  \
             node bl = zone_reader(b, channel = 1, speed = sp)\n  \
             node ar = zone_reader(a, channel = 2)\n  \
             node slow = zone_reader(a, channel = 0, speed = 0.5)\n  \
             node br = zone_reader(b, channel = 2, speed = sp)\n  \
             node mid = zone_reader(b, channel = 0)\n  \
             out stereo(al + bl + slow, ar + br + mid)\n}}\n",
            f[0], f[2],
        );
        let a = QueryDb::check_source_once("v.mz", &src);
        assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
        same("several speeds", &a.patches["v"].program);
    }
}

/// Four one-second sines: 440 Hz, 1 kHz, 1.7 kHz and 2.6 kHz.
const TONES: [f64; 4] = [440., 1000., 1700., 2600.];
fn tones(dir: &Path) -> Vec<String> {
    TONES
        .iter()
        .map(|hz| {
            let path = dir.join(format!("{hz}.wav"));
            let wave = |i| (std::f64::consts::TAU * hz * f64::from(i) / f64::from(RATE)).sin();
            let x: Vec<f32> = (0..RATE as i32).map(|i| wave(i) as f32 * 0.25).collect();
            write_wav_stereo(&path, RATE, &x, &x).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect()
}

fn program(body: &str) -> PatchProgram {
    let src = format!("patch v() : Instrument {{\n{body}\n}}\n");
    let a = QueryDb::check_source_once("v.mz", &src);
    assert!(a.diagnostics.is_empty(), "{body}\n{:#?}", a.diagnostics);
    a.patches["v"].program.clone()
}

/// The left channel of the notes, each stealing the one voice from the note before it.
/// Both backends must agree.
fn steal(p: &PatchProgram, notes: &[(f64, f32)]) -> Vec<Vec<f32>> {
    let mut interpreted = VoicePatchKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut compiled = PatchJitKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut played = vec![];
    for (i, &(pitch, velocity)) in notes.iter().enumerate() {
        let on = [note_on(0, 0, i as u64, pitch, velocity)];
        let a = render(&mut interpreted, i * 4800, 4800, &on);
        assert_eq!(a, render(&mut compiled, i * 4800, 4800, &on), "note {i}");
        played.push(a[..4800].iter().map(|&x| f32::from_bits(x)).collect());
    }
    played
}

/// Which of `TONES` sound in `x`, each at the level it was recorded.
fn heard(x: &[f32]) -> [bool; 4] {
    TONES.map(|hz| {
        let (mut re, mut im) = (0., 0.);
        for (i, &x) in x.iter().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * hz * i as f64 / f64::from(RATE)).sin_cos();
            re += f64::from(x) * cos;
            im += f64::from(x) * sin;
        }
        let level = 2. * f64::hypot(re, im) / x.len() as f64;
        assert!(
            level < 0.002 || (level - 0.25).abs() < 0.002,
            "{hz} Hz at {level}"
        );
        level > 0.1
    })
}

/// Layers whose zones cover the same notes each play their own file, with velocity splits,
/// whatever the order and channels of their readers.
#[test]
fn W_patch_layers_play_their_own_zones() {
    let dir = tempfile::tempdir().unwrap();
    let f = tones(dir.path());
    let lists = format!(
        "  let a = [{{ path: \"{}\", root_midi: 60, hivel: 89 }}, {{ path: \"{}\", root_midi: 60 }}]\n  \
         let b = [{{ path: \"{}\", root_midi: 60, hivel: 63 }}, {{ path: \"{}\", root_midi: 60 }}]\n",
        f[0], f[1], f[2], f[3],
    );
    let notes = [(60., 0.3), (60., 0.6), (60., 0.9), (60., 0.3)];
    let expected = [
        [true, false, true, false],
        [true, false, false, true],
        [false, true, false, true],
        [true, false, true, false],
    ];
    for readers in [
        "zone_reader(a) + zone_reader(b)",
        "zone_reader(b, 1) + zone_reader(a, 1)",
        "(zone_reader(a, 1) + zone_reader(a, 2) + zone_reader(b, 1) + zone_reader(b, 2)) * 0.5",
        "sum(map(range(2), fn(i) => zone_reader(a) + zone_reader(b))) * 0.5",
    ] {
        let p = program(&format!("{lists}  out {readers}"));
        assert_eq!(p.sample_zones.len(), 4, "{readers}");
        let played = steal(&p, &notes);
        assert_eq!(
            played.iter().map(|x| heard(x)).collect::<Vec<_>>(),
            expected,
            "{readers}"
        );
        same(readers, &p);
    }
}

/// A reader is silent on a note that its own list does not cover, so lists that split the
/// keyboard sound as one list does: exactly the reader that covers the note.
#[test]
fn W_patch_readers_of_split_lists_are_silent_outside_them() {
    let dir = tempfile::tempdir().unwrap();
    let f = tones(dir.path());
    let low = format!("{{ path: \"{}\", root_midi: 48, hikey: 59 }}", f[0]);
    let high = format!(
        "{{ path: \"{}\", root_midi: 72, lokey: 60, hikey: 90 }}",
        f[1]
    );
    let notes = [(48., 0.5), (72., 0.8), (50.3, 1.), (90., 0.2), (100., 0.7)];
    let split = steal(
        &program(&format!(
            "  let a = [{low}]\n  let b = [{high}]\n  out zone_reader(a) + zone_reader(b)"
        )),
        &notes,
    );
    let one = steal(
        &program(&format!("  let z = [{low}, {high}]\n  out zone_reader(z)")),
        &notes,
    );
    assert_eq!(split, one);
    assert!(one[3].iter().any(|&x| x != 0.));
    assert!(one[4].iter().all(|&x| x == 0.));
}
