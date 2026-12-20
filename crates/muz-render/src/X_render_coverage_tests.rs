//! Instrument coverage: expression lanes, keyswitches and keys an instrument
//! does not answer are warnings before rendering, and the render names the
//! keyswitch behind notes that went silent.

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;

const RATE: u32 = DEFAULT_SAMPLE_RATE;

fn compile(dir: &Path, src: &str) -> CompiledWorkspace {
    let path = dir.join("piece.mz");
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn coverage(ws: &CompiledWorkspace) -> Vec<CoverageIssue> {
    instrument_coverage(ws, &ensure_renderable_topology(ws))
}

fn prepare(ws: &CompiledWorkspace) -> PreparedRender {
    PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

/// Two seconds of a 220 Hz sine.
fn write_sample(path: &Path) {
    let n = RATE as usize * 2;
    let tone: Vec<f32> = (0..n)
        .map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / RATE as f32).sin() * 0.5)
        .collect();
    muz_kernels::write_wav_stereo(path, RATE, &tone, &tone).unwrap();
}

const HEAD: &str = "piece cov\nmeter 4/4\ntempo 120bpm\nform a:1\n";

/// A tuning curve on `synth.studio`, which reads no tuning lane, is W0351
/// at check and in the render's warnings; the same part without it is not.
#[test]
fn a_tuning_lane_the_studio_synth_ignores_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        &format!(
            "{HEAD}let line = score {{ | c4:q e4:q g4:q c5:q | }}\n\
             part pad in a : Poly = line.express({{ tuning: [[0.0, 0.5], [1.0, 0.0]] }})\n\
             track pad_trk = pad -> synth.studio() -> master\n"
        ),
    );
    let issues = coverage(&ws);
    assert_eq!(issues.len(), 1, "{issues:#?}");
    let issue = &issues[0];
    assert_eq!(issue.code(), "W0351");
    assert_eq!(issue.kind, CoverageKind::UnconsumedLanes { lanes: vec![3] });
    assert_eq!(issue.device, "pad_trk.instrument");
    let text = issue.to_string();
    assert!(
        text.contains("`tuning`") && text.contains("synth.studio") && text.contains("`pad`"),
        "{text}"
    );
    let prepared = prepare(&ws);
    assert!(
        prepared
            .warnings
            .iter()
            .any(|w| w.code() == "W0351" && w.to_string() == text),
        "{:?}",
        prepared.warnings
    );

    let plain = compile(
        dir.path(),
        &format!(
            "{HEAD}part pad in a : Poly = score {{ | c4:q e4:q g4:q c5:q | }}\n\
             track pad_trk = pad -> synth.studio() -> master\n"
        ),
    );
    assert_eq!(coverage(&plain), []);
}

#[test]
fn seeking_into_a_woodwind_swell_resumes_the_pressure_and_brightness_ramps() {
    use muz_types::{GestureKind, ParamIdx};
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        &format!(
            "{HEAD}let line = score {{ | g4:w | }}\n\
             part solo in a : Mono = line.gate(100%).express({{ pressure: [[0, 1], [1, 0]], brightness: [[0, 0], [1, 1]] }})\n\
             track wind = solo -> synth.woodwind(profile = \"oboe\") -> master\n"
        ),
    );
    assert_eq!(coverage(&ws), []);
    let p = prepare(&ws);
    let node = p.topology.tracks[0].instrument_node.unwrap();
    let at_half = p.schedule.initial_state_at(node, u64::from(RATE));
    for (param, end) in [(ParamIdx(7), 0.), (ParamIdx(6), 1.)] {
        assert!(at_half.iter().any(|e| matches!(
            e.kind,
            GestureKind::VoiceExpression { param: lane, value: 0.5, .. } if lane == param
        )));
        assert!(at_half.iter().any(|e| matches!(
            e.kind,
            GestureKind::VoiceExpressionRamp { param: lane, target, duration_frames, .. }
                if lane == param && target == end && duration_frames == RATE
        )));
    }
}

