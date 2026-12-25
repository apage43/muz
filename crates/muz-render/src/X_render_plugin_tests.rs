//! External plugins are never replaced (DESIGN 33): a plugin that is not
//! installed, fails to load, fails to activate or crashes fails the render
//! with a typed [`RenderError::Plugin`]. Hosted out of process
//! ([`PluginHosting::Isolated`]), a crashing plugin takes only its host
//! process down. The isolated hosts here are this test binary re-run as the
//! child ([`child_host`]).

use super::*;
use crate::testing::{FakePlugin, fake_plugin_loader};
use muz_plugins::{IsolationError, PluginError, serve_plugin_host_stdio};
use muz_score::{CompiledWorkspace, compile_target};
use muz_types::NodeId;
use std::path::Path;
use std::process::Command;

const CHILD_MODE_ENV: &str = "MZ_X_RENDER_PLUGIN_CHILD";
const BUNDLE: &str = "test.x_render.isolated";

const PIECE: &str = r#"piece plugin_probe
meter 4/4
tempo 120bpm
form a:1

part p : Mono {
  score { | c4:h e4:h | }
}
track t = p -> synth.studio() -> [fx.gain()] -> master
"#;

/// The probe piece with its insert turned into an external plugin whose
/// module is `module` (and, when it exists, the bundle the test doubles
/// answer to).
fn piece_with_plugin_insert(dir: &Path, module: &Path) -> CompiledWorkspace {
    let path = dir.join("plugin_probe.mz");
    std::fs::write(&path, PIECE).unwrap();
    let mut ws = compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"));
    let insert = ws.topology.tracks[0].insert_nodes[0];
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.node_id == insert)
        .unwrap();
    device.spec.category = muz_types::DeviceCategory::ExternalPlugin;
    device.plugin_bundle_id = Some(BUNDLE.to_owned());
    device.asset_path = Some(module.to_string_lossy().into_owned());
    ws
}

/// A module file that exists, so the plugin counts as installed; the child
/// host serves the test double instead of loading it.
fn installed_module(dir: &Path) -> std::path::PathBuf {
    let module = dir.join("Fake.clap");
    std::fs::write(&module, b"").unwrap();
    module
}

/// The isolated plugin host. Does nothing unless started by a launcher below.
#[test]
fn child_host() {
    let Some(mode) = std::env::var_os(CHILD_MODE_ENV) else {
        return;
    };
    let served = serve_plugin_host_stdio(|host, device| {
        let plugin = FakePlugin::register(BUNDLE, 0);
        if mode == "crash" {
            plugin.crash_while_rendering();
        }
        let controller = fake_plugin_loader(device).ok_or(PluginError::MissingPluginReference)?;
        Ok(host.attach(controller)?)
    });
    std::process::exit(i32::from(served.is_err()));
}

fn child(mode: &str) -> std::io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--exact",
            "X_render_plugin_tests::child_host",
            "--test-threads=1",
        ])
        .env(CHILD_MODE_ENV, mode);
    Ok(command)
}

fn working_host() -> std::io::Result<Command> {
    child("ok")
}

fn crashing_host() -> std::io::Result<Command> {
    child("crash")
}

fn unfindable_host() -> std::io::Result<Command> {
    Err(std::io::ErrorKind::NotFound.into())
}

/// A host program that cannot be found fails the render; nothing else is
/// started in its place.
#[test]
fn a_plugin_host_that_cannot_be_found_fails_preparing() {
    let dir = tempfile::tempdir().unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &installed_module(dir.path()));
    let error = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &isolated(unfindable_host),
    )
    .err()
    .expect("an unfindable plugin host must fail the render");
    assert_eq!(error.code(), "E0532", "{error}");
    assert!(
        matches!(
            &error,
            RenderError::Plugin {
                failure: PluginFailure::HostCommand(_),
                ..
            }
        ),
        "{error:?}"
    );
    assert!(!error.is_missing_external_asset());
}

fn isolated(command: PluginHostCommand) -> PrepareOptions {
    PrepareOptions {
        plugin_hosting: PluginHosting::Isolated(command),
        ..Default::default()
    }
}

fn no_cache() -> RenderRequest {
    RenderRequest::full().stem_cache(StemCaching::Off)
}

