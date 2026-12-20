//! End-to-end headless tests for:
//! 1. Cost-aware native instrument stem caching (`synth.string_instrument`) across
//!    downstream mix edits, upstream invalidation, `--fresh` refresh, partial renders,
//!    and bit-exact parity (`null diff < -140 dBFS`).
//! 2. De-clicked `smooth_step` automation curve mode on per-note gain changes.

use muz_render::{
    Checkpoints, PrepareOptions, PreparedRender, RenderRequest, SectionMode, StemCaching,
    ensure_renderable_topology,
};
use muz_score::compile_target;
use muz_types::NodeId;
use std::path::Path;

fn compile_str(dir: &Path, name: &str, src: &str) -> muz_score::CompiledWorkspace {
    let path = dir.join(name);
    std::fs::write(&path, src).expect("write mz fixture");
    compile_target(&path).unwrap_or_else(|d| panic!("compile failed: {d:#?}"))
}

fn prepare_ws(ws: &muz_score::CompiledWorkspace) -> PreparedRender {
    PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("prepare failed: {e}"))
}

fn find_device_node(prepared: &PreparedRender, type_id: &str) -> NodeId {
    prepared
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == type_id)
        .map(|d| d.node_id)
        .unwrap_or_else(|| panic!("missing device `{type_id}`"))
}

fn null_diff_dbfs(a: &(Vec<f32>, Vec<f32>), b: &(Vec<f32>, Vec<f32>)) -> f64 {
    assert_eq!(a.0.len(), b.0.len(), "left length mismatch");
    assert_eq!(a.1.len(), b.1.len(), "right length mismatch");
    let mut peak = 0.0_f64;
    for (&x, &y) in a.0.iter().zip(&b.0).chain(a.1.iter().zip(&b.1)) {
        peak = peak.max((f64::from(x) - f64::from(y)).abs());
    }
    if peak == 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * peak.log10()
    }
}

fn peak_abs(buf: &(Vec<f32>, Vec<f32>)) -> f32 {
    buf.0
        .iter()
        .chain(&buf.1)
        .fold(0.0_f32, |acc, &s| acc.max(s.abs()))
}

fn string_eq_piece(note: &str, synth_params: &str, inserts: &str, tail_line: &str) -> String {
    format!(
        r#"piece stem_cache_probe
meter 4/4
tempo 120bpm
{tail_line}
form a:1

part vln in a : Poly {{
  score {{ | {note} | }}
}}

track vln_trk = vln -> synth.string_instrument({synth_params}) -> [{inserts}] -> master
"#
    )
}

#[test]
fn string_instrument_stem_cache_hits_on_mix_only_edit_and_matches_fresh_bit_exact() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("stems");

    let base_src = string_eq_piece(
        "a4:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1200Hz, q = 1.2, gain_db = 0dB)",
        "tail 0.25s",
    );
    let ws_base = compile_str(dir.path(), "base.mz", &base_src);
    let mut prep_base = prepare_ws(&ws_base);
    let base_inst = find_device_node(&prep_base, "synth.string_instrument");

    // 1. Cold full render populates the on-disk stem cache.
    let cold = prep_base
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();
    assert!(peak_abs(&cold.master) > 0.01, "rendered strings are silent");
    assert!(
        !prep_base.last_stem_cache_hits().contains(&base_inst),
        "cold render must be a cache miss"
    );
    assert!(
        prep_base.executor.node_processed_frames(base_inst) > 0,
        "cold render must process synth frames"
    );

    // 2. Downstream mix-only edit: mutate `fx.eq` gain AND add another insert (also shifts NodeIds).
    let mix_src = string_eq_piece(
        "a4:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1200Hz, q = 1.2, gain_db = 6dB), fx.gain(gain_db = -2dB)",
        "tail 0.25s",
    );
    let ws_mix = compile_str(dir.path(), "mix.mz", &mix_src);
    let mut prep_mix = prepare_ws(&ws_mix);
    let mix_inst = find_device_node(&prep_mix, "synth.string_instrument");

    let warm = prep_mix
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();
    assert!(
        prep_mix.last_stem_cache_hits().contains(&mix_inst),
        "downstream mix-only edit must hit the cached string stem"
    );
    assert!(prep_mix.executor.is_stem_frozen(mix_inst));
    assert_eq!(
        prep_mix.executor.node_processed_frames(mix_inst),
        0,
        "cached stem replay must recompute 0 synth frames"
    );

    // 3. `--fresh` on the same PreparedRender must bypass cache, recompute live,
    //    and match the cached render bit-for-bit (`null diff < -140 dBFS`).
    let fresh = prep_mix
        .render(
            &RenderRequest::full()
                .stem_cache(StemCaching::Dir(cache_dir.clone()))
                .fresh_stem_cache(true),
        )
        .unwrap();
    assert!(
        !prep_mix.last_stem_cache_hits().contains(&mix_inst),
        "`--fresh` must bypass the stem cache"
    );
    assert!(
        !prep_mix.executor.is_stem_frozen(mix_inst),
        "`--fresh` must unfreeze the cached stem before rendering"
    );
    assert!(
        prep_mix.executor.node_processed_frames(mix_inst) > 0,
        "`--fresh` must process synth frames live"
    );

    let diff_db = null_diff_dbfs(&warm.master, &fresh.master);
    assert!(
        diff_db < -140.0,
        "cached vs --fresh null diff {diff_db:.2} dBFS exceeds -140 dBFS"
    );
    assert_eq!(warm.master, fresh.master, "expected bit-exact parity");
    assert_ne!(
        warm.master, cold.master,
        "downstream EQ edit must audibly change the rendered mix"
    );
}

