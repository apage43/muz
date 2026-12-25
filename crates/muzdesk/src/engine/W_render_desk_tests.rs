//! The desk's offline renders and its live loader go through muz-render: one
//! topology (no kit-as-drums guess), exact spans, the shared tail, progress and
//! cancellation, and hosted-plugin restarts polled at block boundaries.

use super::*;
use muz_render::testing::{FakePlugin, fake_plugin_loader};

const PIECE: &str = r#"piece desk_render_probe
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.5s

part lead : Poly {
  score { | c4:q e4:q g4~:h | g4:q a4:q c5:h | }
}
part bass : Mono {
  score { | c2:w | g2:w | }
}

track lead_trk = lead -> synth.studio() -> [fx.gain()] -> master @ -6dB
track bass_trk = bass -> synth.studio() -> master @ -6dB
"#;

fn workspace() -> CompiledWorkspace {
    compile_source_str("desk_render_probe.mz", PIECE).expect("probe piece compiles")
}

fn reference(ws: &CompiledWorkspace) -> muz_render::RenderOutput {
    let mut prepared = PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap();
    prepared
        .render(&RenderRequest::full().stems(Selection::All))
        .unwrap()
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

fn clip_channel(clip: &BounceClip, channel: usize) -> Vec<u32> {
    clip.frames.iter().map(|f| f[channel].to_bits()).collect()
}

#[test]
fn W_render_desk_bounce_freeze_and_span_match_the_shared_pipeline() {
    let ws = workspace();
    let full = reference(&ws);
    let cancel = AtomicBool::new(false);
    let progress = AtomicU8::new(0);

    let bounce =
        render_piece_bounce_offline("probe", &ws, DEFAULT_SAMPLE_RATE, &cancel, &progress).unwrap();
    assert_eq!(progress.load(Ordering::Relaxed), 100);
    assert_eq!(clip_channel(&bounce, 0), bits(&full.master.0));
    assert_eq!(clip_channel(&bounce, 1), bits(&full.master.1));

    // A frozen stem is the track's stem of the full render, tail included.
    let stem = render_track_stem_offline(&ws, "bass_trk", DEFAULT_SAMPLE_RATE, &cancel, &progress)
        .unwrap();
    assert_eq!(bits(&stem.0), bits(&full.stems["bass_trk"].0));
    assert_eq!(bits(&stem.1), bits(&full.stems["bass_trk"].1));

    // An A/B span starting in bar 2 hears the note tied over the bar line: it is
    // the exact window of the full render, not a cold start.
    let span = TickSpan {
        start: ScoreTick(CANONICAL_PPQ * 4),
        end: ScoreTick(CANONICAL_PPQ * 6),
    };
    let clip = render_workspace_span_clip("span", &ws, span, DEFAULT_SAMPLE_RATE).unwrap();
    assert_eq!(clip.frames.len(), 48_000);
    assert_eq!(
        clip_channel(&clip, 0),
        bits(&full.master.0[96_000..144_000])
    );

    // Cancelling stops the render with a typed error.
    cancel.store(true, Ordering::Relaxed);
    let err = render_piece_bounce_offline("probe", &ws, DEFAULT_SAMPLE_RATE, &cancel, &progress)
        .expect_err("a cancelled render is not handed back");
    assert!(
        matches!(
            err.downcast_ref::<RenderError>(),
            Some(RenderError::Cancelled)
        ),
        "{err:#}"
    );
}

#[test]
fn W_render_desk_trackless_parts_never_guess_drums_from_their_names() {
    let src = "piece trackless\nmeter 4/4\ntempo 120bpm\nform a:1\npart kit_hits : Poly { score { | c4:q d4:q e4:q f4:q | } }\npart drum_fill : Poly { score { | g4:h a4:h | } }\n";
    let ws = compile_source_str("trackless.mz", src).unwrap();
    let topo = ensure_renderable_topology(&ws);
    for track in &topo.tracks {
        let node = track.instrument_node.unwrap();
        let dev = topo.devices.iter().find(|d| d.node_id == node).unwrap();
        assert_eq!(dev.spec.type_id, "synth.studio", "{}", track.track_id);
    }
    let cancel = AtomicBool::new(false);
    let progress = AtomicU8::new(0);
    let bounce =
        render_piece_bounce_offline("t", &ws, DEFAULT_SAMPLE_RATE, &cancel, &progress).unwrap();
    // An open-ended tail runs until every captured output is quiet, so compare
    // against a master-only render.
    let master = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap()
    .render(&RenderRequest::full())
    .unwrap()
    .master;
    assert_eq!(clip_channel(&bounce, 0), bits(&master.0));
}

/// The probe with its `lead_trk` insert hosted as the fake plugin `bundle_id`.
fn workspace_with_fake_insert(bundle_id: &str) -> CompiledWorkspace {
    let mut ws = workspace();
    let insert = ws.topology.tracks[0].insert_nodes[0];
    let dev = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.node_id == insert)
        .unwrap();
    dev.spec.category = DeviceCategory::ExternalPlugin;
    dev.plugin_bundle_id = Some(bundle_id.to_owned());
    ws
}