#[test]
fn a_plugin_that_is_not_installed_fails_preparing_instead_of_being_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("Missing.clap");
    let ws = piece_with_plugin_insert(dir.path(), &missing);
    for options in [PrepareOptions::default(), isolated(working_host)] {
        let Err(error) = PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &options)
        else {
            panic!("a missing plugin must fail the render ({options:?})");
        };
        assert_eq!(error.code(), "E0532", "{error}");
        assert!(error.is_missing_external_asset(), "{error:?}");
        let RenderError::Plugin {
            node,
            failure: PluginFailure::Load(PluginError::ModuleMissing { path }),
            ..
        } = &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(node, "t.gain");
        assert_eq!(path, &missing);
        assert!(error.to_string().contains("not installed"), "{error}");
    }
}

#[test]
fn an_unknown_plugin_alias_as_the_instrument_fails_preparing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alias.mz");
    std::fs::write(
        &path,
        r#"piece alias_probe
meter 4/4
tempo 120bpm
form a:1

part p : Mono {
  score { | c4:w | }
}
track u = p -> plugin("x_render_no_such_plugin_alias_7f3a") -> master
"#,
    )
    .unwrap();
    let ws = compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"));
    let error = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .err()
    .expect("an unknown alias must fail the render");
    assert!(
        matches!(
            &error,
            RenderError::Plugin {
                failure: PluginFailure::Load(PluginError::UnknownAlias { reference, .. }),
                ..
            } if reference == "x_render_no_such_plugin_alias_7f3a"
        ),
        "{error:?}"
    );
    assert!(error.is_missing_external_asset());
}

#[test]
fn a_plugin_that_fails_to_activate_fails_preparing() {
    let dir = tempfile::tempdir().unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &installed_module(dir.path()));
    // A bundle of its own: tests run in parallel and share the registry.
    let mut ws = ws;
    for device in &mut std::sync::Arc::make_mut(&mut ws.topology).devices {
        if device.plugin_bundle_id.is_some() {
            device.plugin_bundle_id = Some("test.x_render.refuses".to_owned());
        }
    }
    let plugin = FakePlugin::register("test.x_render.refuses", 0);
    plugin.refuse_activation();
    let error = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .err()
    .expect("a plugin that cannot activate must fail the render");
    assert!(
        matches!(
            &error,
            RenderError::Plugin {
                failure: PluginFailure::Activate(muz_plugins::HostError::ActivateFailed),
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn an_isolated_plugin_renders_what_the_same_plugin_renders_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &installed_module(dir.path()));
    FakePlugin::register(BUNDLE, 0);
    let mut local = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .unwrap();
    let expected = local.render(&no_cache()).unwrap().master;

    let mut remote = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &isolated(working_host),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let output = remote.render(&no_cache()).unwrap_or_else(|e| panic!("{e}"));
    assert!(output.master.0.iter().any(|s| s.abs() > 1e-3));
    assert_eq!(output.master, expected);
}

#[test]
fn a_crashing_isolated_plugin_fails_the_render_and_leaves_the_caller_running() {
    let dir = tempfile::tempdir().unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &installed_module(dir.path()));
    // It crashes in the first block it processes: the silent one that
    // settles its latency while preparing.
    let error = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &isolated(crashing_host),
    )
    .err()
    .expect("a plugin that crashes must fail the render");
    assert_eq!(error.code(), "E0532", "{error}");
    let RenderError::Plugin {
        node,
        reference,
        failure: PluginFailure::Isolated(failure),
    } = &error
    else {
        panic!("{error:?}");
    };
    assert_eq!(node, "t.gain");
    assert_eq!(reference, BUNDLE);
    use std::os::unix::process::ExitStatusExt;
    assert!(
        matches!(
            &**failure,
            IsolationError::Crashed { status: Some(status), .. }
                if status.signal() == Some(libc_sigabrt())
        ),
        "{failure:?}"
    );
    assert!(
        error.to_string().contains("isolated plugin host"),
        "{error}"
    );
}

/// `SIGABRT` without a libc dependency (6 on every Unix this runs on).
fn libc_sigabrt() -> i32 {
    6
}