#[test]
fn string_instrument_stem_cache_invalidates_on_upstream_note_or_param_edit() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("stems");

    let base_src = string_eq_piece(
        "b4:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1200Hz, q = 1.2, gain_db = 0dB)",
        "tail 0.2s",
    );
    let ws_base = compile_str(dir.path(), "base.mz", &base_src);
    let mut prep_base = prepare_ws(&ws_base);
    let base_out = prep_base
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();

    // Upstream note change -> cache miss & different audio.
    let note_src = string_eq_piece(
        "e5:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1200Hz, q = 1.2, gain_db = 0dB)",
        "tail 0.2s",
    );
    let ws_note = compile_str(dir.path(), "note.mz", &note_src);
    let mut prep_note = prepare_ws(&ws_note);
    let note_inst = find_device_node(&prep_note, "synth.string_instrument");
    let note_out = prep_note
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();
    assert!(!prep_note.last_stem_cache_hits().contains(&note_inst));
    assert!(prep_note.executor.node_processed_frames(note_inst) > 0);
    assert_ne!(note_out.master, base_out.master);

    // Upstream synth param change on stopped note -> cache miss & different audio.
    let param_src = string_eq_piece(
        "b4:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0.6",
        "fx.eq(frequency_hz = 1200Hz, q = 1.2, gain_db = 0dB)",
        "tail 0.2s",
    );
    let ws_param = compile_str(dir.path(), "param.mz", &param_src);
    let mut prep_param = prepare_ws(&ws_param);
    let param_inst = find_device_node(&prep_param, "synth.string_instrument");
    let param_out = prep_param
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();
    assert!(!prep_param.last_stem_cache_hits().contains(&param_inst));
    assert!(prep_param.executor.node_processed_frames(param_inst) > 0);
    assert_ne!(param_out.master, base_out.master);
}

#[test]
fn string_instrument_stem_cache_until_silent_tail_matches_fresh_when_downstream_boosts() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("stems");

    // No explicit `tail` declaration -> uses `TailPolicy::UntilSilent`.
    // Cold render has -18 dB downstream attenuation so master reaches -90 dBFS early;
    // the stem cache must still capture the full ringing tail so a boosted downstream
    // EQ render matches `--fresh` bit-for-bit.
    let quiet_src = string_eq_piece(
        "a4:q r:q r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1000Hz, q = 0.8, gain_db = 0dB), fx.gain(gain_db = -18dB)",
        "",
    );
    let ws_quiet = compile_str(dir.path(), "quiet.mz", &quiet_src);
    let mut prep_quiet = prepare_ws(&ws_quiet);
    prep_quiet
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();

    let boosted_src = string_eq_piece(
        "a4:q r:q r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.eq(frequency_hz = 1000Hz, q = 0.8, gain_db = 6dB), fx.gain(gain_db = 6dB)",
        "",
    );
    let ws_boosted = compile_str(dir.path(), "boosted.mz", &boosted_src);
    let mut prep_boosted = prepare_ws(&ws_boosted);
    let inst = find_device_node(&prep_boosted, "synth.string_instrument");

    let cached = prep_boosted
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();
    assert!(prep_boosted.last_stem_cache_hits().contains(&inst));
    assert_eq!(prep_boosted.executor.node_processed_frames(inst), 0);

    let fresh = prep_boosted
        .render(
            &RenderRequest::full()
                .stem_cache(StemCaching::Dir(cache_dir))
                .fresh_stem_cache(true),
        )
        .unwrap();
    assert!(prep_boosted.executor.node_processed_frames(inst) > 0);
    let diff_db = null_diff_dbfs(&cached.master, &fresh.master);
    assert!(
        diff_db < -140.0,
        "UntilSilent boosted mix cached vs --fresh null diff {diff_db:.2} dBFS"
    );
    assert_eq!(cached.master, fresh.master);
}

