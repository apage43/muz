//! Hosted-plugin restarts (offline and for a live block loop), progress and
//! cancellation, span renders, external automation resolution and skipped
//! parts.

use super::*;
use crate::testing::{FakePlugin, fake_plugin_loader};
use muz_graph::GraphError;
use muz_kernels::GainKernel;
use muz_score::{CompiledWorkspace, compile_target};
use muz_types::{
    AutomationSegment, DeviceCategory, NodeId, ParamIdx, ScoreTick, TickSpan,
    UNRESOLVED_EXTERNAL_PARAM,
};
use std::cell::RefCell;
use std::path::Path;

const PIECE: &str = r#"piece plugin_probe
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.5s

part lead : Poly {
  score { | c4:q e4:q g4:h | a4:q c5:q e5:h | }
}

track lead_trk = lead -> synth.studio() -> [fx.gain()] -> master @ -6dB
"#;

fn compile(dir: &Path, src: &str) -> CompiledWorkspace {
    let path = dir.join("probe.mz");
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// The piece with its insert replaced by the fake plugin `bundle_id`.
fn with_fake_insert(ws: &mut CompiledWorkspace, bundle_id: &str) -> NodeId {
    let insert = ws.topology.tracks[0].insert_nodes[0];
    let dev = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.node_id == insert)
        .unwrap();
    dev.spec.category = DeviceCategory::ExternalPlugin;
    dev.plugin_bundle_id = Some(bundle_id.to_owned());
    insert
}

fn options(offline: bool) -> PrepareOptions {
    PrepareOptions {
        offline,
        plugin_loader: Some(fake_plugin_loader),
        ..Default::default()
    }
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

#[test]
fn a_plugin_restart_mid_render_reactivates_and_recompensates_latency() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = compile(dir.path(), PIECE);
    let insert = with_fake_insert(&mut ws, "test.render.restart");
    let plugin = FakePlugin::register("test.render.restart", 0);
    let mut prepared =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(true)).unwrap();
    assert!(prepared.warnings.is_empty(), "{:?}", prepared.warnings);
    let request = RenderRequest::full().stem_cache(StemCaching::Off);
    let before = prepared.render(&request).unwrap().master;
    assert_eq!(plugin.activations(), 1);
    assert_eq!(prepared.executor.total_latency_frames(), 0);

    // The plugin asks for a restart with a new latency once the render is
    // under way; the render notices at its next progress point.
    let asked = RefCell::new(false);
    let output = prepared
        .render_monitored(&request, &|progress| {
            if progress.frame > 0 && !asked.replace(true) {
                plugin.change_latency(96);
            }
            true
        })
        .unwrap();
    assert!(*asked.borrow());
    assert_eq!(plugin.activations(), 2, "the plugin was reactivated");
    assert!(!plugin.restart_pending());
    assert_eq!(prepared.executor.total_latency_frames(), 96);
    assert!(!prepared.restart_requested());
    // The reactivated plugin delays by 96 frames and the graph trims them:
    // the output stays on the timeline, sample for sample.
    assert_eq!(bits(&output.master.0), bits(&before.0));
    assert_eq!(bits(&output.master.1), bits(&before.1));
    let _ = insert;
}