#[test]
fn opaque_inputs_identify_binary_and_state_bytes_even_with_unchanged_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let module = dir.path().join("probe.clap");
    let state = dir.path().join("probe.state");
    std::fs::write(&module, b"binary-1").unwrap();
    std::fs::write(&state, b"state-1").unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &module);
    let mut dev = ws
        .topology
        .devices
        .iter()
        .find(|d| d.is_external_plugin())
        .unwrap()
        .clone();
    dev.extra
        .get_or_insert_with(Default::default)
        .plugin_state_path = Some(state.to_string_lossy().into_owned());
    let key = |rate, offline| muz_plugins::plugin_input_fingerprint(&dev, rate, offline);
    let before = key(48000, true);
    assert_eq!(before, key(48000, true));
    assert_ne!(before, key(96000, true));
    assert_ne!(before, key(48000, false));
    for (file, bytes) in [
        (&module, b"binary-2".as_slice()),
        (&state, b"state-2".as_slice()),
    ] {
        let original = std::fs::read(file).unwrap();
        let modified = std::fs::metadata(file).unwrap().modified().unwrap();
        std::fs::write(file, bytes).unwrap();
        std::fs::File::open(file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_ne!(before, key(48000, true), "{}", file.display());
        std::fs::write(file, original).unwrap();
        assert_eq!(before, key(48000, true));
    }
}

#[test]
fn receipt_separates_full_plugin_prepass_from_the_requested_interval() {
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    let ws = piece_with_plugin_insert(dir.path(), &installed_module(dir.path()));
    FakePlugin::register(BUNDLE, 0);
    let mut render = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .unwrap();
    let request = RenderRequest {
        receipt: true,
        scope: RenderScope::Span {
            frames: 48000..72000,
            mode: SectionMode::Exact,
        },
        ..RenderRequest::full()
            .stem_cache(StemCaching::Dir(dir.path().join("stems")))
            .checkpoints(Checkpoints::Off)
    };
    let events = Mutex::new(Vec::new());
    let watch = |p: RenderProgress| {
        events.lock().unwrap().push(p);
        true
    };
    // A preview starts cold: it does not run the piece to fill the stem cache.
    let preview = RenderRequest {
        scope: RenderScope::Span {
            frames: 48000..72000,
            mode: SectionMode::Preview,
        },
        ..request.clone()
    };
    let preview = render.render_monitored(&preview, &watch).unwrap();
    assert!(events.lock().unwrap().drain(..).all(|p| !p.prepass));
    assert_eq!(preview.exactness, Exactness::Preview { from_frame: 0 });
    let first = render.render_monitored(&request, &watch).unwrap();
    let mut frames = events.lock().unwrap();
    assert!(
        frames
            .iter()
            .any(|p| p.prepass && p.frame > 72000 && p.last_frame >= 96000)
    );
    assert!(frames.iter().any(|p| !p.prepass && p.last_frame == 72000));
    frames.clear();
    drop(frames);
    let cold = first.receipt.unwrap();
    let d = cold
        .cache
        .values()
        .find(|d| d.kind == "plugin_stem")
        .unwrap();
    assert_eq!(d.lookup, "no_matching_key");
    assert_eq!(d.action, "full_prepass_stored");
    assert!(
        cold.resources
            .iter()
            .any(|r| r.kind == "plugin_and_state" && r.fingerprint.is_some())
    );
    let warm = render.render_monitored(&request, &watch).unwrap();
    assert!(events.lock().unwrap().iter().all(|p| !p.prepass));
    let hit = warm.receipt.unwrap();
    assert!(hit.cache.values().any(|d| d.lookup == "hit"));
    assert_eq!(hit.pcm_sha256, cold.pcm_sha256);
    assert_eq!(warm.master, first.master);
    let fresh = render.render(&request.fresh_stem_cache(true)).unwrap();
    assert!(
        fresh
            .receipt
            .unwrap()
            .cache
            .values()
            .any(|d| d.lookup == "fresh")
    );
    assert_eq!(fresh.master, first.master);
}

/// Four bars at 240 bpm. `keys` plays an external synth; `glue` and `air` are
/// buses with an external effect each, `glue`'s keyed by `kick`.
const PLUGIN_SYNTH_AND_BUSES: &str = r#"piece plugin_buses
meter 4/4
tempo 240bpm
form a:1 b:1 c:1 d:1
tail 0.5s

part chords : Mono { score { | c4:w | e4:h g4~:h | g4:h c4:h | e4:w | } }
part line : Mono { score { | c3:q d3:q e3:q g3:q | c3:w | d3:h e3:h | c3:w | } }
part pulse : Mono { score { | c2:q c2:q c2:q c2:q | c2:w | c2:h c2:h | c2:w | } }