#[test]
fn string_instrument_stem_cache_partial_render_uses_warm_stem_without_prerendering_on_miss() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("stems");
    let src = r#"piece partial_stem_cache
meter 4/4
tempo 120bpm
tail 0.2s
form a:1 b:1

part vln : Poly {
  score { | a4:h r:h | d4:h r:h | }
}

track vln_trk = vln -> synth.string_instrument(family = 0, players = 1, tier = 0, vibrato_depth = 0) -> [fx.eq(gain_db = 0dB)] -> master
"#;
    let ws = compile_str(dir.path(), "partial.mz", src);
    let mut prep = prepare_ws(&ws);
    let inst = find_device_node(&prep, "synth.string_instrument");

    // 1. Partial preview render on cold cache must NOT populate or pre-render the whole piece.
    let preview_cold = prep
        .render(
            &RenderRequest::section("b", SectionMode::Preview)
                .stem_cache(StemCaching::Dir(cache_dir.clone()))
                .checkpoints(Checkpoints::Off),
        )
        .unwrap();
    assert!(!prep.last_stem_cache_hits().contains(&inst));
    assert!(peak_abs(&preview_cold.master) > 0.01);

    // 2. Full render populates the cache.
    let full = prep
        .render(&RenderRequest::full().stem_cache(StemCaching::Dir(cache_dir.clone())))
        .unwrap();

    // 3. Subsequent exact section render hits the cached stem with 0 frames recomputed
    //    and matches the full render's slice bit-for-bit.
    let section_warm = prep
        .render(
            &RenderRequest::section("b", SectionMode::Exact)
                .stem_cache(StemCaching::Dir(cache_dir))
                .checkpoints(Checkpoints::Off),
        )
        .unwrap();
    assert!(prep.last_stem_cache_hits().contains(&inst));
    assert_eq!(prep.executor.node_processed_frames(inst), 0);
    let start = section_warm.start_frame as usize;
    let len = section_warm.master.0.len();
    assert_eq!(section_warm.master.0, full.master.0[start..start + len]);
    assert_eq!(section_warm.master.1, full.master.1[start..start + len]);
}

#[test]
fn smooth_step_curve_end_to_end_mz_render_declicks_per_note_gain() {
    let dir = tempfile::tempdir().unwrap();
    let make_src = |interp: &str| {
        format!(
            r#"piece smooth_step_probe
meter 4/4
tempo 120bpm
tail 0.05s
form a:1

patch dc_tone() : Instrument {{
  out stereo(0.5)
}}

part p in a : Mono {{
  score {{ | c4:w | }}
}}

track t = p -> dc_tone() -> [fx.gain(gain_db = 0dB)] -> master
automate t.gain.gain_db = curve([[0beats, -24dB], [0.5beats, 0dB], [1.0beats, -24dB]], "{interp}")
"#
        )
    };

    let ws_step = compile_str(dir.path(), "step.mz", &make_src("step"));
    let hard = prepare_ws(&ws_step)
        .render(&RenderRequest::full().stem_cache(StemCaching::Off))
        .unwrap();

    let ws_smooth = compile_str(dir.path(), "smooth_step.mz", &make_src("smooth_step"));
    let smooth = prepare_ws(&ws_smooth)
        .render(&RenderRequest::full().stem_cache(StemCaching::Off))
        .unwrap();

    // At 120 bpm, 48 kHz: beat 0.5 = frame 12,000, beat 1.0 = frame 24,000.
    // Skip frame 0 onset ramp of dc_tone by inspecting frames 100..30_000.
    let max_delta = |samples: &[f32]| -> f32 {
        samples[100..30_000]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max)
    };

    let hard_click = max_delta(&hard.master.0);
    let smooth_delta = max_delta(&smooth.master.0);
    assert!(
        hard_click > 0.40,
        "expected hard step click on DC signal, got {hard_click}"
    );
    assert!(
        smooth_delta < 0.01,
        "smooth_step curve must eliminate instantaneous gain click (got max delta {smooth_delta})"
    );
    // Verify held plateaus match before and after the ~4 ms (192-sample) micro-ramp.
    assert!(
        (smooth.master.0[11_999] - hard.master.0[11_999]).abs() < 1e-5,
        "plateau before transition must match"
    );
    assert!(
        (smooth.master.0[12_250] - hard.master.0[12_250]).abs() < 1e-5,
        "plateau after ~4 ms glide must match"
    );
    assert!(
        (smooth.master.0[24_250] - hard.master.0[24_250]).abs() < 1e-5,
        "final plateau after second transition must match"
    );
}

