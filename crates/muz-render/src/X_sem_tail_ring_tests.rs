//! A last note written past the end of the form keeps sounding into the tail
//! up to its written length (friction report: no direct way to ring a last
//! note past the form).

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;

fn compile(dir: &Path, src: &str) -> CompiledWorkspace {
    let path = dir.join("ring.mz");
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// RMS of the left channel over `[from_s, to_s)` at `rate`.
fn rms(samples: &[f32], rate: u32, from_s: f64, to_s: f64) -> f32 {
    let from = (from_s * f64::from(rate)) as usize;
    let to = ((to_s * f64::from(rate)) as usize).min(samples.len());
    let window = &samples[from..to];
    (window.iter().map(|s| s * s).sum::<f32>() / window.len().max(1) as f32).sqrt()
}

/// Two bars at 120 bpm (the form ends at 4 s) and a 4 s tail; the last note
/// starts at 2 s and is written eight beats (4 s) long, so it ends at 6 s.
const RING: &str = "piece ring\nmeter 4/4\ntempo 120bpm\ntail 4s\nform a:1 b:1\n\
                    part p { score { | c4:w | g4:8 | } }\n\
                    track t = p -> synth.studio(release = 50ms) -> master @ 0dB\n";

#[test]
fn a_last_note_rings_into_the_tail_for_its_written_length() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), RING);
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let out = prepared.render(&RenderRequest::full()).unwrap();
    let rate = DEFAULT_SAMPLE_RATE;
    let left = &out.master.0;
    assert!(left.len() as f64 >= 7.9 * f64::from(rate), "{}", left.len());
    let held = rms(left, rate, 3.0, 3.9);
    // Still sounding a second into the tail, at the level it was held at.
    let in_tail = rms(left, rate, 4.5, 5.5);
    assert!(held > 1e-3, "held {held}");
    assert!(
        in_tail > held * 0.5,
        "the note stops at the form end: held {held}, in the tail {in_tail}"
    );
    // Released at its written end (6 s) plus the 50 ms release.
    let after = rms(left, rate, 6.5, 7.5);
    assert!(after < held * 0.01, "held {held}, after its end {after}");
}