bus glue = [fx.comp(sidechain = kick @ -6dB), fx.reverb()] -> master
bus air = [fx.gain(), fx.delay()] -> master
track keys = chords -> synth.studio() -> [fx.chorus()] -> glue
track bass = line -> synth.studio() -> air
track kick = pulse -> synth.studio() -> master
automate bass.instrument.cutoff = curve([[0beats, 400], [16beats, 4000]], "linear")
"#;

/// Compiles `src`, turns the `keys` synth and the first effect of each bus
/// into fake plugins, and prepares it. Returns the plugin nodes too:
/// the synth, `glue`'s effect and `air`'s effect.
fn prepare_plugin_buses(dir: &Path, src: &str) -> (PreparedRender, [NodeId; 3]) {
    const PLUGIN: &str = "test.x_render.buses";
    let path = dir.join("plugin_buses.mz");
    std::fs::write(&path, src).unwrap();
    let mut ws = compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"));
    let topology = std::sync::Arc::make_mut(&mut ws.topology);
    let insert = |id: &str| {
        let bus = topology.buses.iter().find(|b| b.bus_id == id).unwrap();
        bus.insert_nodes[0]
    };
    let keys = topology.tracks.iter().find(|t| t.track_id == "keys");
    let nodes = [
        keys.unwrap().instrument_node.unwrap(),
        insert("glue"),
        insert("air"),
    ];
    FakePlugin::register(PLUGIN, 96);
    for device in &mut topology.devices {
        if nodes.contains(&device.node_id) {
            device.spec.category = muz_types::DeviceCategory::ExternalPlugin;
            device.spec.params.clear();
            device.param_values.clear();
            device.plugin_bundle_id = Some(PLUGIN.to_owned());
            device.asset_path = Some(installed_module(dir).to_string_lossy().into_owned());
        }
    }
    let prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    (prepared, nodes)
}

#[test]
fn repeated_exact_sections_restore_native_state_around_warm_plugin_stems() {
    let dir = tempfile::tempdir().unwrap();
    let prepare = || prepare_plugin_buses(dir.path(), PLUGIN_SYNTH_AND_BUSES).0;
    let full = prepare().render(&no_cache()).unwrap().master;
    let request = |frames: std::ops::Range<u64>| {
        RenderRequest {
            scope: RenderScope::Span {
                frames,
                mode: SectionMode::Exact,
            },
            ..RenderRequest::full()
        }
        .stem_cache(StemCaching::Dir(dir.path().join("stems")))
        .checkpoints(Checkpoints::Dir(dir.path().join("checkpoints")))
    };
    let (from, to) = (48_000 * 2 + 77, 48_000 * 3);
    // The first request prepares the plugin stems; every later one, from a new
    // preparation, starts at the checkpoint.
    for (attempt, expected) in [None, Some(from - from % 256), Some(from - from % 256)]
        .into_iter()
        .enumerate()
    {
        let mut prepared = prepare();
        let section = prepared.render(&request(from..to)).unwrap();
        assert!(
            section.warnings.is_empty(),
            "attempt {attempt}: {:?}",
            section.warnings
        );
        assert_eq!(
            section.exactness,
            Exactness::Exact {
                from_checkpoint: expected
            },
            "attempt {attempt}"
        );
        let range = from as usize..to as usize;
        assert!(section.master.0.iter().any(|s| s.abs() > 1e-3));
        assert_eq!(section.master.0, full.0[range.clone()], "attempt {attempt}");
        assert_eq!(section.master.1, full.1[range], "attempt {attempt}");
        // The same preparation can go back to rendering its plugins live.
        assert_eq!(prepared.render(&no_cache()).unwrap().master, full);
    }
}

