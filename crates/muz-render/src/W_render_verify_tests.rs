//! Variations on the lane's fixes that its first tests did not cover: exact
//! sections of a repeated section in the middle of a form through a bus of
//! stateful effects, spans off the block grid, and limiter lookahead on a
//! bus.

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;

fn compile(dir: &Path, name: &str, src: &str) -> CompiledWorkspace {
    let path = dir.join(name);
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn prepare(ws: &CompiledWorkspace) -> PreparedRender {
    PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()))
}

/// Four bars at 120 bpm (96 000 frames each): `a b a c`. The built-in synth
/// holds a note struck two beats before the second `a` into it, a pickup is
/// struck one beat before it, and everything runs through a bus of reverb,
/// delay, chorus, compressor and a lookahead limiter, so the section starts
/// with tails ringing from `b`.
const STATEFUL_BUS: &str = r#"piece stateful_bus
meter 4/4
tempo 120bpm
form a:1 b:1 a:1 c:1
tail 0.5s

part held : Poly {
  score { | c4:w | r:h e4~:h | e4:h r:h | g4:w | }
}
part pickup : Mono {
  score { | r:w | r:h. b4~:q | b4:q r:h. | r:w | }
  with humanize(time = 4ms, vel = 6%)
}

bus fx_bus = [fx.reverb(), fx.delay(), fx.chorus(), fx.comp(ratio = 3), fx.limiter(ceiling_db = -1dB, lookahead_ms = 5ms)] -> master @ -2dB
track held_trk = held -> synth.studio() -> fx_bus @ -6dB
track pickup_trk = pickup -> synth.studio() -> [fx.drive()] -> fx_bus @ -6dB
"#;

#[test]
fn a_repeated_middle_section_through_stateful_effects_is_exact_cold_and_warm() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), "bus.mz", STATEFUL_BUS);
    let store = Checkpoints::Dir(dir.path().join("checkpoints"));
    let mut prepared = prepare(&ws);
    let full = prepared
        .render(
            &RenderRequest::full()
                .stems(Selection::All)
                .buses(Selection::All),
        )
        .unwrap();
    for attempt in 0..2 {
        // A fresh preparation each time: the warm attempt must restore from
        // the store, not from state left in this executor.
        let mut fresh = prepare(&ws);
        let section = fresh
            .render(
                &RenderRequest::section("a#2", SectionMode::Exact)
                    .stems(Selection::All)
                    .buses(Selection::All)
                    .checkpoints(store.clone()),
            )
            .unwrap();
        assert_eq!(section.start_frame, 192_000);
        assert_eq!(section.end_frame, 288_000);
        assert_eq!(section.tail_frames, 0, "`a#2` does not end the form");
        assert_eq!(section.master.0.len(), 96_000);
        let window = |buffer: &muz_graph::StereoBuffer| {
            (
                bits(&buffer.0[192_000..288_000]),
                bits(&buffer.1[192_000..288_000]),
            )
        };
        assert_eq!(
            (bits(&section.master.0), bits(&section.master.1)),
            window(&full.master),
            "attempt {attempt}: master"
        );
        for (id, stem) in &section.stems {
            assert_eq!(
                (bits(&stem.0), bits(&stem.1)),
                window(&full.stems[id]),
                "attempt {attempt}: stem `{id}`"
            );
        }
        for (id, bus) in &section.buses {
            assert_eq!(
                (bits(&bus.0), bits(&bus.1)),
                window(&full.buses[id]),
                "attempt {attempt}: bus `{id}`"
            );
        }
        assert!(peak(&section.stems["held_trk"].0[..2_400]) > 0.01);
        assert!(peak(&section.stems["pickup_trk"].0[..2_400]) > 0.01);
        let resumed = matches!(
            section.exactness,
            Exactness::Exact {
                from_checkpoint: Some(_)
            }
        );
        assert_eq!(resumed, attempt == 1, "{:?}", section.exactness);
    }
}

#[test]
fn a_span_off_the_block_grid_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), "bus.mz", STATEFUL_BUS);
    let mut prepared = prepare(&ws);
    let full = prepared.render(&RenderRequest::full()).unwrap();
    let frames = 150_001..250_123;
    let span = prepared
        .render(&RenderRequest {
            scope: RenderScope::Span {
                frames: frames.clone(),
                mode: SectionMode::Exact,
            },
            checkpoints: Checkpoints::Dir(dir.path().join("checkpoints")),
            ..RenderRequest::full()
        })
        .unwrap();
    let range = frames.start as usize..frames.end as usize;
    assert_eq!(span.master.0.len(), range.len());
    assert_eq!(bits(&span.master.0), bits(&full.master.0[range.clone()]));
    assert_eq!(bits(&span.master.1), bits(&full.master.1[range]));
}