/// A plugin that reports one latency at activation and announces its real
/// one from `process` (as JUCE-wrapped CLAP plugins with offline oversampling
/// do) is not reactivated for it, which would put the first latency back and
/// never settle: its latency is read where it stands.
#[test]
fn a_latency_announced_while_processing_settles_without_reactivating() {
    let dir = tempfile::tempdir().unwrap();
    let request = RenderRequest::full().stem_cache(StemCaching::Off);

    let mut ws = compile(dir.path(), PIECE);
    with_fake_insert(&mut ws, "test.render.settled");
    FakePlugin::register("test.render.settled", 48);
    let mut reference =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(true)).unwrap();
    let reference = reference.render(&request).unwrap().master;

    let mut ws = compile(dir.path(), PIECE);
    with_fake_insert(&mut ws, "test.render.settling");
    let plugin = FakePlugin::register_settling("test.render.settling", 32, 48);
    let mut prepared =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(true)).unwrap();
    // Settled on a silent block while preparing, before any render.
    assert_eq!(prepared.executor.total_latency_frames(), 48);
    assert!(!prepared.restart_requested());
    let output = prepared.render(&request).unwrap();
    assert_eq!(plugin.activations(), 1);
    assert_eq!(bits(&output.master.0), bits(&reference.0));
    assert_eq!(bits(&output.master.1), bits(&reference.1));

    // Announced mid-render, the latency is read and the render starts over:
    // the plugin is not reactivated and the render is not taken as cancelled.
    let asked = RefCell::new(false);
    let output = prepared
        .render_monitored(&request, &|progress| {
            if progress.frame > 0 && !asked.replace(true) {
                plugin.announce_latency();
            }
            true
        })
        .unwrap();
    assert!(*asked.borrow());
    assert_eq!(plugin.activations(), 1, "the plugin was not reactivated");
    assert!(!plugin.restart_pending());
    assert!(!prepared.restart_requested());
    assert_eq!(prepared.executor.total_latency_frames(), 48);
    assert_eq!(bits(&output.master.0), bits(&reference.0));
    assert_eq!(bits(&output.master.1), bits(&reference.1));

    // A restart it does ask for reactivates it, and it settles again.
    let asked = RefCell::new(false);
    let output = prepared
        .render_monitored(&request, &|progress| {
            if progress.frame > 0 && !asked.replace(true) {
                plugin.change_latency(16);
            }
            true
        })
        .unwrap();
    assert_eq!(plugin.activations(), 2);
    assert!(!prepared.restart_requested());
    assert_eq!(prepared.executor.total_latency_frames(), 48);
    assert_eq!(bits(&output.master.0), bits(&reference.0));
    assert_eq!(bits(&output.master.1), bits(&reference.1));

    // A live block loop that hands its kernel over for an announcement gets
    // the same kernel back.
    let mut ws = compile(dir.path(), PIECE);
    let insert = with_fake_insert(&mut ws, "test.render.settling_live");
    let plugin = FakePlugin::register_settling("test.render.settling_live", 32, 48);
    let prepared =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(false)).unwrap();
    let (mut live, mut plugins) = prepared.into_live();
    assert_eq!(live.executor.total_latency_frames(), 48);
    plugin.announce_latency();
    let old = live
        .executor
        .replace_kernel(insert, Box::new(GainKernel::new(insert, 1.0)))
        .unwrap();
    let same = plugins.restart(insert, old).unwrap();
    assert_eq!(same.latency_frames(), 48);
    assert_eq!(plugin.activations(), 1);
    assert!(!plugin.restart_pending());
    drop(live.executor.replace_kernel(insert, same).unwrap());
    assert!(live.executor.refresh_latency().is_none());
    drop(live);
    drop(plugins);
}

#[test]
fn live_plugins_restart_a_kernel_the_block_loop_took_out_of_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = compile(dir.path(), PIECE);
    let insert = with_fake_insert(&mut ws, "test.render.live_restart");
    let plugin = FakePlugin::register("test.render.live_restart", 16);
    let prepared =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(false)).unwrap();
    let (mut live, mut plugins) = prepared.into_live();
    assert!(!plugins.is_empty());
    assert_eq!(live.restart_signals.len(), 1);
    let (node, flag) = live.restart_signals[0].clone();
    assert_eq!(node, insert);
    assert_eq!(live.executor.total_latency_frames(), 16);

    // A kernel the host has no pending request for comes back unchanged.
    let old = live
        .executor
        .replace_kernel(node, Box::new(GainKernel::new(node, 1.0)))
        .unwrap();
    let same = plugins.restart(node, old).unwrap();
    assert_eq!(plugin.activations(), 1);
    drop(live.executor.replace_kernel(node, same).unwrap());

    plugin.change_latency(40);
    assert!(flag.load(std::sync::atomic::Ordering::Acquire));
    let old = live
        .executor
        .replace_kernel(node, Box::new(GainKernel::new(node, 1.0)))
        .unwrap();
    let new = plugins.restart(node, old).unwrap();
    assert_eq!(new.latency_frames(), 40);
    drop(live.executor.replace_kernel(node, new).unwrap());
    let change = live.executor.refresh_latency().expect("latency changed");
    assert_eq!((change.from_frames, change.to_frames), (16, 40));
    assert_eq!(live.executor.total_latency_frames(), 40);
    assert_eq!(plugin.activations(), 2);
    assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
    drop(live);
    drop(plugins);
}