#[test]
fn native_stem_identity_tracks_the_executor_grid_and_ignores_comments() {
    let dir = tempfile::tempdir().unwrap();
    let request = RenderRequest::full().stem_cache(StemCaching::Dir(dir.path().join("stems")));
    let src = string_eq_piece(
        "a4:h r:h",
        "family = 0, players = 1, tier = 0, vibrato_depth = 0",
        "fx.gain(gain_db = 0dB)",
        "tail 0.25s",
    );
    let mut original = prepare_ws(&compile_str(dir.path(), "score.mz", &src));
    let before = original.render(&request).unwrap();
    let mut updated = prepare_ws(&compile_str(
        dir.path(),
        "score.mz",
        &format!("// same score\n{src}"),
    ));
    let id = find_device_node(&updated, "synth.string_instrument");
    assert_eq!(before.master, updated.render(&request).unwrap().master);
    assert!(updated.last_stem_cache_hits().contains(&id));
    let other = if updated.executor.block_frames() == 128 {
        64
    } else {
        128
    };
    updated.executor.set_block_frames(other).unwrap();
    let changed = updated.render(&request).unwrap();
    assert!(!updated.last_stem_cache_hits().contains(&id));
    assert_eq!(changed.master, updated.render(&request).unwrap().master);
    assert!(updated.last_stem_cache_hits().contains(&id));
}

#[test]
fn sampled_note_follows_short_expression_fade_through_release() {
    let dir = tempfile::tempdir().unwrap();
    let sine: Vec<_> = (0..96_000)
        .map(|i| (std::f64::consts::TAU * 173.1 * i as f64 / 48_000.).sin() as f32 * 0.5)
        .collect();
    muz_kernels::write_wav_stereo(&dir.path().join("tone.wav"), 48_000, &sine, &sine).unwrap();
    let ws = compile_str(
        dir.path(),
        "fade.mz",
        r#"piece fade
tempo 125bpm
form a:1
part p : Poly = note(C3,3,1).gate(1).express({expression:[[0,1],[1-0.079/3,1],[1-0.047/3,0],[1,0]]})
track t = p -> sampler.zones([{path:"tone.wav",root:C3}]) -> master
"#,
    );
    let audio = prepare_ws(&ws)
        .render(&RenderRequest::full().stem_cache(StemCaching::Off))
        .unwrap();
    let y = &audio.master.0;
    let peak = |x: &[f32]| x.iter().copied().map(f32::abs).fold(0., f32::max);
    // At 23,040 frames per beat the two knots round to these sample offsets.
    let start = 67_300;
    let end = 68_037;
    let level = peak(&y[start - 500..start]);
    assert!(level > 0.01);
    let step = y[start - 1..72_000]
        .windows(2)
        .map(|p| (p[1] - p[0]).abs())
        .fold(0., f32::max);
    assert!(step < 0.026 * level, "step {step}, peak {level}");
    let mid = peak(&y[start + 300..start + 440]) / level;
    assert!((0.4..0.61).contains(&mid), "mid-fade level {mid}");
    assert!(peak(&y[end..72_000]) < 1e-6);
}