#[test]
fn plugin_bus_stems_follow_their_automation_and_sidechain_only() {
    let dir = tempfile::tempdir().unwrap();
    let request = RenderRequest {
        scope: RenderScope::Span {
            frames: 48_000 * 2..48_000 * 3,
            mode: SectionMode::Exact,
        },
        ..RenderRequest::full()
    }
    .stem_cache(StemCaching::Dir(dir.path().join("stems")))
    .checkpoints(Checkpoints::Dir(dir.path().join("checkpoints")));
    let render = |name: &str, src: &str| {
        let (mut prepared, nodes) = prepare_plugin_buses(dir.path(), src);
        let cached = prepared.render(&request).unwrap().master;
        let hits = nodes.map(|node| prepared.last_stem_cache_hits.contains(&node));
        let live = prepared
            .render(&request.clone().stem_cache(StemCaching::Off))
            .unwrap()
            .master;
        assert_eq!(cached, live, "{name}");
        hits
    };
    let src = PLUGIN_SYNTH_AND_BUSES;
    assert_eq!(render("cold", src), [false; 3]);
    assert_eq!(render("warm", src), [true; 3]);
    // [synth, bus keyed by `kick`, bus fed by the automated `bass`]
    for (name, old, new, hits) in [
        ("automation", "4000]]", "2000]]", [true, true, false]),
        (
            "sidechain level",
            "kick @ -6dB",
            "kick @ -9dB",
            [true, false, true],
        ),
        (
            "sidechain notes",
            "| c2:h c2:h |",
            "| c2:h d2:h |",
            [true, false, true],
        ),
        (
            "after the bus effect",
            "fx.delay()",
            "fx.delay(mix = 0.4)",
            [true; 3],
        ),
    ] {
        let edited = src.replace(old, new);
        assert_ne!(edited, src, "{name}");
        assert_eq!(render(name, &edited), hits, "{name}");
    }
}

/// A piece whose lead plays on the fake plugin `id`, prepared.
fn prepared_on_plugin(dir: &std::path::Path, id: &str, src: &str) -> PreparedRender {
    let path = dir.join("piece.mz");
    std::fs::write(&path, src).unwrap();
    let mut ws = compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"));
    let node = ws.topology.tracks[0].instrument_node.unwrap();
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.node_id == node)
        .unwrap();
    device.spec.category = muz_types::DeviceCategory::ExternalPlugin;
    device.spec.type_id = format!("clap:{id}");
    device.plugin_bundle_id = Some(id.to_owned());
    device.asset_path = Some(installed_module(dir).to_string_lossy().into_owned());
    PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn preview(frames: std::ops::Range<u64>) -> RenderRequest {
    RenderRequest {
        scope: RenderScope::Span {
            frames,
            mode: SectionMode::Preview,
        },
        ..no_cache()
    }
}

/// The largest move between two tunings, in semitones.
fn largest_step(tunings: &[f32]) -> f32 {
    tunings
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

#[test]
fn a_long_tuning_curve_is_sent_to_a_plugin_instrument_without_steps() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.long_curve";
    let plugin = FakePlugin::register(id, 0);
    // Four bars at 240 bpm, bent up a fifth and back. The part's articulation
    // sounds 92 % of them: 3.68 s, or 176,640 frames.
    let mut prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece long_curve
meter 4/4
tempo 240bpm
form a:4
tail 0.1s

part lead : Mono = seq([
  note(C4, 16beats).express({ tuning: [[0, 0], [0.5, 7], [1, 0]] })
])
track keys = lead -> synth.studio() -> master
"#,
    );
    plugin.take_tunings();
    prepared.render(&no_cache()).unwrap();
    let tunings = plugin.take_tunings();
    // The start, and a point every 64 frames.
    assert_eq!(tunings.len(), 1 + 176_640 / 64);
    let peak = tunings.iter().fold(0.0_f32, |a, &t| a.max(t));
    assert!((peak - 7.0).abs() < 1e-3, "{peak}");
    let step = largest_step(&tunings);
    assert!(step < 0.006, "largest step {step} semitones");

    // A section entered mid-curve takes it up where it stands: its one-second
    // pre-roll starts in the block at 47,872, on the 88,320-frame rise.
    prepared.render(&preview(96_000..144_000)).unwrap();
    let tunings = plugin.take_tunings();
    assert!((tunings[0] - 7.0 * 47_872.0 / 88_320.0).abs() < 1e-3);
    assert!(largest_step(&tunings) < 0.006);
}

#[test]
fn a_section_entered_mid_slur_takes_the_glide_up_where_it_stands() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.long_slur";
    let plugin = FakePlugin::register(id, 0);
    let mut prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece long_slur
meter 4/4
tempo 120bpm
form a:2
tail 0.1s