#[test]
fn W_render_desk_live_loop_restarts_a_plugin_that_asks_and_keeps_playing() {
    let plugin = FakePlugin::register("test.desk.live_restart", 0);
    let ws = workspace_with_fake_insert("test.desk.live_restart");
    let engine = EngineHandle::start_with(
        ws,
        ScoreTick::ZERO,
        true,
        true,
        None,
        Some(fake_plugin_loader),
    )
    .expect("start silent engine");
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    assert_eq!(plugin.activations(), 1);
    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::Play);

    plugin.change_latency(48);
    let deadline = Instant::now() + Duration::from_secs(10);
    while (plugin.activations() < 2 || plugin.restart_pending()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        plugin.activations(),
        2,
        "the block loop had the plugin reactivated"
    );
    assert!(!plugin.restart_pending());

    // The engine keeps rendering with the reactivated plugin, and restarts once.
    let before = engine.telemetry().current_frame;
    let seq = engine.telemetry_seq();
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.telemetry_seq() < seq + 20 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let after = engine.telemetry();
    let error = engine.take_error();
    engine.shutdown();
    assert!(
        engine.telemetry_seq() >= seq + 20,
        "the engine kept rendering"
    );
    assert!(after.playing != 0);
    assert_ne!(after.current_frame, before);
    assert_eq!(error, None);
    assert_eq!(plugin.activations(), 2);
}

/// A/B clips and bounces are auditions: when the configured external vocal backend
/// fails they keep sounding with the built-in voice (and report it), where `mz render`
/// fails. The piece's own `vocals.json` names a backend that always fails, so the test
/// does not depend on the machine's vocal configuration.
#[test]
fn W_render_desk_auditions_fall_back_to_the_builtin_voice_when_the_backend_fails() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("vocals.json"),
        r#"{ "default_backend": "broken", "backends": { "broken": { "command": ["/bin/false"] } } }"#,
    )
    .unwrap();
    let piece = dir.path().join("sung.mz");
    std::fs::write(
        &piece,
        "piece sung\nmeter 4/4\ntempo 120bpm\nform verse:1\n\
         part lead_vox in verse#1 : Vocal(voice = \"alto\", mode = Melody) {\n  \
         score { | c5:h e5:h | }\n  lyrics \"hold on\"\n}\n\
         track vocal = lead_vox -> vocal.synth() -> master\n",
    )
    .unwrap();
    let ws = muz_score::compile_target(&piece).unwrap();

    let strict = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    );
    assert!(
        matches!(strict, Err(RenderError::Vocal { ref part, .. }) if part == "lead_vox"),
        "the strict render must fail: {:?}",
        strict.err()
    );

    let span = ws.topology.spine.sections[0].span;
    let clip = render_workspace_span_clip("sung", &ws, span, DEFAULT_SAMPLE_RATE)
        .expect("an audition falls back to the built-in voice");
    let peak = clip
        .frames
        .iter()
        .fold(0.0_f32, |acc, f| acc.max(f[0].abs()));
    assert!(peak > 1e-3, "the built-in voice sings: peak {peak}");
}

/// Playing publishes the events a plugin lost, apart from engine errors.
#[test]
fn W_render_desk_playing_reports_lost_plugin_events() {
    let id = "test.desk.lost_events";
    let plugin = FakePlugin::register(id, 0);
    let engine = EngineHandle::start_with(
        workspace_with_fake_insert(id),
        ScoreTick::ZERO,
        true,
        true,
        None,
        Some(fake_plugin_loader),
    )
    .unwrap();
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    plugin.lose_events(7);
    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::Play);
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.lost_events().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let lost = engine.lost_events();
    let error = engine.take_error();
    engine.shutdown();
    assert_eq!(lost["lead_trk.gain"].count, 7);
    assert_eq!(error, None);
}

#[test]
fn W_render_desk_loader_owns_floating_editors_and_stopped_state() {
    let id = "test.desk.local_editor";
    let plugin = FakePlugin::register(id, 0);
    let ws = workspace_with_fake_insert(id);
    let track = &ws.topology.tracks[0];
    let node = track.insert_nodes[0];
    let native = track.instrument_node.unwrap();
    let engine = EngineHandle::start_with(
        ws,
        ScoreTick::ZERO,
        true,
        false,
        None,
        Some(fake_plugin_loader),
    )
    .unwrap();
    let wait = |condition: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "loader callback did not run");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(engine.wait_until_ready(Duration::from_secs(10)));
    assert!(engine.capture_plugin(native).is_err());
    assert!(engine.plugin_editor(native, true).is_err());

    engine.send(EngineCmd::SetLooping(true));
    engine.send(EngineCmd::Play);
    engine.plugin_editor(node, true).unwrap();
    assert!(plugin.editor_visible());
    assert_eq!(engine.dirty_plugins(), BTreeSet::from([node]));
    assert!(engine.capture_plugin(node).is_err());
    assert!(engine.restore_plugin(node, vec![1]).is_err());
    engine.send(EngineCmd::Pause);
    assert!(
        engine
            .capture_plugin(node)
            .unwrap_err()
            .to_string()
            .contains("editor")
    );
    plugin.close_window();
    wait(&|| !plugin.editor_visible());
    engine.plugin_editor(node, false).unwrap();

    let bytes = vec![0, 255, 31, 0];
    engine.restore_plugin(node, bytes.clone()).unwrap();
    assert_eq!(engine.capture_plugin(node).unwrap(), bytes);
    assert!(engine.dirty_plugins().is_empty());
    plugin.mark_dirty();
    wait(&|| engine.dirty_plugins().contains(&node));
    plugin.disable_state();
    let error = engine.capture_plugin(node).unwrap_err();
    assert!(
        error.to_string().contains("does not support state"),
        "{error}"
    );
    assert!(engine.restore_plugin(node, bytes).is_err());
    assert!(engine.dirty_plugins().contains(&node));

    engine.plugin_editor(node, true).unwrap();
    assert!(plugin.editor_visible());
    engine.shutdown();
    drop(engine);
    assert!(!plugin.editor_visible());
}
