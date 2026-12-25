#![allow(non_snake_case)]
//! Native zone reading on inputs the first parity tests did not cover: mono 16-bit files,
//! a read speed that is a signal, and a shared compile whose instances read files that
//! differ in length (sample data and lengths are read at run time, never compiled in).

use muz_kernels::{PatchJitKernel, VoicePatchKernel};
use muz_rt::{AudioBlock, AudioKernel};
use muz_sema::QueryDb;
use muz_types::*;
use std::path::Path;

const RATE: u32 = 48_000;

fn write_mono_i16(path: &Path, rate: u32, len: usize, seed: u32) {
    let mut w = hound::WavWriter::create(
        path,
        hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )
    .unwrap();
    for i in 0..len as u32 {
        let mut x = i.wrapping_mul(0x9E37_79B9) ^ seed;
        x ^= x >> 13;
        w.write_sample((x & 0xFFFF) as u16 as i16).unwrap();
    }
    w.finalize().unwrap();
}

fn on(slot: u16, tone: u64, pitch: f64) -> GestureEvent {
    GestureEvent {
        sample_offset: 3,
        kind: GestureKind::NoteOn {
            voice_slot: slot,
            voicing_id: DefId(tone),
            tone_id: DefId(tone),
            pitch_midi: pitch,
            velocity: 0.8,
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

/// Renders a phrase through the interpreter and the JIT; returns the count of non-zero
/// samples after requiring bit-identical output.
fn same(name: &str, p: &PatchProgram) -> usize {
    let mut a = VoicePatchKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    let mut b = PatchJitKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    assert_eq!(b.jit_report().interpreted_ops, 0, "{name}");
    let (mut frame, mut sounding) = (0, 0);
    for block in 0..60 {
        let n = [512, 3, 300][block % 3];
        let events = if block % 6 == 0 {
            vec![on(
                (block / 6) as u16 % 2,
                block as u64,
                48.0 + block as f64,
            )]
        } else {
            vec![]
        };
        let x = render(&mut a, frame, n, &events);
        let y = render(&mut b, frame, n, &events);
        if let Some(i) = (0..x.len()).find(|&i| x[i] != y[i]) {
            panic!(
                "{name}: block {block} sample {i}: {:?} vs {:?}",
                f32::from_bits(x[i]),
                f32::from_bits(y[i])
            );
        }
        sounding += x.iter().filter(|&&s| s != 0).count();
        frame += n;
    }
    sounding
}

fn program(src: &str) -> PatchProgram {
    let a = QueryDb::check_source_once("v.mz", src);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.patches["v"].program.clone()
}

fn source(a: &str, b: &str) -> String {
    format!(
        "patch v() : Instrument {{\n  \
         let zones = [\n    \
         {{ path: \"{a}\", root_midi: 50, lokey: 0, hikey: 59, offset_s: 0.005, end_s: 0.04 }},\n    \
         {{ path: \"{b}\", root_midi: 64, lokey: 60, hikey: 127, reverse: true }}\n  \
         ]\n  \
         node sp = 1.0 + 0.6 * osc.sine(3Hz)\n  \
         node l = zone_reader(zones, channel = 0, speed = sp)\n  \
         node m = zone_reader(zones, channel = 2, speed = sp * 0.5)\n  \
         node r = zone_reader(zones, channel = 2, speed = sp)\n  \
         out stereo(l + m, r)\n}}\n"
    )
}

#[test]
fn W_patch_verify_mono_files_and_signal_speed_read_natively() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    write_mono_i16(&a, RATE, 2400, 0x1234);
    write_mono_i16(&b, 32_000, 1500, 0x9876);
    let p = program(&source(a.to_str().unwrap(), b.to_str().unwrap()));
    assert!(same("mono", &p) > 1000);
}

#[test]
fn W_patch_verify_shared_code_reads_each_instances_own_files() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.wav"), dir.path().join("b.wav"));
    write_mono_i16(&a, RATE, 2400, 1);
    write_mono_i16(&b, RATE, 1500, 2);
    let p = program(&source(a.to_str().unwrap(), b.to_str().unwrap()));
    // Keep one compile alive so the next instance shares it.
    let first = PatchJitKernel::new(NodeId(1), RATE, p.clone()).unwrap();
    // The same program now reads files of other lengths and contents.
    write_mono_i16(&a, 44_100, 9000, 3);
    write_mono_i16(&b, RATE, 400, 4);
    assert!(same("rewritten", &p) > 500);
    drop(first);
}