#[test]
fn limiter_lookahead_on_a_bus_is_compensated_in_full_and_section_renders() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "bus_limiter.mz",
        r#"piece bus_limiter
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.25s

patch click() : Instrument {
  node env = env.adsr(0ms, 3ms, 0%, 1ms)
  out stereo(osc.sine(note.freq) * env * note.vel)
}

part p : Mono {
  score { | c6:q r:q r:q r:q | c6:q r:q r:q r:q | }
}

bus out = [fx.limiter(ceiling_db = -1dB, release_ms = 60ms, lookahead_ms = 5ms)] -> master @ 0dB
track t = p -> click() -> out @ 0dB
"#,
    );
    let mut prepared = prepare(&ws);
    assert!(prepared.executor.total_latency_frames() >= 240);
    let full = prepared.render(&RenderRequest::full()).unwrap();
    let onset = |s: &[f32]| s.iter().position(|x| x.abs() > 1e-6).unwrap();
    assert!(onset(&full.master.0) <= 2, "{}", onset(&full.master.0));
    // The declared tail is whole: nothing of it was spent on the delay.
    assert_eq!(full.master.0.len(), 192_000 + 12_000);
    let section = prepared
        .render(&RenderRequest::section("b", SectionMode::Exact).checkpoints(Checkpoints::Off))
        .unwrap();
    assert!(onset(&section.master.0) <= 2);
    assert_eq!(
        bits(&section.master.0),
        bits(&full.master.0[96_000..]),
        "the last section and its tail are the same frames of the full render"
    );
}

/// A short decaying impulse response.
fn write_ir(path: &Path, level: f32) {
    let ir: Vec<f32> = (0..2_400)
        .map(|i| level * (-(i as f32) / 300.0).exp() * if i % 7 == 0 { 1.0 } else { -0.3 })
        .collect();
    muz_kernels::write_wav_stereo(path, DEFAULT_SAMPLE_RATE, &ir, &ir).unwrap();
}

fn write_tone(path: &Path, level: f32) {
    let rate = DEFAULT_SAMPLE_RATE as f32;
    let tone: Vec<f32> = (0..DEFAULT_SAMPLE_RATE as usize * 3)
        .map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / rate).sin() * level)
        .collect();
    muz_kernels::write_wav_stereo(path, DEFAULT_SAMPLE_RATE, &tone, &tone).unwrap();
}

