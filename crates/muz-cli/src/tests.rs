use crate::cli_check::{CheckOptions, run_check, run_check_with_options};
use crate::cli_collab::{collab_target_file, run_stage_param};
use crate::cli_dawproject::run_dawproject;
use crate::cli_devices::{run_devices_inspect, run_devices_list};
use crate::cli_eval::run_eval;
use crate::cli_fmt::run_fmt;
use crate::cli_render::{RenderArgs, run_render};
use crate::cli_stems::{StemArgs, run_stems};
use crate::cli_vocals::run_vocals;
use crate::{Cli, compile_or_report};
use clap::Parser;
use muz_kernels::{builtin_device_specs, write_wav_stereo};
use muz_perform::lower_part_performed;
use muz_proto::ParamOverrideOp;
use muz_render::{
    Checkpoints, DEFAULT_SAMPLE_RATE, PrepareOptions, PreparedRender, RenderRequest, RenderWarning,
    VocalFallback, VocalPolicy, ensure_renderable_topology,
};
use muz_types::{DeviceCategory, DeviceInstanceSpec, GateMetric, GateSeverity, ParamIdx};
use muz_types::{DeviceExtraSpec, DeviceSpec, ScoreTick};
use muz_workspace::{
    CollaborationStore, DEFAULT_VOCAL_VIBRATO_DELAY_S, DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS,
    build_vocal_synth_request, build_vocal_synth_requests,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[test]
fn native_device_catalogs_match() {
    // Every crate reads the one catalogue in `muz-types`; these hold by
    // construction, whatever devices are added.
    let catalogue = muz_types::builtin_device_specs();
    assert_eq!(builtin_device_specs(), catalogue);
    assert_eq!(muz_sema::builtin_device_specs(), catalogue);
    assert!(
        muz_interchange::NATIVE_DEVICE_TYPE_IDS
            .iter()
            .copied()
            .eq(catalogue.iter().map(|spec| spec.type_id.as_str()))
    );
}

#[test]
fn score_lowers_reverb_morph_and_dynamic_eq_sidechain_parameters() {
    let ws = muz_score::compile_source_str(
        "mix.mz",
        r#"
piece routing
meter 4/4
tempo 120bpm
form test:1
part source in test : Poly {
score { | c4:w | }
}
track key = source -> synth.studio() -> master
track main = source -> synth.studio() -> [
fx.dynamic_eq(sidechain = key @ -6dB),
fx.reverb(decay_s = 2s, damping_hz = 6kHz, early = 50%, early_ms = 40ms),
fx.morph_filter(preset = "band_sculpt", stereo_offset = -0.2, drive_db = 8dB)
] -> master
"#,
    )
    .unwrap();
    let by_type = |name| {
        ws.topology
            .devices
            .iter()
            .find(|d| d.spec.type_id == name)
            .unwrap()
    };
    let eq = by_type("fx.dynamic_eq");
    assert!(
        ws.topology
            .edges
            .iter()
            .any(|e| e.to == eq.node_id && e.is_sidechain && e.gain_db == -6.)
    );
    let reverb = by_type("fx.reverb");
    let read = |d: &DeviceInstanceSpec, i| {
        d.param_values
            .iter()
            .find(|(idx, _)| *idx == ParamIdx(i))
            .unwrap()
            .1
    };
    assert!((read(reverb, 0) - (-6.9078_f32 * 1423. / (48000. * 2.)).exp()).abs() < 1e-7);
    assert!((read(reverb, 1) - (-std::f32::consts::TAU * 6000. / 48000.).exp()).abs() < 1e-7);
    assert_eq!(read(reverb, 5), 0.5);
    assert_eq!(read(reverb, 6), 40.);
    let morph = by_type("fx.morph_filter");
    assert_eq!(read(morph, 3), 8.);
    assert_eq!(read(morph, 5), 5.);
    assert_eq!(read(morph, 6), -0.2);
}

#[test]
fn full_render_tail_stops_after_silence_and_keeps_audible_decay() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("piece.mz");
    let wave = tmp.path().join("out.wav");
    let silent_tail = r#"
piece tail_test
meter 4/4
tempo 120bpm
form verse:1
part lead in verse : Poly {
score { | c4:w | }
}
track lead = lead -> synth.studio(release = 1ms) -> master
"#;
    std::fs::write(&source, silent_tail).unwrap();
    run_render(
        &source,
        &RenderArgs {
            out: Some(&wave),
            ..Default::default()
        },
    )
    .unwrap();
    let quiet = hound::WavReader::open(&wave).unwrap().duration();
    assert!((120_000..121_000).contains(&quiet));

    let with_reverb = silent_tail.replace(
        "-> master",
        "-> [fx.reverb(decay_s = 12s, damping_hz = 16kHz, mix = 1)] -> master",
    );
    std::fs::write(&source, with_reverb).unwrap();
    run_render(
        &source,
        &RenderArgs {
            out: Some(&wave),
            ..Default::default()
        },
    )
    .unwrap();
    let sustained = hound::WavReader::open(&wave).unwrap().duration();
    assert!(sustained > quiet + DEFAULT_SAMPLE_RATE, "{sustained}");
    assert!(sustained <= 312_000);
}