#[test]
fn progress_reports_do_not_change_the_audio_and_can_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), PIECE);
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap();
    let request = RenderRequest::full().stems(Selection::All);
    let plain = prepared.render(&request).unwrap();
    let seen = RefCell::new(Vec::new());
    let monitored = prepared
        .render_monitored(&request, &|progress| {
            seen.borrow_mut().push(progress);
            true
        })
        .unwrap();
    assert_eq!(bits(&monitored.master.0), bits(&plain.master.0));
    assert_eq!(
        bits(&monitored.stems["lead_trk"].1),
        bits(&plain.stems["lead_trk"].1)
    );
    let seen = seen.into_inner();
    assert!(seen.len() >= 3, "{seen:?}");
    assert!(seen.windows(2).all(|w| w[0].frame <= w[1].frame));
    let last = seen.last().unwrap();
    assert_eq!(last.frame, 192_000 + monitored.tail_frames);
    assert!(last.fraction() > 0.9);

    let error = prepared
        .render_monitored(&request, &|progress| progress.frame < 70_000)
        .unwrap_err();
    assert!(matches!(error, RenderError::Cancelled), "{error}");
    assert_eq!(error.code(), "E0531");
}

#[test]
fn a_span_render_is_the_window_of_the_full_render_or_a_labelled_preview() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), PIECE);
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap();
    let full = prepared.render(&RenderRequest::full()).unwrap().master;
    let span = |mode| RenderRequest {
        scope: RenderScope::Span {
            frames: 50_000..150_000,
            mode,
        },
        checkpoints: Checkpoints::Dir(dir.path().join("checkpoints")),
        ..RenderRequest::full()
    };
    let exact = prepared.render(&span(SectionMode::Exact)).unwrap();
    assert_eq!(exact.master.0.len(), 100_000);
    assert_eq!(exact.tail_frames, 0);
    assert_eq!(bits(&exact.master.0), bits(&full.0[50_000..150_000]));
    assert!(matches!(exact.exactness, Exactness::Exact { .. }));
    let preview = prepared.render(&span(SectionMode::Preview)).unwrap();
    assert!(matches!(preview.exactness, Exactness::Preview { .. }));
    let bad = RenderRequest {
        scope: RenderScope::Span {
            frames: std::ops::Range { start: 10, end: 5 },
            mode: SectionMode::Exact,
        },
        ..RenderRequest::full()
    };
    assert!(matches!(
        prepared.render(&bad),
        Err(RenderError::Render(GraphError::InvalidRange { .. }))
    ));
}

#[test]
fn external_automation_resolves_against_the_loaded_plugin_before_scheduling() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = compile(dir.path(), PIECE);
    let insert = with_fake_insert(&mut ws, "test.render.automation");
    FakePlugin::register("test.render.automation", 0);
    let mut topology = ensure_renderable_topology(&ws);
    // What the compiler emits for `automate <track>.<plugin>.<param> = ...`.
    topology.automations.push(AutomationSegment {
        target_node: insert,
        node_path: "lead_trk.plug.Breath".into(),
        param: UNRESOLVED_EXTERNAL_PARAM,
        span: TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(muz_types::CANONICAL_PPQ * 4),
        },
        from_value: 0.0,
        to_value: 1.0,
        smooth: false,
        waypoints: Vec::new(),
    });
    let prepared = PreparedRender::prepare(&ws, topology, &options(true)).unwrap();
    let mut events = Vec::new();
    prepared
        .schedule
        .events_for_block(insert, 0, DEFAULT_SAMPLE_RATE * 2, &mut events);
    let params: Vec<ParamIdx> = events
        .iter()
        .filter_map(|e| match e.kind {
            muz_types::GestureKind::ParamSet { param, .. }
            | muz_types::GestureKind::ParamLinearRamp { param, .. } => Some(param),
            _ => None,
        })
        .collect();
    assert!(!params.is_empty(), "the automation segment is scheduled");
    assert!(
        params.iter().all(|p| *p == ParamIdx(0)),
        "scheduled automation carries the resolved parameter: {params:?}"
    );
}