part lead : Mono {
  score { | c4:w | c5:w | }
  with slur(2s)
}
track keys = lead -> synth.studio() -> master
"#,
    );
    plugin.take_tunings();
    prepared.render(&no_cache()).unwrap();
    let whole = plugin.take_tunings();
    prepared.render(&preview(168_000..192_000)).unwrap();
    let section = plugin.take_tunings();
    // The one-second pre-roll starts in the block at 119,808: 23,808 frames
    // into the 96,000-frame glide, where the nearest key is D sharp.
    let entered = 12.0 * (23_808.0 + 64.0) / 96_000.0 - 3.0;
    assert!((section[0] - entered).abs() < 1e-3, "{}", section[0]);
    assert!(largest_step(&section) < 0.01);
    let (end, whole_end) = (section.last().unwrap(), whole.last().unwrap());
    assert!((end + 3.0 - whole_end).abs() < 1e-3, "{end} {whole_end}");
}

#[test]
fn expression_a_plugin_has_no_input_for_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.unheard";
    let plugin = FakePlugin::register(id, 0);
    plugin.ignore_lanes(&[3, 7]);
    let prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece unheard
meter 4/4
tempo 240bpm
form a:1

part lead : Mono = seq([
  note(C4, 4beats).express({ tuning: [[0, 0], [1, 2]], volume: [[0, 1], [1, 0]] })
])
track keys = lead -> synth.studio() -> master
"#,
    );
    let issues: Vec<_> = prepared
        .warnings
        .iter()
        .filter_map(|w| match w {
            RenderWarning::Coverage(issue) => Some(&issue.kind),
            _ => None,
        })
        .collect();
    assert_eq!(issues, [&CoverageKind::UnconsumedLanes { lanes: vec![3] }]);
}

/// The devices W0372 names and their counts.
fn lost(output: &RenderOutput) -> Vec<(String, u64)> {
    output
        .warnings
        .iter()
        .filter_map(|w| match w {
            RenderWarning::PluginEventsDropped { device, count } => Some((device.clone(), *count)),
            _ => None,
        })
        .collect()
}

#[test]
fn events_a_plugin_block_has_no_room_for_are_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.flood";
    FakePlugin::register(id, 0);
    let mut prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece flood
meter 4/4
tempo 240bpm
form a:1

part lead : Mono = seq([note(C4, 4beats)])
track keys = lead -> synth.studio() -> master
"#,
    );
    assert_eq!(lost(&prepared.render(&no_cache()).unwrap()), []);
    let node = prepared.topology.tracks[0].instrument_node.unwrap();
    let bend = (
        muz_types::Seconds(0.5),
        muz_types::GestureKind::PitchBend { semitones: 1.0 },
    );
    prepared.schedule.add_part(
        node,
        &muz_perform::PerformedPart {
            extra_gestures: vec![bend; 40_000],
            ..Default::default()
        },
    );
    prepared.executor.reserve_gestures(&prepared.schedule);
    let stems = RenderRequest::full().stem_cache(StemCaching::Dir(dir.path().join("stems")));
    // The warning comes with every render: the damaged stem is not kept.
    for _ in 0..2 {
        let lost = lost(&prepared.render(&stems).unwrap());
        assert!(prepared.last_stem_cache_hits.is_empty());
        let [(device, count)] = &lost[..] else {
            panic!("{lost:?}");
        };
        assert_eq!(device, "keys.instrument");
        assert!((1..40_000).contains(count), "{count}");
    }
}