/// Editing an SFZ include, an SFZ region's sample or a convolution impulse
/// response at its unchanged path changes the device's source digest, and an
/// exact section then renders from the start instead of restoring a
/// checkpoint taken with the old file.
#[test]
fn sfz_includes_region_samples_and_impulse_responses_key_the_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_tone(&root.join("tone.wav"), 0.5);
    write_ir(&root.join("room.wav"), 0.5);
    let regions = root.join("regions.sfz");
    std::fs::write(&regions, "<region> sample=tone.wav pitch_keycenter=57\n").unwrap();
    std::fs::write(
        root.join("inst.sfz"),
        "<group> lokey=0 hikey=127\n#include \"regions.sfz\"\n",
    )
    .unwrap();
    let ws = compile(
        root,
        "sfz.mz",
        r#"piece sfz_assets
meter 4/4
tempo 120bpm
form a:1 b:1

part p : Poly {
  score { | r:h a3~:h | a3:h r:h | }
}
track t = p -> sampler.sfz("inst.sfz") -> [fx.convolution("room.wav")] -> master
"#,
    );
    let topo = ensure_renderable_topology(&ws);
    let digest_of = |type_id: &str| {
        let device = topo
            .devices
            .iter()
            .find(|d| d.spec.type_id == type_id)
            .unwrap_or_else(|| panic!("no `{type_id}`"));
        asset_source_digest(&muz_score::resolve_device_paths(
            device,
            &ws.source.root_dir,
        ))
    };
    let sfz = digest_of("sampler.sfz");
    let ir = digest_of("fx.convolution");
    assert_ne!(sfz, 0);
    assert_ne!(ir, 0);

    let store = Checkpoints::Dir(root.join("checkpoints"));
    let section = || RenderRequest::section("b", SectionMode::Exact).checkpoints(store.clone());
    let restored = |output: &RenderOutput| {
        matches!(
            output.exactness,
            Exactness::Exact {
                from_checkpoint: Some(_)
            }
        )
    };
    let first = prepare(&ws).render(&section()).unwrap();
    assert!(first.checkpoints_written > 0);
    assert!(
        peak(&first.master.0[..2_400]) > 0.01,
        "the held note sounds"
    );
    assert!(restored(&prepare(&ws).render(&section()).unwrap()));

    // Each edit keeps the path; the digest moves and the store is not used.
    std::fs::write(&regions, "<region> sample=tone.wav pitch_keycenter=45\n").unwrap();
    let sfz_after_include = digest_of("sampler.sfz");
    assert_ne!(sfz_after_include, sfz, "an include edit");
    assert!(
        !restored(&prepare(&ws).render(&section()).unwrap()),
        "restored a checkpoint of the old include"
    );

    write_tone(&root.join("tone.wav"), 0.25);
    assert_ne!(
        digest_of("sampler.sfz"),
        sfz_after_include,
        "a region sample edit"
    );
    assert!(!restored(&prepare(&ws).render(&section()).unwrap()));

    write_ir(&root.join("room.wav"), 0.25);
    assert_ne!(digest_of("fx.convolution"), ir, "an impulse response edit");
    let mut prepared = prepare(&ws);
    let full = prepared.render(&RenderRequest::full()).unwrap();
    let after_ir = prepared.render(&section()).unwrap();
    assert!(!restored(&after_ir), "restored a checkpoint of the old IR");
    let len = after_ir.master.0.len();
    assert_eq!(
        bits(&after_ir.master.0),
        bits(&full.master.0[96_000..96_000 + len])
    );
}

/// A render that fails on its own (a NaN sample in the first block) reports
/// that failure, even when a hosted plugin asked for a restart meanwhile and
/// cannot be reactivated.
#[test]
fn a_render_failure_is_not_hidden_behind_a_failed_plugin_restart() {
    use crate::testing::{FakePlugin, fake_plugin_loader};
    let dir = tempfile::tempdir().unwrap();
    let nan = vec![f32::NAN; 4_800];
    muz_kernels::write_wav_stereo(&dir.path().join("nan.wav"), DEFAULT_SAMPLE_RATE, &nan, &nan)
        .unwrap();
    let mut ws = compile(
        dir.path(),
        "nan_plugin.mz",
        r#"piece nan_plugin
meter 4/4
tempo 120bpm
form a:1

let broken = sampler.zones([
  { path: "nan.wav", root: C4, lokey: C0, hikey: C8 }
])

part p : Mono {
  score { | c4:w | }
}
track t = p -> broken -> [fx.gain()] -> master
"#,
    );
    let insert = ws.topology.tracks[0].insert_nodes[0];
    let device = std::sync::Arc::make_mut(&mut ws.topology)
        .devices
        .iter_mut()
        .find(|d| d.node_id == insert)
        .unwrap();
    device.spec.category = muz_types::DeviceCategory::ExternalPlugin;
    device.plugin_bundle_id = Some("test.render.nan_restart".to_owned());
    let plugin = FakePlugin::register("test.render.nan_restart", 0);
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )
    .unwrap();
    plugin.change_latency(32);
    plugin.refuse_activation();
    let error = prepared
        .render(&RenderRequest::full().stem_cache(StemCaching::Off))
        .unwrap_err();
    assert_eq!(error.code(), "E0524", "{error}");
}