/// Pressure, brightness and vibrato on a zone sampler (which reads none of
/// them) are named; volume, which it reads, is not.
#[test]
fn sampler_lanes_it_does_not_read_are_named() {
    let dir = tempfile::tempdir().unwrap();
    write_sample(&dir.path().join("tone.wav"));
    let ws = compile(
        dir.path(),
        &format!(
            "{HEAD}let line = score {{ | c4:h c4:h | }}\n\
             part p in a : Poly = line.express({{ volume: 0.5, pressure: 0.1, brightness: 0.05, vibrato: 1.0 }})\n\
             track t = p -> sampler.zones([{{ path: \"tone.wav\", keys: [0, 127], root: 60 }}]) -> master\n"
        ),
    );
    let issues = coverage(&ws);
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert_eq!(
        issues[0].kind,
        CoverageKind::UnconsumedLanes {
            lanes: vec![5, 6, 7]
        }
    );
    let text = issues[0].to_string();
    assert!(
        text.contains("`vibrato`, `brightness`, `pressure` expression lanes"),
        "{text}"
    );
}

/// The keyswitched program of the friction report: two articulations on
/// keys 24 and 25 inside a declared 24..29 range.
fn write_keyswitched_program(dir: &Path) {
    write_sample(&dir.join("tone.wav"));
    std::fs::write(
        dir.join("ks.sfz"),
        "<global> sw_lokey=24 sw_hikey=29 sw_default=24\n\
         <group> sw_last=24\n<region> sample=tone.wav lokey=48 hikey=84 pitch_keycenter=60\n\
         <group> sw_last=25 ampeg_release=0.01\n<region> sample=tone.wav lokey=48 hikey=84 pitch_keycenter=60 volume=-6\n",
    )
    .unwrap();
}

fn keyswitched_piece(ks: &[(&str, u8)]) -> String {
    let mut src = format!("{HEAD}let line = score {{ | c4:h c4:h | }}\n");
    for (name, key) in ks {
        src.push_str(&format!(
            "part {name} in a : Poly = line.map_notes(fn(n) => {{ ks: {key} }})\n\
             track t{name} = {name} -> sampler.sfz(\"ks.sfz\") -> master @ -6dB\n"
        ));
    }
    src
}

/// A per-note `ks` that selects none of the program's articulations is
/// W0352 naming the keyswitch and the program's keyswitches; the ones it
/// declares are not. A note the program has no region for is W0353.
#[test]
fn keyswitches_that_select_nothing_and_unmapped_keys_are_warnings() {
    let dir = tempfile::tempdir().unwrap();
    write_keyswitched_program(dir.path());
    let ws = compile(
        dir.path(),
        &keyswitched_piece(&[("p", 24), ("q", 25), ("g", 27), ("o", 40)]),
    );
    let issues = coverage(&ws);
    let keyswitch = |track: &str| {
        issues
            .iter()
            .find(|i| i.track == track && i.code() == "W0352")
            .map(|i| i.kind.clone())
    };
    assert_eq!(keyswitch("tp"), None, "{issues:#?}");
    assert_eq!(keyswitch("tq"), None, "{issues:#?}");
    assert_eq!(
        keyswitch("tg"),
        Some(CoverageKind::UnselectedKeyswitch {
            switches: vec![27],
            articulations: vec![24, 25],
            silences: true,
            notes: 2,
        })
    );
    assert!(keyswitch("to").is_some(), "{issues:#?}");
    let text = issues.iter().find(|i| i.track == "tg").unwrap().to_string();
    assert!(
        text.contains("keyswitch 27") && text.contains("its keyswitches are 24, 25"),
        "{text}"
    );
    assert_eq!(issues.len(), 2, "{issues:#?}");

    let low = compile(
        dir.path(),
        &format!(
            "{HEAD}part p in a : Poly = score {{ | c2:h c4:h | }}\n\
             track t = p -> sampler.sfz(\"ks.sfz\") -> master\n"
        ),
    );
    let issues = coverage(&low);
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert_eq!(issues[0].code(), "W0353");
    assert_eq!(
        issues[0].kind,
        CoverageKind::UnansweredKeys {
            keys: vec![36],
            notes: 1
        }
    );
    assert!(issues[0].to_string().contains("MIDI 36"), "{}", issues[0]);
}