#[test]
fn cli_check_eval_and_fmt_roundtrip_with_isolated_part() {
    let dir = tempfile::tempdir().unwrap();
    let spine = dir.path().join("spine.mz");
    let bass = dir.path().join("bass.mz");
    let broken = dir.path().join("broken.mz");

    std::fs::write(
        &spine,
        "piece cli_demo\nmeter 4/4\ntempo 120bpm\nkey E minor\nform verse:4\nharmony verse = | Em7 | Cmaj7 | G | D/F# |\n",
    )
    .unwrap();
    std::fs::write(
        &bass,
        "// Bass part comment\npart   bass  in  verse :  Mono {\n  score {\n    | e2:w | c2:w | g2:w | f#2:w |\n  }\n}\ntrack bass_trk = bass -> synth.studio(cutoff = 800Hz) -> master @ -3.0dB\n",
    )
    .unwrap();
    std::fs::write(&broken, "let fail = drum_grid(\"x...\")\n").unwrap();

    // CLI surface: Option A unified `mz check`, `mz devices`, and `Command::Gate` removed
    assert!(Cli::try_parse_from(["mz", "check", "bass.mz"]).is_ok());
    assert!(Cli::try_parse_from(["mz", "check", "bass.mz", "--audio", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["mz", "gate", "bass.mz"]).is_err());
    assert!(Cli::try_parse_from(["mz", "devices", "list", "--json"]).is_ok());
    assert!(Cli::try_parse_from(["mz", "devices", "inspect", "fx.comp", "--json"]).is_ok());

    // Isolated static `mz check bass.mz` succeeds right beside broken sibling!
    let check_msg = run_check(&bass).unwrap();
    assert!(check_msg.starts_with("ok: cli_demo"));

    // Static `mz check --json` returns valid JSON array
    let (static_json, static_failed) = run_check_with_options(
        &bass,
        &CheckOptions {
            json: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!static_failed);
    let static_parsed: Vec<GateMetric> = serde_json::from_str(&static_json).unwrap();
    assert!(static_parsed.is_empty());

    // `mz check --audio --json` renders audio and returns structured acoustic telemetry
    let (audio_json, audio_failed) = run_check_with_options(
        &bass,
        &CheckOptions {
            audio: true,
            json: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!audio_failed);
    let audio_metrics: Vec<GateMetric> = serde_json::from_str(&audio_json).unwrap();
    assert!(audio_metrics.iter().any(|m| m.gate_id == "telemetry.lufs"));
    assert!(
        audio_metrics
            .iter()
            .any(|m| m.gate_id == "telemetry.mid_side_db")
    );

    // `mz eval bass.mz` works in both text and JSON modes
    let eval_txt = run_eval(&bass, false).unwrap();
    assert!(eval_txt.contains("piece: cli_demo"));
    assert!(eval_txt.contains("bass"));
    let eval_json = run_eval(&bass, true).unwrap();
    assert!(eval_json.contains("\"piece\": \"cli_demo\""));

    // `mz fmt --check` detects messy bass.mz, `mz fmt` normalizes it preserving comment, then `--check` passes!
    assert!(run_fmt(std::slice::from_ref(&bass), true).is_err());
    run_fmt(std::slice::from_ref(&bass), false).unwrap();
    let formatted_bass = std::fs::read_to_string(&bass).unwrap();
    assert!(formatted_bass.contains("// Bass part comment"));
    run_fmt(std::slice::from_ref(&bass), true).unwrap();

    // End-to-end `.mz -> WAV` render beside broken sibling produces valid non-silent WAV!
    let wav_path = dir.path().join("bass.wav");
    let render_msg = run_render(
        &bass,
        &RenderArgs {
            out: Some(&wav_path),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(render_msg.contains("rendered `cli_demo`"));
    let reader = hound::WavReader::open(&wav_path).unwrap();
    assert_eq!(reader.spec().sample_rate, 48_000);
    assert_eq!(reader.spec().channels, 2);
    let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
    let peak = samples.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
    assert!(peak > 0.01, "expected audible WAV output, got peak={peak}");

    // Dual-mono `mz check --save-baseline` -> `--baseline` implicitly runs `--audio` and roundtrips with +0.00 deltas!
    let baseline_json = dir.path().join("baseline.json");
    let (rep1, failed1) = run_check_with_options(
        &bass,
        &CheckOptions {
            save_baseline: Some(&baseline_json),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!failed1);
    assert!(rep1.contains("telemetry.mid_side_db"));
    let (rep2, failed2) = run_check_with_options(
        &bass,
        &CheckOptions {
            baseline: Some(&baseline_json),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!failed2);
    assert!(rep2.contains("+0.00"));
}

#[test]
fn cli_devices_list_and_inspect_cover_builtins_and_plugin_errors() {
    let list_txt = run_devices_list(false).unwrap();
    let expected_header = format!("built-in devices ({}):", muz_types::BUILTIN_DEVICES.len());
    assert!(list_txt.contains(&expected_header));
    assert!(list_txt.contains("fx.comp"));
    assert!(list_txt.contains("vocal.synth"));
    assert!(list_txt.contains("fx.gate"));

    let list_json = run_devices_list(true).unwrap();
    let specs: Vec<DeviceSpec> = serde_json::from_str(&list_json).unwrap();
    assert_eq!(specs, muz_types::builtin_device_specs());

    let inspect_txt = run_devices_inspect("fx.comp", false).unwrap();
    assert!(inspect_txt.contains("device: fx.comp (builtin"));
    assert!(inspect_txt.contains("threshold_db"));
    assert!(inspect_txt.contains("ratio"));

    let inspect_json = run_devices_inspect("fx.comp", true).unwrap();
    let val: serde_json::Value = serde_json::from_str(&inspect_json).unwrap();
    assert_eq!(val["kind"], "builtin");
    assert_eq!(val["type_id"], "fx.comp");
    assert!(!val["params"].as_array().unwrap().is_empty());

    let err = run_devices_inspect("nonexistent_plugin_alias_for_test", false).unwrap_err();
    assert!(
        err.to_string()
            .contains("unknown built-in device or external plugin")
    );
}

const VOCAL_CHILD_DIR: &str = "MZ_TEST_FRESH_VOCALS_DIR";

/// Runs only inside the process spawned by the next test.
#[test]
fn fresh_vocals_child() {
    let Some(dir) = std::env::var_os(VOCAL_CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let piece = dir.join("fresh_demo.mz");
    std::fs::write(
        &piece,
        r#"piece fresh_demo
meter 4/4
tempo 120bpm
form verse:1

part vox in verse : Vocal(voice = "alto", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}

track vocal = vox -> vocal.synth() -> [hp(110Hz)] -> master
"#,
    )
    .unwrap();
    let sing = |level: f32| {
        let samples = vec![level; DEFAULT_SAMPLE_RATE as usize];
        write_wav_stereo(
            &dir.join("voice.wav"),
            DEFAULT_SAMPLE_RATE,
            &samples,
            &samples,
        )
        .unwrap();
    };
    // The key under which stems of the whole mix would be cached.
    let master_digest = || {
        let ws = compile_or_report(&piece).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let master = topo
            .buses
            .iter()
            .find(|b| b.bus_id == "master")
            .unwrap()
            .node_id;
        let prepared = PreparedRender::prepare(&ws, topo, &PrepareOptions::default()).unwrap();
        prepared.executor.graph().node_input_digest(master).unwrap()
    };
    sing(0.5);
    let before = master_digest();
    assert_eq!(
        master_digest(),
        before,
        "unchanged vocals must keep their stems"
    );
    // `--fresh` renders stems again but leaves the singer alone.
    let calls = || std::fs::read_to_string(dir.join("calls")).unwrap().len();
    let render = |fresh, fresh_vocals| {
        let sung = calls();
        let args = RenderArgs {
            out: Some(&dir.join("mix.wav")),
            fresh,
            fresh_vocals,
            ..Default::default()
        };
        run_render(&piece, &args).unwrap();
        calls() - sung
    };
    assert_eq!(render(true, false), 0, "`--fresh` called the singer");
    assert_eq!(render(false, true), 1, "`--fresh-vocals` played the cache");
    sing(0.25);
    run_vocals(&piece, None, true, None).unwrap();
    let selected = dir.join("selected");
    run_vocals(&piece, Some(&selected), false, Some("vocal")).unwrap();
    assert!(selected.join("vocal.wav").exists());
    assert_ne!(
        master_digest(),
        before,
        "stems of the old vocals would be replayed"
    );
}

#[test]
fn check_json_lists_compile_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("short_bar.mz");
    std::fs::write(
        &piece,
        "piece short_bar\nmeter 4/4\ntempo 120bpm\nform a:1\n\
         part p = score { | c4:h | }\ntrack t = p -> synth.studio() -> master\n",
    )
    .unwrap();
    let (json, failed) = run_check_with_options(
        &piece,
        &CheckOptions {
            audio: false,
            section: None,
            baseline: None,
            save_baseline: None,
            json: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!failed);
    let rows: Vec<GateMetric> = serde_json::from_str(&json).unwrap();
    let row = rows.iter().find(|m| m.gate_id == "compile.W0301").unwrap();
    assert_eq!(row.target, "short_bar.mz:5");
    assert_eq!(row.severity, GateSeverity::Warn);
}

#[test]
fn fresh_vocals_replace_what_downstream_caches_were_fed() {
    // A child process receives the variables, so this one is never mutated.
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("backend.sh");
    std::fs::write(
        &script,
        format!(
            "read -r line\nprintf x >> '{0}/calls'\nprintf '{{\"ok\":true,\"protocol\":3,\"audio_path\":\"{0}/voice.wav\"}}\\n'\n",
            dir.path().display()
        ),
    )
    .unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::fresh_vocals_child"])
        .env(VOCAL_CHILD_DIR, dir.path())
        .env("XDG_CACHE_HOME", dir.path().join("cache"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("MZ_VOCAL_BACKEND", format!("/bin/sh {}", script.display()))
        .env_remove("MZ_VOCAL_CONFIG")
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn cli_vocal_synth_streams_through_inserts_sends_and_bus_pan() {
    {
        let dir = tempfile::tempdir().unwrap();
        let vocal_file = dir.path().join("vocal_demo.mz");
        std::fs::write(
            &vocal_file,
            r#"piece vocal_demo
meter 4/4
tempo 120bpm
key C major
form verse:2
harmony verse = | Cmaj7 | G |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score {
| c5:h d5:h | e5:w |
  }
  lyrics "hold on | home"
}

track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -2.0dB
"#,
        )
        .unwrap();

        let wav_path = dir.path().join("vocal_demo.wav");
        let msg = run_render(
            &vocal_file,
            &RenderArgs {
                out: Some(&wav_path),
                fresh: true,
                vocals: VocalFallback::ForceBuiltin,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(msg.contains("rendered `vocal_demo`"));
        let reader = hound::WavReader::open(&wav_path).unwrap();
        assert_eq!(reader.spec().sample_rate, 48_000);
        assert_eq!(reader.spec().channels, 2);
        let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
        assert!(samples.iter().all(|s| s.is_finite()));
        let peak = samples.iter().fold(0.0_f32, |acc, &x| acc.max(x.abs()));
        assert!(
            peak > 0.005,
            "expected audible synthesized vocal output via VocalPlaybackKernel, got peak={peak}"
        );

        // A pre-fader send into a hard-left bus, written in the piece: the
        // compiled topology carries the send and the bus pan.
        let routed_file = dir.path().join("vocal_routed.mz");
        let routed = std::fs::read_to_string(&vocal_file).unwrap().replace(
            "track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -2.0dB\n",
            "track vocal = lead_vox -> vocal.synth() -> [hp(110Hz)] -> master @ -120dB, \
             sends = { aux_bus: { gain_db: 0dB, pre_fader: true } }\n\
             bus aux_bus = [fx.gain()] -> master @ 0dB, pan = -1.0\n",
        );
        std::fs::write(&routed_file, routed).unwrap();
        let ws = compile_or_report(&routed_file).unwrap();
        let topo = ensure_renderable_topology(&ws);
        let options = PrepareOptions {
            vocals: VocalPolicy {
                fresh: false,
                fallback: VocalFallback::ForceBuiltin,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut prepared = PreparedRender::prepare(&ws, topo, &options).unwrap();
        let (l, r) = prepared.render(&RenderRequest::full()).unwrap().master;
        let l_peak = l.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        let r_peak = r.iter().fold(0.0_f32, |a, &x| a.max(x.abs()));
        assert!(
            l_peak > 0.005,
            "expected audible left channel via the send into the hard-left aux_bus, got {l_peak}"
        );
        assert!(
            r_peak < 1e-5,
            "expected silent right channel for the bus pan -1.0, got {r_peak}"
        );
    }
}

#[test]
fn cli_missing_external_plugin_fails() {
    let dir = tempfile::tempdir().unwrap();
    let piece_file = dir.path().join("plugin_fallback.mz");
    std::fs::write(
        &piece_file,
        r#"piece plugin_demo
meter 4/4
tempo 120bpm
key E minor
form verse:1
harmony verse = | Em7 |

part lead in verse : Mono {
  score {
| e4:h g4:h |
  }
}

track lead_trk = lead -> synth.studio() -> [hp(80Hz)] -> master @ -3.0dB
"#,
    )
    .unwrap();

    let ws = compile_or_report(&piece_file).unwrap();
    let mut topo = ensure_renderable_topology(&ws);
    // Replace insert FX node with an unavailable external plugin alias carrying full DeviceExtraSpec
    let insert_id = topo.tracks[0].insert_nodes[0];
    let insert_dev = topo
        .devices
        .iter_mut()
        .find(|d| d.node_id == insert_id)
        .unwrap();
    insert_dev.spec.category = DeviceCategory::ExternalPlugin;
    insert_dev.plugin_bundle_id = Some("optional_missing_cab_alias".to_owned());
    insert_dev.extra = Some(Box::new(DeviceExtraSpec {
        plugin_state_path: Some("missing_state.json".to_owned()),
        clap_param_values: vec![(42, 0.5)],
        offline_render: true,
        ..Default::default()
    }));

    // Nothing stands in for a plugin that is not installed: the render fails.
    let error = PreparedRender::prepare(&ws, topo, &PrepareOptions::default())
        .err()
        .expect("a missing plugin must fail the render");
    assert_eq!(error.code(), "E0532", "{error}");
    assert!(error.is_missing_external_asset(), "{error:?}");
}

#[test]
fn sampler_zones_relative_wav_renders_audible_from_external_tempdir() {
    let tmp = tempfile::tempdir().unwrap();
    let assets_dir = tmp.path().join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    let wav_path = assets_dir.join("tone_slice.wav");

    // Synthesize a 0.5s 440Hz stereo sine wave inside the isolated project's `assets/` dir
    let n = (DEFAULT_SAMPLE_RATE / 2) as usize;
    let samples: Vec<f32> = (0..n)
        .map(|i| {
            (2.0 * std::f32::consts::PI * 440.0 * i as f32 / DEFAULT_SAMPLE_RATE as f32).sin() * 0.6
        })
        .collect();
    write_wav_stereo(&wav_path, DEFAULT_SAMPLE_RATE, &samples, &samples).unwrap();

    let piece_path = tmp.path().join("slice_piece.mz");
    std::fs::write(
        &piece_path,
        r#"
piece slice_render_test
use "std/mix.mz" as mix

tempo 120bpm
meter 4/4
form main_drop:1

let slicer = sampler.zones([
  { path: "assets/tone_slice.wav", root: C4, lokey: C3, hikey: C5, gain_db: 0dB }
])

part brk = score { | C4:h C4:h | }
track brk = brk -> slicer -> mix.gain(0dB) -> master @ 0dB
"#,
    )
    .unwrap();

    // Check compiles cleanly from a different CWD (repo root vs TempDir)
    let check_msg = run_check(&piece_path).expect("external TempDir piece must pass check");
    assert!(check_msg.starts_with("ok: slice_render_test"));

    // Render using unambiguous `--section main_drop` (without `#1` suffix!)
    let out_wav = tmp.path().join("out.wav");
    let render_msg = run_render(
        &piece_path,
        &RenderArgs {
            out: Some(&out_wav),
            section: Some("main_drop"),
            checkpoints: Checkpoints::Dir(tmp.path().join("checkpoints")),
            ..Default::default()
        },
    )
    .expect("sampler.zones project-relative WAV must render cleanly");
    assert!(render_msg.contains("rendered"));

    let mut reader = hound::WavReader::open(&out_wav).unwrap();
    let peak = reader
        .samples::<f32>()
        .flatten()
        .fold(0.0_f32, |acc, s| acc.max(s.abs()));
    assert!(
        peak > 0.05,
        "expected non-silent audio from project-relative sampler.zones WAV, got peak={peak}"
    );
}

#[test]
fn sections_resolve_by_unambiguous_explicit_and_ambiguous_names() {
    use muz_types::{CANONICAL_PPQ, FormSpine, Meter, SectionSpine, TempoCurve, TickSpan};

    let make_sec = |id: &str, idx: i64| SectionSpine {
        id: id.to_owned(),
        span: TickSpan {
            start: ScoreTick(idx * 4 * CANONICAL_PPQ),
            end: ScoreTick((idx + 1) * 4 * CANONICAL_PPQ),
        },
        meter: Meter { beats: 4, unit: 4 },
        tempo: TempoCurve::ConstantBpm(120.0),
        harmony: Vec::new(),
        meter_changes: Vec::new(),
    };
    let spine = FormSpine {
        key: None,
        sections: vec![
            make_sec("intro#1", 0),
            make_sec("chorus#1", 1),
            make_sec("bridge#1", 2),
            make_sec("chorus#2", 3),
        ],
        pickup_ticks: ScoreTick::ZERO,
        tail_s: None,
        part_overrides: BTreeMap::new(),
        section_keys: BTreeMap::new(),
    };

    assert_eq!(
        muz_render::resolve_section(&spine, "intro").unwrap(),
        "intro#1"
    );
    assert_eq!(
        muz_render::resolve_section(&spine, "bridge").unwrap(),
        "bridge#1"
    );
    assert_eq!(
        muz_render::resolve_section(&spine, "chorus#2").unwrap(),
        "chorus#2"
    );

    let ambig = muz_render::resolve_section(&spine, "chorus")
        .unwrap_err()
        .to_string();
    assert!(ambig.contains("ambiguous"), "got: {ambig}");
    assert!(
        ambig.contains("chorus#1") && ambig.contains("chorus#2"),
        "got: {ambig}"
    );

    let missing = muz_render::resolve_section(&spine, "outro")
        .unwrap_err()
        .to_string();
    assert!(missing.contains("unknown section"), "got: {missing}");
}

#[test]
fn explicit_tail_declaration_and_cli_override_control_export_length() {
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("tail_export.mz");
    let wav_declared = tmp.path().join("declared.wav");
    let wav_override = tmp.path().join("override.wav");
    // 1 bar at 120bpm = 2.0s score + 1.25s explicit tail = 3.25s = 156,000 frames @ 48kHz
    std::fs::write(
        &src_path,
        r#"
piece tail_export
tempo 120bpm
meter 4/4
tail 1.25s
form main:1
part p = score { | C4:q r:q r:h | }
track t = p -> synth.studio() -> master
"#,
    )
    .unwrap();

    let msg1 = run_render(
        &src_path,
        &RenderArgs {
            out: Some(&wav_declared),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(msg1.contains("3.25s"), "expected 3.25s export, got: {msg1}");

    // CLI `--tail 2.5` overrides declared `tail 1.25s` -> 2.0s + 2.5s = 4.50s
    let msg2 = run_render(
        &src_path,
        &RenderArgs {
            out: Some(&wav_override),
            tail: Some(2.5),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(msg2.contains("4.50s"), "expected 4.50s export, got: {msg2}");
}

#[test]
fn vocal_synth_request_forwards_vibrato_and_device_synth_opts() {
    let src = r#"piece vocal_opts_cli
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 6.2Hz, depth = 42c, delay = 140ms)
}

track vocal = lead_vox -> vocal.synth(
  prompt_wav = "prompts/custom.wav",
  prompt_text = "la",
  control_mode = "melody",
  cfg = 4.2,
  steps = 55,
  seed = 1337,
  phrase_gap_s = 0.75,
  scoop_cents = -40c,
  fall_cents = -35c
) -> master
"#;
    let ws = muz_score::compile_source_str("vocal_opts_cli.mz", src).unwrap();
    let topo = ensure_renderable_topology(&ws);
    let tr = &topo.tracks[0];
    let dev = topo
        .devices
        .iter()
        .find(|d| Some(d.node_id) == tr.instrument_node)
        .unwrap();
    let part = &ws.parts["lead_vox"].score;
    let perf = ws.parts.get("lead_vox").map(|p| &p.performance);
    let performed = lower_part_performed(part, perf, &topo.spine).unwrap();
    let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

    let req = build_vocal_synth_request(
        &ws,
        "lead_vox",
        Some(dev),
        &performed.tones,
        DEFAULT_SAMPLE_RATE,
        total_frames,
    )
    .unwrap();
    assert_eq!(req.voice_id, "alto_warm");
    assert_eq!(req.prompt_wav.as_deref(), Some("prompts/custom.wav"));
    assert_eq!(req.prompt_text.as_deref(), Some("la"));
    assert_eq!(req.control_mode.as_deref(), Some("melody"));
    assert!((req.cfg.unwrap() - 4.2).abs() < 1e-4);
    assert_eq!(req.steps, Some(55));
    assert_eq!(req.seed, Some(1337));
    assert!((req.phrase_gap_s.unwrap() - 0.75).abs() < 1e-6);
    assert_eq!(req.notes.len(), 2);
    for n in &req.notes {
        assert!((n.vibrato_rate_hz - 6.2).abs() < 1e-4);
        assert!((n.vibrato_depth_cents - 42.0).abs() < 1e-3);
        assert!((n.vibrato_delay_s - 0.14).abs() < 1e-4);
        assert!((n.scoop_cents + 40.0).abs() < 1e-3);
        assert!((n.fall_cents + 35.0).abs() < 1e-3);
    }
}

#[test]
fn vocal_synth_requests_preserve_per_section_voices_and_vibrato() {
    let src = r#"piece vocal_sections_cli
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 4.8Hz, depth = 20c, delay = 260ms)
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 6.0Hz, depth = 44c, delay = 120ms)
}

track vocal = lead_vox -> vocal.synth() -> master
"#;
    let ws = muz_score::compile_source_str("vocal_sections_cli.mz", src).unwrap();
    let topo = ensure_renderable_topology(&ws);
    let tr = &topo.tracks[0];
    let dev = topo
        .devices
        .iter()
        .find(|d| Some(d.node_id) == tr.instrument_node)
        .unwrap();
    let part = &ws.parts["lead_vox"].score;
    let perf = ws.parts.get("lead_vox").map(|p| &p.performance);
    let performed = lower_part_performed(part, perf, &topo.spine).unwrap();
    let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

    let reqs = build_vocal_synth_requests(
        &ws,
        "lead_vox",
        Some(dev),
        &performed.tones,
        DEFAULT_SAMPLE_RATE,
        total_frames,
    )
    .unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "two distinct section voices must not collapse"
    );
    assert_eq!(reqs[0].voice_id, "alto_warm");
    assert_eq!(reqs[0].notes.len(), 2);
    assert!((reqs[0].notes[0].vibrato_rate_hz - 4.8).abs() < 1e-4);
    assert!((reqs[0].notes[0].vibrato_depth_cents - 20.0).abs() < 1e-3);
    assert!((reqs[0].notes[0].vibrato_delay_s - 0.26).abs() < 1e-4);

    assert_eq!(reqs[1].voice_id, "tenor_bright");
    assert_eq!(reqs[1].notes.len(), 2);
    assert!((reqs[1].notes[0].vibrato_rate_hz - 6.0).abs() < 1e-4);
    assert!((reqs[1].notes[0].vibrato_depth_cents - 44.0).abs() < 1e-3);
    assert!((reqs[1].notes[0].vibrato_delay_s - 0.12).abs() < 1e-4);
}

#[test]
fn eval_json_exports_performance_timeline_and_performed_events() {
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("eval_enriched.mz");
    std::fs::write(
        &src_path,
        r#"
piece eval_enriched
meter 4/4
tempo 120bpm
key C major
tail 1.5s
form intro:1 chorus:1
harmony intro = | Cmaj7 |
harmony chorus = | G7 |

let mel = score { | c4:h d4:h | e4:h f4:h | }
let tagged = from_notes(map(notes(mel), fn(nt) => {
  if nt.at == 0beats { merge(nt, { lyric: "hel-", tag: "lead" }) }
  else if nt.at == 2beats { merge(nt, { lyric: "-lo" }) }
  else if nt.at == 4beats { merge(nt, { tag: "slur", slur: true }) }
  else { merge(nt, { lyric: "now", bend: -0.5 }) }
}), 8beats)
let bends = stack([bend_event(-0.75, 0beats), bend_event(0.0, 0.5beats)])
part lead = stack([tagged, bends])

track vox = lead -> synth.studio() -> master
automate vox.out.gain_db = curve([[0beats, -3.0dB], [4beats, 0.0dB]], "smooth")
"#,
    )
    .unwrap();

    let raw = run_eval(&src_path, true).unwrap();
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();

    // Backward-compatible top-level keys remain intact
    assert_eq!(val["piece"], "eval_enriched");
    assert!(val["topology"].is_object());
    assert!(val["parts"]["lead"]["events"].is_array());

    // `part_performance` exposes tone_meta tags & gestures
    let perf_gestures = val["part_performance"]["lead"]["gestures"]
        .as_array()
        .unwrap();
    assert_eq!(perf_gestures.len(), 2);

    // `timeline` resolves seconds for sections, harmony chords, and automation waypoints
    assert!((val["timeline"]["total_s"].as_f64().unwrap() - 4.0).abs() < 1e-6);
    assert!((val["timeline"]["tail_s"].as_f64().unwrap() - 1.5).abs() < 1e-6);
    let sections = val["timeline"]["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 2);
    assert!((sections[0]["start_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
    assert!((sections[0]["end_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);
    assert!((sections[1]["start_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);
    assert!((sections[1]["end_s"].as_f64().unwrap() - 4.0).abs() < 1e-6);
    assert_eq!(sections[1]["harmony"][0]["symbol"], "G7");
    assert!((sections[1]["harmony"][0]["at_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);

    let autos = val["timeline"]["automations"].as_array().unwrap();
    assert_eq!(autos.len(), 1);
    let wps = autos[0]["waypoints"].as_array().unwrap();
    assert_eq!(wps.len(), 2);
    assert!((wps[0]["time_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
    assert!((wps[1]["time_s"].as_f64().unwrap() - 2.0).abs() < 1e-6);

    // `performed` exposes lowered tones with seconds, resolved lyric/tags/slur, and gestures
    let tones = val["performed"]["lead"]["tones"].as_array().unwrap();
    assert_eq!(tones.len(), 4);
    assert!((tones[0]["onset_s"].as_f64().unwrap() - 0.0).abs() < 1e-6);
    assert_eq!(tones[0]["lyric"], "hel-");
    assert_eq!(tones[0]["tags"][0], "lead");
    assert_eq!(tones[0]["slur"], false);
    // `-lo` continues `hel-`, as `lyrics "hel- lo"` writes it.
    assert_eq!(tones[1]["lyric"], "lo");
    assert_eq!(tones[2]["slur"], true);
    assert_eq!(tones[2]["lyric"], "");
    assert_eq!(tones[3]["lyric"], "now");
    assert!((tones[3]["bend_semitones"].as_f64().unwrap() + 0.5).abs() < 1e-6);

    let gestures = val["performed"]["lead"]["gestures"].as_array().unwrap();
    assert!(
        gestures.iter().any(|g| {
            g["kind"] == "pitch_bend"
                && (g["time_s"].as_f64().unwrap() - 0.0).abs() < 1e-6
                && (g["semitones"].as_f64().unwrap() + 0.75).abs() < 1e-6
        }),
        "expected performed pitch_bend gesture, got: {gestures:?}"
    );
}

#[test]
fn eval_json_automation_times_run_through_the_tail() {
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("eval_tail.mz");
    // The form is 8 beats (4 s); the last breakpoint is 4 beats past its end.
    std::fs::write(
        &src_path,
        "piece eval_tail\nmeter 4/4\ntempo 120bpm\nform a:2\npart lead in a : Poly {\n  score { | c4:w | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\nautomate t.out.gain_db = curve([[0beats, 0.0dB], [8beats, 0.0dB], [12beats, -12.0dB]])\n",
    )
    .unwrap();
    let raw = run_eval(&src_path, true).unwrap();
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let autos = val["timeline"]["automations"].as_array().unwrap();
    assert_eq!(autos.len(), 1, "{autos:?}");
    let wps = autos[0]["waypoints"].as_array().unwrap();
    let last = wps.last().unwrap()["time_s"].as_f64().unwrap();
    assert!((last - 6.0).abs() < 1e-6, "{wps:?}");
    assert!(
        (autos[0]["end_s"].as_f64().unwrap() - 6.0).abs() < 1e-6,
        "{autos:?}"
    );
}

#[test]
fn stems_with_buses_exports_bus_wav_and_wv_alongside_tracks() {
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("stems_buses.mz");
    let default_dir = tmp.path().join("stems_default");
    let buses_dir = tmp.path().join("stems_buses");
    std::fs::write(
        &src_path,
        r#"
piece stems_buses
tempo 120bpm
meter 4/4
tail 0.25s
form main:1

bus sub_bus = [fx.gain(gain_db = -1.0dB)] -> master

part p = score { | C4:q E4:q G4:q C5:q | }
track lead = p -> synth.studio() -> sub_bus
"#,
    )
    .unwrap();

    let msg_default = run_stems(
        &src_path,
        &StemArgs {
            out_dir: Some(&default_dir),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        msg_default.contains("1 WavPack + WAV"),
        "got: {msg_default}"
    );
    assert!(default_dir.join("lead.wav").is_file());
    assert!(default_dir.join("lead.wv").is_file());
    assert!(!default_dir.join("bus_sub_bus.wav").exists());
    assert!(!default_dir.join("bus_master.wav").exists());

    let msg_buses = run_stems(
        &src_path,
        &StemArgs {
            out_dir: Some(&buses_dir),
            buses: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        msg_buses.contains("1 track + 2 bus"),
        "expected 1 track + 2 bus stems, got: {msg_buses}"
    );
    for name in ["lead", "bus_sub_bus", "bus_master"] {
        assert!(
            buses_dir.join(format!("{name}.wav")).is_file(),
            "missing {name}.wav"
        );
        assert!(
            buses_dir.join(format!("{name}.wv")).is_file(),
            "missing {name}.wv"
        );
    }
    let lead_len = std::fs::metadata(buses_dir.join("lead.wav")).unwrap().len();
    let sub_len = std::fs::metadata(buses_dir.join("bus_sub_bus.wav"))
        .unwrap()
        .len();
    let master_len = std::fs::metadata(buses_dir.join("bus_master.wav"))
        .unwrap()
        .len();
    assert_eq!(
        lead_len, sub_len,
        "bus stem length must match track stem length"
    );
    assert_eq!(
        lead_len, master_len,
        "master bus stem length must match track stem length"
    );
}

#[test]
fn static_check_reports_performance_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = |with: &str| {
        format!(
            "piece perf_diag\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\ntrack lead_trk = lead -> synth.studio() -> master\n"
        )
    };
    let warn_path = tmp.path().join("perf_warn.mz");
    std::fs::write(&warn_path, piece("pocket(-4ms)")).unwrap();
    let (report, failed) = run_check_with_options(&warn_path, &CheckOptions::default()).unwrap();
    assert!(!failed, "{report}");
    assert!(report.contains("warning[W0358]: part `lead`"), "{report}");
    assert!(report.contains("ok: perf_diag"), "{report}");

    let err_path = tmp.path().join("perf_err.mz");
    std::fs::write(&err_path, piece("pocket(-1s)")).unwrap();
    let err = run_check_with_options(&err_path, &CheckOptions::default()).unwrap_err();
    assert!(err.to_string().contains("performance failed"), "{err}");
}

#[test]
fn static_check_surfaces_track_prosody_and_rejects_unknown_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("prosody_warn.mz");
    let source = r#"piece prosody_warn
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:e d5:e e5:e f5:e r:h | }
  lyrics "a-lone a-gain"
}

track vocal_trk = lead_vox -> vocal.synth() -> master

check vocal_trk: prosody(max_phrase = 5.0s)
"#;
    // A check on a target that does not exist is a compile error.
    let typo_path = tmp.path().join("typo_target.mz");
    std::fs::write(
        &typo_path,
        format!("{source}check missing_trk: prosody(max_phrase = 5.0s)\n"),
    )
    .unwrap();
    assert!(run_check_with_options(&typo_path, &CheckOptions::default()).is_err());
    std::fs::write(&src_path, source).unwrap();

    let (report, failed) = run_check_with_options(&src_path, &CheckOptions::default()).unwrap();
    assert!(
        !failed,
        "warnings must not cause non-zero check failure; report:\n{report}"
    );
    assert!(
        report.contains("warning[check:prosody.stress_meter]: target `vocal_trk`"),
        "expected track-named prosody stress warning in check output, got:\n{report}"
    );
    assert!(
        report.contains("ok: prosody_warn"),
        "expected summary line alongside warnings, got:\n{report}"
    );
}

#[test]
fn vocal_synth_requests_merge_partial_vibrato_without_cross_section_bleed_and_read_std_seed() {
    let std_vocals = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../std/vocals.mz")
        .canonicalize()
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let src_path = tmp.path().join("vocal_partial_vib.mz");
    std::fs::write(
        &src_path,
        format!(
            r#"piece vocal_partial_vib
use "{}" as vocals
meter 4/4
tempo 120bpm
key C major
form verse:1 bridge:1 chorus:1
harmony verse = | Cmaj7 |
harmony bridge = | Am7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | c5:h d5:h | }}
  lyrics "hold on"
}}

part lead_vox in bridge : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | e5:h f5:h | }}
  lyrics "stay warm"
  with {{ vibrato_depth: 40c }}
}}

part lead_vox in chorus : Vocal(voice = "alto_warm", mode = Melody) {{
  score {{ | g5:h a5:h | }}
  lyrics "fly high"
  with vibrato(rate = 6.2Hz, depth = 48c, delay = 110ms)
}}

let seeded_pat = vocals.seed(score {{ | c5:h d5:h | }}, 9001)
part seeded_vox in verse : Vocal(voice = "alto_warm", mode = Melody) = seeded_pat

track vocal = lead_vox -> vocal.synth(vibrato_rate = 5.0Hz) -> master
track seeded = seeded_vox -> vocal.synth(seed = 42) -> master
"#,
            std_vocals.display()
        ),
    )
    .unwrap();

    let ws = compile_or_report(&src_path).unwrap();
    let topo = ensure_renderable_topology(&ws);
    let total_frames = muz_render::total_piece_frames(&topo, DEFAULT_SAMPLE_RATE);

    let vocal_tr = topo.tracks.iter().find(|t| t.track_id == "vocal").unwrap();
    let vocal_dev = topo
        .devices
        .iter()
        .find(|d| Some(d.node_id) == vocal_tr.instrument_node)
        .unwrap();
    let lead_part = &ws.parts["lead_vox"].score;
    let lead_perf = ws.parts.get("lead_vox").map(|p| &p.performance);
    let lead_performed = lower_part_performed(lead_part, lead_perf, &topo.spine).unwrap();

    let reqs = build_vocal_synth_requests(
        &ws,
        "lead_vox",
        Some(vocal_dev),
        &lead_performed.tones,
        DEFAULT_SAMPLE_RATE,
        total_frames,
    )
    .unwrap();
    assert_eq!(reqs.len(), 1);
    let notes = &reqs[0].notes;
    assert_eq!(notes.len(), 6);

    // Verse (notes 0..2): inherits device vibrato_rate=5.0Hz + default depth/delay; NO chorus bleed!
    for n in &notes[0..2] {
        assert!(
            (n.vibrato_rate_hz - 5.0).abs() < 1e-4,
            "verse rate={}",
            n.vibrato_rate_hz
        );
        assert!(
            (n.vibrato_depth_cents - DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS).abs() < 1e-3,
            "chorus vibrato bled into verse: depth={}",
            n.vibrato_depth_cents
        );
        assert!(
            (n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4,
            "chorus vibrato bled into verse: delay={}",
            n.vibrato_delay_s
        );
    }

    // Bridge (notes 2..4): partial `with { vibrato_depth: 40c }` merges over device rate=5.0Hz & default delay
    for n in &notes[2..4] {
        assert!(
            (n.vibrato_rate_hz - 5.0).abs() < 1e-4,
            "bridge rate={}",
            n.vibrato_rate_hz
        );
        assert!(
            (n.vibrato_depth_cents - 40.0).abs() < 1e-3,
            "bridge depth={}",
            n.vibrato_depth_cents
        );
        assert!(
            (n.vibrato_delay_s - DEFAULT_VOCAL_VIBRATO_DELAY_S).abs() < 1e-4,
            "bridge delay={}",
            n.vibrato_delay_s
        );
    }

    // Chorus (notes 4..6): explicit full vibrato
    for n in &notes[4..6] {
        assert!((n.vibrato_rate_hz - 6.2).abs() < 1e-4);
        assert!((n.vibrato_depth_cents - 48.0).abs() < 1e-3);
        assert!((n.vibrato_delay_s - 0.11).abs() < 1e-4);
    }

    // `std/vocals.mz::seed(pat, 9001)` overrides device seed=42 cleanly
    let seeded_tr = topo.tracks.iter().find(|t| t.track_id == "seeded").unwrap();
    let seeded_dev = topo
        .devices
        .iter()
        .find(|d| Some(d.node_id) == seeded_tr.instrument_node)
        .unwrap();
    let seeded_part = &ws.parts["seeded_vox"].score;
    let seeded_perf = ws.parts.get("seeded_vox").map(|p| &p.performance);
    let seeded_performed = lower_part_performed(seeded_part, seeded_perf, &topo.spine).unwrap();
    let seeded_reqs = build_vocal_synth_requests(
        &ws,
        "seeded_vox",
        Some(seeded_dev),
        &seeded_performed.tones,
        DEFAULT_SAMPLE_RATE,
        total_frames,
    )
    .unwrap();
    assert_eq!(seeded_reqs.len(), 1);
    assert_eq!(seeded_reqs[0].seed, Some(9001));
}

#[test]
fn vocal_fallback_warning_reports_unconfigured_and_explicit_builtin_backends() {
    use muz_plugins::VocalRenderOutput;
    use muz_plugins::vocal_runner::{
        VocalBackend, VocalBackendOrigin, VocalBackendResolution, VocalSource,
    };
    let warning = |resolution: &VocalBackendResolution, output, has_lyrics| {
        resolution
            .builtin_fallback_reason(output, has_lyrics)
            .map(|reason| {
                RenderWarning::VocalBuiltin {
                    part: "lead_vox".to_owned(),
                    reason,
                }
                .to_string()
            })
    };

    let builtin_out = VocalRenderOutput {
        sample_rate: DEFAULT_SAMPLE_RATE,
        left: vec![0.0; 128],
        right: vec![0.0; 128],
        cache_hit: false,
        audio_path: None,
        phrases: Vec::new(),
        source: VocalSource::BuiltinFormant,
    };
    let ext_out = VocalRenderOutput {
        sample_rate: DEFAULT_SAMPLE_RATE,
        left: vec![0.0; 128],
        right: vec![0.0; 128],
        cache_hit: false,
        audio_path: None,
        phrases: Vec::new(),
        source: VocalSource::ExternalBackend,
    };

    let unconfigured = VocalBackendResolution {
        backend: VocalBackend::Builtin,
        origin: VocalBackendOrigin::UnconfiguredFallback {
            checked_config: Some(PathBuf::from("/tmp/empty-cfg/mz/vocals.json")),
        },
    };
    let warn_msg = warning(&unconfigured, &builtin_out, true)
        .expect("unconfigured lyric vocal fallback must warn");
    assert!(warn_msg.contains("lead_vox"), "got: {warn_msg}");
    assert!(
        warn_msg.contains("/tmp/empty-cfg/mz/vocals.json"),
        "got: {warn_msg}"
    );
    assert!(warn_msg.contains("MZ_VOCAL_BACKEND"), "got: {warn_msg}");
    assert!(
        warning(&unconfigured, &builtin_out, false).is_none(),
        "lyric-less vocal part must not emit unconfigured fallback warning"
    );

    let explicit_builtin = VocalBackendResolution {
        backend: VocalBackend::Builtin,
        origin: VocalBackendOrigin::EnvBuiltin,
    };
    let explicit_msg = warning(&explicit_builtin, &builtin_out, true)
        .expect("explicit builtin lyric vocal should emit notice");
    assert!(
        explicit_msg.contains("`builtin` vocal backend selected explicitly"),
        "got: {explicit_msg}"
    );

    let external = VocalBackendResolution {
        backend: VocalBackend::Builtin,
        origin: VocalBackendOrigin::EnvCommand,
    };
    assert!(
        warning(&external, &ext_out, true).is_none(),
        "external vocal render must not emit fallback warning"
    );
}

#[test]
fn staging_a_parameter_resolves_it_first_and_records_the_target_file() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = tmp.path().join("piece.mz");
    std::fs::write(
        &piece,
        "piece stage_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:w | } }\n\
part pad in a : Poly { score { | e4:w | } }\n\
track lead_trk = lead -> synth.studio() -> band @ -3dB\n\
track pad_trk = pad -> synth.studio() -> band @ -3dB\n\
bus band = [fx.comp(ratio = 2)] -> master @ -1dB\n",
    )
    .unwrap();
    // Hyphen-leading values parse as numbers, not flags.
    assert!(
        Cli::try_parse_from([
            "mz",
            "stage",
            "piece.mz",
            "--summary",
            "s",
            "--node",
            "lead_trk",
            "--param",
            "gain_db",
            "--from",
            "-3",
            "--to",
            "-6",
        ])
        .is_ok()
    );
    let op = |node: &str, param: &str, from: f32, to: f32| ParamOverrideOp {
        scope: None,
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: param.into(),
        from_value: from,
        to_value: to,
    };
    let target = collab_target_file(&piece);
    assert_eq!(target.as_deref(), Some("piece.mz"));
    let stage = |op, ack: Vec<String>| {
        run_stage_param(tmp.path(), "s".into(), op, target.clone(), ack, None)
    };
    // Unknown device, stale source value and an unacknowledged shared bus are refused now.
    let err = stage(op("lead_trk.nowhere", "ratio", 2.0, 3.0), vec![]).unwrap_err();
    assert!(err.to_string().starts_with("store.param_anchor"), "{err:#}");
    let err = stage(op("lead_trk", "gain_db", -1.0, -6.0), vec![]).unwrap_err();
    assert!(err.to_string().contains("staged from"), "{err:#}");
    let err = stage(op("band", "gain_db", -1.0, -2.0), vec![]).unwrap_err();
    assert!(err.to_string().contains("shared"), "{err:#}");
    let store = CollaborationStore::open(tmp.path()).unwrap();
    assert!(store.list_changes().unwrap().is_empty());

    stage(op("band", "gain_db", -1.0, -2.0), vec!["band".into()]).unwrap();
    stage(op("lead_trk", "gain_db", -3.0, -6.0), vec![]).unwrap();
    let staged = store.list_changes().unwrap();
    assert_eq!(staged.len(), 2);
    assert!(
        staged
            .iter()
            .all(|c| c.target_file.as_deref() == Some("piece.mz"))
    );
}

#[test]
fn dawproject_export_writes_the_bundle_with_stems_and_the_smf_adapter() {
    let tmp = tempfile::tempdir().unwrap();
    let piece = tmp.path().join("piece.mz");
    std::fs::write(
        &piece,
        "piece export_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n\
part lead in a : Poly { score { | c4:q e4:q g4:h | } }\n\
track lead_trk = lead -> synth.studio() -> master @ -3dB\n",
    )
    .unwrap();
    let bundle = tmp.path().join("out/piece.dawproject");
    run_dawproject(&piece, &bundle, false, true, false).unwrap();
    // Zip entry names are stored uncompressed in the archive's headers.
    let bytes = std::fs::read(&bundle).unwrap();
    let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
    assert!(bytes.starts_with(b"PK"));
    assert!(has(b"project.xml"));
    assert!(has(b".wav"), "stems are embedded");

    let mid = tmp.path().join("out/piece.mid");
    run_dawproject(&piece, &mid, false, false, false).unwrap();
    assert!(std::fs::read(&mid).unwrap().starts_with(b"MThd"));
    assert!(run_dawproject(&piece, &mid, false, true, false).is_err());
}

#[test]
fn eval_reports_every_layer_without_choosing_the_first_instrument() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("layers.mz");
    let report = |a: &str, b: &str| {
        std::fs::write(&path,format!("piece layers\nmeter 4/4\ntempo 120bpm\nform a:1\npart lead in a : Poly {{\n score {{ | g4:h a4:h | }}\n with vibrato(5Hz, 20c, 30ms)\n}}\n{a}\n{b}\n")).unwrap();
        serde_json::from_str::<serde_json::Value>(&run_eval(&path, true).unwrap()).unwrap()
    };
    let a = "track synth_layer = lead -> synth.studio() -> master";
    let b = "track bow_layer = lead -> synth.string_instrument() -> master";
    let first = report(a, b);
    let last = report(b, a);
    for key in [
        "track_performances",
        "performed",
        "target_performances",
        "ambiguous_parts",
        "failing_checks",
    ] {
        assert_eq!(first[key], last[key], "{key}");
    }
    assert_eq!(first["track_performances"]["bow_layer"], "lead/violin/1");
    assert_eq!(first["track_performances"]["synth_layer"], "lead/generic");
    assert_eq!(
        first["ambiguous_parts"]["lead"],
        serde_json::json!(["lead/generic", "lead/violin/1"])
    );
    let violin = &first["target_performances"]["lead/violin/1"];
    assert_eq!(violin["string_plan"]["notes"].as_array().unwrap().len(), 2);
    assert_eq!(first["performed"]["lead"]["tones"], violin["tones"]);
    assert_ne!(first["performed"]["lead"]["gestures"], violin["gestures"]);
}

#[test]
fn vocal_export_rejects_an_ambiguous_choice_before_creating_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("layers.mz");
    let out = dir.path().join("vocals");
    std::fs::write(
        &path,
        r#"piece layers
meter 4/4
tempo 120bpm
form a:1
part line in a : Vocal(voice = "alto", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}
track second = line -> vocal.synth() -> master
track first = line -> vocal.synth() -> master
track keys = line -> synth.studio() -> master
"#,
    )
    .unwrap();
    let err = run_vocals(&path, Some(&out), false, None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("first, second") && err.contains("--track"),
        "{err}"
    );
    let err = run_vocals(&path, Some(&out), false, Some("keys"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("no vocal track"), "{err}");
    assert!(!out.exists());
}