#[test]
fn a_part_that_cannot_be_performed_fails_unless_the_caller_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    let src = PIECE.replace(
        "track lead_trk",
        "part bass : Mono {\n  score { | c2:w | g2:w | }\n}\ntrack bass_trk = bass -> synth.studio() -> master\ntrack lead_trk",
    );
    let mut ws = compile(dir.path(), &src);
    // A chord degree in a piece without harmony cannot be performed.
    for ev in &mut std::sync::Arc::make_mut(ws.parts.get_mut("bass").unwrap())
        .score
        .events
    {
        let muz_score::ScoreEvent::Voicing { tones, .. } = ev;
        for tone in tones {
            tone.pitch = muz_score::PitchSpec::ChordDegree {
                degree: 0,
                octave: 2,
            };
        }
    }
    let topology = ensure_renderable_topology(&ws);
    let error = PreparedRender::prepare(&ws, topology.clone(), &PrepareOptions::default())
        .err()
        .expect("a missing part is not handed back as the piece");
    assert!(matches!(&error, RenderError::Perform { part, .. } if part == "bass"));
    assert_eq!(error.code(), "E0520");

    let skip = PrepareOptions {
        perform_failures: PerformFailures::Skip,
        ..Default::default()
    };
    let mut prepared = PreparedRender::prepare(&ws, topology, &skip).unwrap();
    let warning = prepared
        .warnings
        .iter()
        .find(|w| matches!(w, RenderWarning::PartNotPerformed { .. }))
        .expect("the skipped part is reported");
    assert_eq!(warning.code(), "W0367");
    assert!(warning.to_string().contains("track `bass_trk` is silent"));
    let output = prepared
        .render(&RenderRequest::full().stems(Selection::All))
        .unwrap();
    assert!(output.stems["lead_trk"].0.iter().any(|s| s.abs() > 1e-3));
    assert!(output.stems["bass_trk"].0.iter().all(|s| *s == 0.0));
}

#[test]
fn plugin_stem_replays_priming_audio_into_downstream_effects() {
    let dir = tempfile::tempdir().unwrap();
    let src = PIECE.replace(
        "[fx.gain()]",
        "[fx.gain(), fx.delay(time = 1beats, mix = 1, feedback = 0), fx.limiter(lookahead_ms = 5ms)]",
    );
    let mut ws = compile(dir.path(), &src);
    let id = "test.render.priming";
    with_fake_insert(&mut ws, id);
    FakePlugin::register(id, 317).prime_with(0.00001);
    let mut prepared =
        PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options(true)).unwrap();
    let request = RenderRequest {
        receipt: true,
        ..RenderRequest::full().stem_cache(StemCaching::Dir(dir.path().join("stems")))
    };
    let cold = prepared.render(&request).unwrap();
    // Only the processor's priming output reaches the wet delay before beat two.
    assert!(cold.master.0[23_700..24_000].iter().any(|x| x.abs() > 1e-7));
    let warm = prepared.render(&request).unwrap();
    let fresh = prepared.render(&request.fresh_stem_cache(true)).unwrap();
    let fill = cold.receipt.unwrap();
    let hit = warm.receipt.unwrap();
    let stored = fill
        .cache
        .values()
        .find(|d| d.action == "render_stored")
        .unwrap();
    let played = hit.cache.values().find(|d| d.lookup == "hit").unwrap();
    assert_eq!(stored.key, played.key);
    assert!(stored.pcm_sha256.is_some());
    assert_eq!(stored.pcm_sha256, played.pcm_sha256);
    assert_eq!(fill.pcm_sha256, hit.pcm_sha256);
    assert_eq!(fill.pcm_sha256, fresh.receipt.unwrap().pcm_sha256);
    assert_eq!(cold.master, warm.master);
}