/// The render's W0369 for notes silenced by a keyswitch that selects no
/// articulation names that keyswitch, not only the (mapped) key.
#[test]
fn unanswered_notes_after_a_keyswitch_name_it() {
    let dir = tempfile::tempdir().unwrap();
    write_keyswitched_program(dir.path());
    let ws = compile(dir.path(), &keyswitched_piece(&[("g", 27)]));
    let mut prepared = prepare(&ws);
    let out = prepared.render(&RenderRequest::full()).unwrap();
    let found: Vec<_> = out
        .warnings
        .iter()
        .filter(|w| w.code() == "W0369")
        .collect();
    assert_eq!(found.len(), 1, "{:?}", out.warnings);
    assert!(
        matches!(
            found[0],
            RenderWarning::UnansweredNotes { keys, keyswitch: Some(miss), .. }
                if keys == &[60] && miss.switches == [27] && miss.keys == [60]
                    && miss.articulations == [24, 25]
        ),
        "{:?}",
        found[0]
    );
    let text = found[0].to_string();
    assert!(
        text.contains("keyswitch 27") && text.contains("MIDI 60 is mapped"),
        "{text}"
    );
}

/// The bowed string reads keys 0-5 and 24-29 as articulations; any other
/// keyswitch changes nothing. An instrument without articulations says so.
#[test]
fn keyswitches_on_instruments_without_that_articulation() {
    let dir = tempfile::tempdir().unwrap();
    let src = |device: &str, key: u8| {
        format!(
            "{HEAD}part p in a : Poly = score {{ | c4:h c4:h | }}.map_notes(fn(n) => {{ ks: {key} }})\n\
             track t = p -> {device} -> master\n"
        )
    };
    let bowed = |key| coverage(&compile(dir.path(), &src("synth.string_instrument()", key)));
    assert_eq!(bowed(28), []);
    let issues = bowed(40);
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert!(
        matches!(&issues[0].kind, CoverageKind::UnselectedKeyswitch { switches, silences: false, .. } if switches == &[40]),
        "{issues:#?}"
    );
    let issues = coverage(&compile(dir.path(), &src("synth.studio()", 28)));
    assert_eq!(issues.len(), 1, "{issues:#?}");
    assert!(
        issues[0]
            .to_string()
            .contains("has no keyswitched articulations"),
        "{}",
        issues[0]
    );
}

/// Keys nothing answers are said once in a render: by its count of the notes
/// played into silence (W0369), not again as the static W0353 `mz check`
/// gives for them.
#[test]
fn unanswered_keys_are_reported_once_by_a_render() {
    let dir = tempfile::tempdir().unwrap();
    write_keyswitched_program(dir.path());
    let ws = compile(
        dir.path(),
        &format!(
            "{HEAD}part p in a : Poly = score {{ | c2:h c4:h | }}\n\
             track t = p -> sampler.sfz(\"ks.sfz\") -> master\n"
        ),
    );
    assert_eq!(
        coverage(&ws).iter().map(|i| i.code()).collect::<Vec<_>>(),
        ["W0353"]
    );
    let mut prepared = prepare(&ws);
    assert!(
        prepared.warnings.iter().all(|w| w.code() != "W0353"),
        "{:?}",
        prepared.warnings
    );
    let out = prepared.render(&RenderRequest::full()).unwrap();
    let silent: Vec<_> = out
        .warnings
        .iter()
        .filter(|w| matches!(w, RenderWarning::UnansweredNotes { keys, .. } if keys == &[36]))
        .collect();
    assert_eq!(silent.len(), 1, "{:?}", out.warnings);
    assert!(out.warnings.iter().all(|w| w.code() != "W0353"));
}

#[test]
fn inspection_and_preparation_share_both_layers() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        r#"piece layers
meter 4/4
tempo 120bpm
form a:1
part line in a : Poly {
  score { | g4:h a4:h | }
  with vibrato(5Hz, 20c, 30ms)
}
track keys = line -> synth.studio() -> master
track violin = line -> synth.string_instrument() -> master
track unison = line -> synth.string_instrument() -> master
"#,
    );
    let plan = muz_perform::PerformancePlan::owned(&ws, ensure_renderable_topology(&ws));
    let clone = plan.clone();
    let _ = muz_perform::planned_events(&plan);
    assert_eq!(clone.lowering_count(), 2);
    let _ = planned_coverage(&plan);
    let p = PreparedRender::prepare_planned(plan, &PrepareOptions::default()).unwrap();
    assert_eq!(clone.lowering_count(), 2);
    assert_eq!(p.topology.tracks.len(), 3);
}
