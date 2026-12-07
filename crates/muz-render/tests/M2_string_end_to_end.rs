//! End-to-end `.mz` acceptance tests for `synth.string_instrument`:
//! compiles real `.mz` source through `muz-score -> muz-perform -> muz-render
//! -> StringInstrumentKernel` and verifies audible acoustic differences for
//! open vs stopped stringing, slurred crossings, mid-hold bow reversals,
//! simultaneous arco + left-hand pizzicato in both tone orders, and zero-delay
//! `with vibrato(...)`.
#![allow(non_snake_case)]

use muz_render::{PrepareOptions, PreparedRender, RenderRequest, ensure_renderable_topology};
use muz_score::compile_target;

fn render_mz(src: &str) -> (Vec<f32>, Vec<f32>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("piece.mz");
    std::fs::write(&path, src).expect("write piece");
    let ws = compile_target(&path).unwrap_or_else(|d| panic!("compile failed: {d:#?}"));
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("prepare failed: {e}"));
    let rendered = prepared
        .render(&RenderRequest::full())
        .unwrap_or_else(|e| panic!("render failed: {e}"));
    rendered.master
}

fn mono(mix: &(Vec<f32>, Vec<f32>)) -> Vec<f32> {
    mix.0
        .iter()
        .zip(&mix.1)
        .map(|(&l, &r)| 0.5 * (l + r))
        .collect()
}

fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum / samples.len() as f64).sqrt()
}

fn diff_rms(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let sum: f64 = a[..n]
        .iter()
        .zip(&b[..n])
        .map(|(&x, &y)| {
            let d = f64::from(x) - f64::from(y);
            d * d
        })
        .sum();
    (sum / n as f64).sqrt()
}

fn cello_piece(bar: &str, with_clause: &str) -> String {
    format!(
        r#"piece string_e2e
meter 4/4
tempo 60bpm
tail 0.4s
form a:1

part cello in a : Poly {{
  score {{
    | {bar} |
  }}
  {with_clause}
}}

track cello_trk = cello -> synth.string_instrument(family = 2, players = 1, tier = 0, vibrato_depth = 0) -> master
"#
    )
}

fn violin_piece(bar: &str) -> String {
    format!(
        r#"piece string_e2e_vln
meter 4/4
tempo 60bpm
tail 0.4s
form a:1

part vln in a : Poly {{
  score {{
    | {bar} |
  }}
}}

track vln_trk = vln -> synth.string_instrument(family = 0, players = 1, tier = 0, vibrato_depth = 0) -> master
"#
    )
}

#[test]
fn open_vs_stopped_string_renders_distinct_audio() {
    let open = mono(&render_mz(&cello_piece("d3:h@open r:h", "")));
    let stopped = mono(&render_mz(&cello_piece("d3:h@sul_g r:h", "")));
    assert!(rms(&open) > 0.01, "open D3 silent");
    assert!(rms(&stopped) > 0.01, "stopped D3 silent");
    let d = diff_rms(&open, &stopped);
    assert!(d > 0.01, "open vs stopped diff RMS too small: {d:.5}");
}

#[test]
fn slurred_string_crossing_renders_distinct_audio() {
    let crossed = mono(&render_mz(&cello_piece("(d3:q@sul_g d3:q@sul_d) r:h", "")));
    let stayed = mono(&render_mz(&cello_piece("(d3:q@sul_g d3:q@sul_g) r:h", "")));
    assert!(rms(&crossed) > 0.01, "crossed silent");
    assert!(rms(&stayed) > 0.01, "stayed silent");
    let d = diff_rms(&crossed, &stayed);
    assert!(
        d > 0.01,
        "slurred crossing (sul_g -> sul_d) vs stayed (sul_g -> sul_g) diff RMS too small: {d:.5}"
    );
}

#[test]
fn mid_hold_bow_reversal_renders_distinct_audio() {
    let reversed = mono(&render_mz(&cello_piece("d3~:h@down d3:h@up", "")));
    let held = mono(&render_mz(&cello_piece("d3~:h@down d3:h@down", "")));
    assert!(rms(&reversed) > 0.01, "reversed silent");
    assert!(rms(&held) > 0.01, "held silent");
    let d = diff_rms(&reversed, &held);
    assert!(
        d > 0.01,
        "mid-hold bow reversal (@down -> @up) vs held (@down -> @down) diff RMS too small: {d:.5}"
    );
}

#[test]
fn simultaneous_arco_and_lh_pizz_renders_both_in_both_orders() {
    let sr = 48_000usize;
    let bowed_only = mono(&render_mz(&violin_piece("d4:h@sul_d r:h")));
    let order_a = mono(&render_mz(&violin_piece("[d4@sul_d a4@lh_pizz]:h r:h")));
    let order_b = mono(&render_mz(&violin_piece("[a4@lh_pizz d4@sul_d]:h r:h")));
    let lower_pizz = mono(&render_mz(&violin_piece("[d4@lh_pizz a4@sul_a]:h r:h")));

    // Pluck transient window (first 300 ms) must differ clearly from bowed-only.
    let early = 0..(sr * 3 / 10);
    // Sustained bowed window (0.8s .. 1.6s, well into the 2s half note) must remain strong.
    let late = (sr * 8 / 10)..(sr * 16 / 10);

    for (label, sig) in [
        ("[d4@sul_d a4@lh_pizz]", &order_a),
        ("[a4@lh_pizz d4@sul_d]", &order_b),
    ] {
        let early_diff = diff_rms(&sig[early.clone()], &bowed_only[early.clone()]);
        let late_rms = rms(&sig[late.clone()]);
        assert!(
            early_diff > 0.01,
            "{label}: missing pluck transient energy vs bowed-only (early diff RMS = {early_diff:.5})"
        );
        assert!(
            late_rms > 0.01,
            "{label}: bow was lifted / missing sustained energy (late RMS = {late_rms:.5})"
        );
    }

    // Lower pitch plucked + upper pitch bowed must also sustain the bow and pluck cleanly.
    let lp_early = rms(&lower_pizz[early]);
    let lp_late = rms(&lower_pizz[late]);
    assert!(lp_early > 0.01, "[d4@lh_pizz a4@sul_a]: early RMS {lp_early:.5}");
    assert!(lp_late > 0.01, "[d4@lh_pizz a4@sul_a]: late sustained RMS {lp_late:.5}");
}

#[test]
fn zero_delay_with_vibrato_renders_distinct_audio() {
    let flat = mono(&render_mz(&cello_piece(
        "f3:w@sul_d",
        "with vibrato(rate = 5.5Hz, depth = 0c, delay = 0ms)",
    )));
    let wide = mono(&render_mz(&cello_piece(
        "f3:w@sul_d",
        "with vibrato(rate = 5.5Hz, depth = 45c, delay = 0ms)",
    )));
    assert!(rms(&flat) > 0.01, "flat vibrato silent");
    assert!(rms(&wide) > 0.01, "wide vibrato silent");
    let d = diff_rms(&flat, &wide);
    assert!(
        d > 0.01,
        "zero-delay vibrato 0c vs 45c diff RMS too small: {d:.5}"
    );
}