/// Neither a plugin's stem that lost events nor one made from it is stored, by
/// a full render or by the full pass before an exact section.
#[test]
fn stems_made_from_lost_events_are_not_stored() {
    // The synth feeds `glue`, not `air`: through its input, then only through
    // the sidechain of `glue`'s effect.
    let keyed = PLUGIN_SYNTH_AND_BUSES
        .replace("[fx.chorus()] -> glue", "[fx.chorus()] -> master")
        .replace("sidechain = kick", "sidechain = keys")
        .replace(
            "track kick = pulse -> synth.studio() -> master",
            "track kick = pulse -> synth.studio() -> glue",
        );
    for (section, src) in [
        (false, PLUGIN_SYNTH_AND_BUSES),
        (true, PLUGIN_SYNTH_AND_BUSES),
        (false, &keyed),
        (true, &keyed),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut request =
            RenderRequest::full().stem_cache(StemCaching::Dir(dir.path().join("stems")));
        if section {
            request.scope = RenderScope::Span {
                frames: 48_000 * 2..48_000 * 3,
                mode: SectionMode::Exact,
            };
            request = request.checkpoints(Checkpoints::Dir(dir.path().join("checkpoints")));
        }
        let (mut prepared, nodes) = prepare_plugin_buses(dir.path(), src);
        let synth = &prepared.plugin_drops.iter().find(|(n, _)| *n == nodes[0]);
        let drops = synth.unwrap().1.clone();
        let hits = |prepared: &PreparedRender| {
            nodes.map(|node| prepared.last_stem_cache_hits.contains(&node))
        };
        let damaged = prepared
            .render_monitored(&request, &|_| {
                drops.store(5, std::sync::atomic::Ordering::Relaxed);
                true
            })
            .unwrap();
        assert_eq!(lost(&damaged), [("keys.instrument".to_owned(), 5)]);
        assert_eq!(damaged.lost_events, [(nodes[0], 5)].into());
        let sound = prepared.render(&request).unwrap();
        assert_eq!(hits(&prepared), [false, false, true], "section {section}");
        assert_eq!(lost(&sound), []);
        prepared.render(&request).unwrap();
        assert_eq!(hits(&prepared), [true; 3], "section {section}");
    }
}

/// Only what the finished attempt of a render lost is reported.
#[test]
fn events_lost_by_abandoned_renders_are_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.abandoned";
    let plugin = FakePlugin::register(id, 0);
    let mut prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece abandoned
meter 4/4
tempo 240bpm
form a:1

part lead : Mono = seq([note(C4, 4beats)])
track keys = lead -> synth.studio() -> master
"#,
    );
    // Cancelled once the events are lost.
    plugin.lose_events(5);
    let cancelled = prepared.render_monitored(&no_cache(), &|_| plugin.losing_events());
    assert!(matches!(cancelled, Err(RenderError::Cancelled)));
    assert!(!plugin.losing_events());
    assert_eq!(lost(&prepared.render(&no_cache()).unwrap()), []);

    // Restarted once the events are lost.
    plugin.lose_events(5);
    let activations = plugin.activations();
    let output = prepared
        .render_monitored(&no_cache(), &|_| {
            if !plugin.losing_events() && plugin.activations() == activations {
                plugin.change_latency(48);
            }
            true
        })
        .unwrap();
    assert_eq!(plugin.activations(), activations + 1);
    assert_eq!(lost(&output), []);

    plugin.lose_events(5);
    let output = prepared.render(&no_cache()).unwrap();
    assert_eq!(lost(&output), [("keys.instrument".to_owned(), 5)]);
}

/// A note slurred from one that faded out sounds the same played through as
/// entered by a seek.
#[test]
fn a_note_slurred_from_a_faded_one_sounds() {
    let dir = tempfile::tempdir().unwrap();
    let id = "test.x_render.faded_slur";
    FakePlugin::register(id, 0);
    let mut prepared = prepared_on_plugin(
        dir.path(),
        id,
        r#"piece faded_slur
meter 4/4
tempo 120bpm
form a:2
tail 0.1s

part lead : Mono {
  score { | c4:w | c5:w | }
  with slur(20ms)
}
track keys = lead -> synth.studio() -> master
"#,
    );
    let fade = muz_types::GestureKind::VoiceExpressionRamp {
        voice_slot: 0,
        param: muz_types::ParamIdx(0),
        target: 0.0,
        duration_frames: 90_000,
    };
    prepared.schedule.add_part(
        prepared.topology.tracks[0].instrument_node.unwrap(),
        &muz_perform::PerformedPart {
            extra_gestures: vec![(muz_types::Seconds(0.0), fade)],
            ..Default::default()
        },
    );
    prepared.executor.reserve_gestures(&prepared.schedule);
    let peak = |samples: &[f32]| samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()));
    let (from, to) = (168_000, 180_000);
    let whole = prepared.render(&no_cache()).unwrap().master.0;
    let faded = peak(&whole[90_000..95_000]);
    let through = peak(&whole[from as usize..to as usize]);
    let entered = peak(&prepared.render(&preview(from..to)).unwrap().master.0);
    assert!(faded < 0.1 * entered, "{faded} {entered}");
    assert!(
        (through - entered).abs() < 0.01 * entered,
        "{through} {entered}"
    );
}