#[test]
fn checkpoint_failures_point_to_the_track_or_bus_processor() {
    use muz_graph::{CheckpointIssue, CheckpointIssueKind};
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), "routing.mz", STATEFUL_BUS);
    let render = prepare(&ws);
    for (id, route, written) in [
        (
            render
                .topology
                .tracks
                .iter()
                .find(|t| t.track_id == "pickup_trk")
                .unwrap()
                .insert_nodes[0],
            "track `pickup_trk` into bus `fx_bus`",
            "fx.drive()",
        ),
        (
            render
                .topology
                .buses
                .iter()
                .find(|b| b.bus_id == "fx_bus")
                .unwrap()
                .insert_nodes[1],
            "bus `fx_bus`",
            "fx.delay()",
        ),
    ] {
        let warning = render.checkpoint_warning(CheckpointIssue {
            path: dir.path().into(),
            kind: CheckpointIssueKind::Snapshot {
                node: id,
                error: muz_rt::SnapshotError::UnsupportedByKernel,
            },
        });
        let diag = warning.to_diagnostic();
        assert_eq!(diag.code, muz_types::DiagCode::W0366);
        assert!(diag.file.ends_with("routing.mz"));
        assert_eq!(
            &STATEFUL_BUS[diag.span.start as usize..diag.span.end as usize],
            written
        );
        assert!(
            diag.message.contains(route) && diag.message.contains("does not support snapshots"),
            "{diag}"
        );
        assert!(diag.message.contains(&render.node_path(id)));
    }
}

const EIGHT_BARS: &str = r#"piece later_note
meter 4/4
tempo 120bpm
form start:5 middle:2 finish:1
tail 3s
part lead : Mono {
    score { | c4:w | c4:w | d4:w | e4:w | f4~:w | f4:h g4:h | a4:w | b4:w | }
}
part bass : Mono {
    score { | c2:w | g2:w | a2:w | d2:w | c2:w | d2:w | g2:w | e2:w | }
}
track top = lead -> synth.studio() -> master
track low = bass -> synth.studio() -> master
"#;

#[test]
fn eight_bar_future_edit_keeps_the_prior_prefix_and_matches_fresh_pcm() {
    let dir = tempfile::tempdir().unwrap();
    let store = Checkpoints::Dir(dir.path().join("checkpoints"));
    for (rate, block) in [(48000, 256), (48000, 127), (44100, 256)] {
        let run = |src: &str, request: &RenderRequest| {
            let ws = compile(dir.path(), "piece.mz", src);
            let mut prepared = PreparedRender::prepare(
                &ws,
                ensure_renderable_topology(&ws),
                &PrepareOptions {
                    sample_rate: rate,
                    ..Default::default()
                },
            )
            .unwrap();
            prepared.executor.set_block_frames(block).unwrap();
            prepared.render(request).unwrap()
        };
        let scope = |id: &str| RenderRequest {
            receipt: true,
            ..RenderRequest::section(id, SectionMode::Exact).checkpoints(store.clone())
        };
        let middle = scope("middle");
        let cold = run(EIGHT_BARS, &middle);
        assert_eq!(
            cold.exactness,
            Exactness::Exact {
                from_checkpoint: None
            }
        );
        let edited = EIGHT_BARS.replace("b4:w", "d5:w");
        let reference = run(&edited, &RenderRequest::full().fresh_stem_cache(true));
        let aligned = |frame: u64| frame - frame % block as u64;
        let check = |output: &RenderOutput, start: u64| {
            assert_eq!(
                output.exactness,
                Exactness::Exact {
                    from_checkpoint: Some(aligned(start))
                }
            );
            let range =
                output.start_frame as usize..(output.end_frame + output.tail_frames) as usize;
            assert_eq!(
                bits(&output.master.0),
                bits(&reference.master.0[range.clone()])
            );
            assert_eq!(bits(&output.master.1), bits(&reference.master.1[range]));
        };
        let warm = run(&edited, &middle);
        check(&warm, u64::from(rate) * 10);
        assert_eq!(warm.master, cold.master);
        let before = cold.receipt.unwrap();
        let after = warm.receipt.unwrap();
        assert_ne!(before.realization_sha256, after.realization_sha256);
        assert!(before.requested_prefix.is_some());
        assert_eq!(before.requested_prefix, after.requested_prefix);
        assert_eq!(before.pcm_sha256, after.pcm_sha256);
        // The next checkpoint precedes the changed onset. The last
        // section must play the new note and its entire three-second tail.
        let last = run(&edited, &scope("finish"));
        check(&last, u64::from(rate) * 14);
        assert_eq!(last.tail_frames, 3 * u64::from(rate));
        let earlier = run(&edited.replace("d4:w", "e4:w"), &middle);
        assert_eq!(
            earlier.exactness,
            Exactness::Exact {
                from_checkpoint: None
            }
        );
        let tempo = run(&edited.replace("120bpm", "119bpm"), &middle);
        assert_eq!(
            tempo.exactness,
            Exactness::Exact {
                from_checkpoint: None
            }
        );
    }
}
