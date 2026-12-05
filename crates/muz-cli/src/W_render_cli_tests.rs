//! `mz render`, `mz stems` and `mz check --audio` through muz-render.

use crate::cli_check::{CheckOptions, run_check_with_options};
use crate::cli_render::{RenderArgs, run_render};
use crate::cli_stems::{StemArgs, StemFormat, run_stems};
use muz_kernels::write_wav_stereo;
use muz_render::{Checkpoints, RenderError};
use muz_types::{GateMetric, GateSeverity};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

/// A sustained sample: four seconds of a 220 Hz sine.
fn write_tone(path: &Path) {
    let n = RATE as usize * 4;
    let tone: Vec<f32> = (0..n)
        .map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / RATE as f32).sin() * 0.5)
        .collect();
    write_wav_stereo(path, RATE, &tone, &tone).unwrap();
}

/// Three bars at 120 bpm (96 000 frames each). In `a` a sampled note is
/// struck two beats before `b` and held into it, and a pickup is struck one
/// beat before `b`; nothing starts inside `b`.
const HELD: &str = r#"piece held_cli
meter 4/4
tempo 120bpm
form a:1 b:1 c:1
tail 0.5s

let strings = sampler.zones([
  { path: "tone.wav", root: A3, lokey: C0, hikey: C8, gain_db: 0dB }
])

part held : Poly {
  score { | r:h a3~:h | a3:h r:h | c4:w | }
}
part pickup : Poly {
  score { | r:h. e4~:q | e4:q r:h. | r:w | }
}

track held_trk = held -> strings -> master @ -6dB
track pickup_trk = pickup -> strings -> master @ -6dB
"#;

fn held_piece(dir: &Path) -> PathBuf {
    write_tone(&dir.join("tone.wav"));
    let path = dir.join("held.mz");
    std::fs::write(&path, HELD).unwrap();
    path
}

fn read_wav(path: &Path) -> (Vec<f32>, Vec<f32>) {
    let mut reader = hound::WavReader::open(path).unwrap();
    let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
    let left = samples.iter().step_by(2).copied().collect();
    let right = samples.iter().skip(1).step_by(2).copied().collect();
    (left, right)
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()))
}

#[test]
fn a_section_render_sounds_notes_held_into_it() {
    let dir = tempfile::tempdir().unwrap();
    let piece = held_piece(dir.path());
    let checkpoints = Checkpoints::Dir(dir.path().join("checkpoints"));
    let full_wav = dir.path().join("full.wav");
    let section_wav = dir.path().join("b.wav");
    run_render(
        &piece,
        &RenderArgs {
            out: Some(&full_wav),
            ..Default::default()
        },
    )
    .unwrap();
    let full = read_wav(&full_wav);
    // Cold, then resumed from the checkpoint the first render wrote.
    for expected in [
        "rendered from the start",
        "resumed from the checkpoint at 2.00s",
    ] {
        let message = run_render(
            &piece,
            &RenderArgs {
                out: Some(&section_wav),
                section: Some("b"),
                checkpoints: checkpoints.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            message.contains("section `b#1`: exact, frames 96000..192000"),
            "{message}"
        );
        assert!(message.contains(expected), "{message}");
        let section = read_wav(&section_wav);
        // `b` does not end the form: no tail.
        assert_eq!(section.0.len(), 96_000);
        assert!(
            peak(&section.0[..4_800]) > 0.05,
            "the held notes are missing"
        );
        assert_eq!(
            bits(&section.0),
            bits(&full.0[96_000..192_000]),
            "the section is not the same window of the full render"
        );
        assert_eq!(bits(&section.1), bits(&full.1[96_000..192_000]));
    }
}

#[test]
fn a_preview_says_it_restarted_and_re_attacked_earlier_notes() {
    let dir = tempfile::tempdir().unwrap();
    let piece = held_piece(dir.path());
    let wav = dir.path().join("b.wav");
    let message = run_render(
        &piece,
        &RenderArgs {
            out: Some(&wav),
            section: Some("b"),
            preview: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        message.contains("section `b#1`: preview, not exact"),
        "{message}"
    );
    assert!(
        message.contains("cold start at 1.00s (frame 47872)"),
        "{message}"
    );
    assert!(message.contains("re-attacked"), "{message}");
    assert!(message.contains("anything ringing from earlier is missing"));
    assert_eq!(read_wav(&wav).0.len(), 96_000);

    let error = run_render(
        &piece,
        &RenderArgs {
            out: Some(&wav),
            preview: true,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("--section"), "{error}");
}

#[test]
fn unknown_sections_are_typed_errors() {
    let dir = tempfile::tempdir().unwrap();
    let piece = held_piece(dir.path());
    let error = run_render(
        &piece,
        &RenderArgs {
            out: Some(&dir.path().join("x.wav")),
            section: Some("bridge"),
            checkpoints: Checkpoints::Off,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            error
                .downcast_ref::<crate::errors::Coded<RenderError>>()
                .map(|c| &c.0),
            Some(RenderError::UnknownSection { .. })
        ),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .starts_with("error[E0526]: unknown section `bridge`")
    );
}

/// A loud bar and a silent bar; the master's loudness floor applies to the
/// whole piece only, its peak ceiling to every scope, and a bus is checked.
const SCOPES: &str = r#"piece scopes
meter 4/4
tempo 120bpm
form loud:1 quiet:1

bus keys_bus = [fx.gain(gain_db = 0dB)] -> master

part keys : Poly {
  score { | c4:w | r:w | }
}
track keys = keys -> synth.studio(release = 1ms) -> keys_bus

check master: lufs(> -40LUFS, scope = full), true_peak(< 0dBTP)
check keys_bus: true_peak(< 0dBTP)
"#;

fn check(piece: &Path, section: Option<&str>, checkpoints: &Path) -> (Vec<GateMetric>, bool) {
    let (json, failed) = run_check_with_options(
        piece,
        &CheckOptions {
            audio: true,
            section,
            json: true,
            checkpoints: Checkpoints::Dir(checkpoints.to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    (
        crate::check_report::metrics_from_json(&json).unwrap(),
        failed,
    )
}

fn row<'a>(rows: &'a [GateMetric], target: &str, gate: &str) -> Option<&'a GateMetric> {
    rows.iter()
        .find(|m| m.target == target && m.gate_id == gate)
}

#[test]
fn section_checks_skip_full_only_rules_and_measure_buses() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("scopes.mz");
    let store = dir.path().join("checkpoints");
    std::fs::write(&piece, SCOPES).unwrap();

    let (full, failed) = check(&piece, None, &store);
    assert!(!failed, "{full:#?}");
    assert_eq!(
        row(&full, "master", "lufs").unwrap().severity,
        GateSeverity::Pass
    );

    let (quiet, failed) = check(&piece, Some("quiet"), &store);
    assert!(!failed, "{quiet:#?}");
    assert!(row(&quiet, "master", "lufs").is_none(), "{quiet:#?}");
    let peak = row(&quiet, "master", "true_peak").unwrap();
    assert_eq!(peak.section.as_deref(), Some("quiet#1"));
    assert_eq!(peak.severity, GateSeverity::Pass);
    let bus = row(&quiet, "keys_bus", "true_peak").expect("the bus was not rendered");
    assert_eq!(bus.severity, GateSeverity::Pass);
    assert!(row(&quiet, "keys_bus", "target.unresolved").is_none());

    // The same floor on every scope fails the silent section.
    std::fs::write(&piece, SCOPES.replace("scope = full", "scope = any")).unwrap();
    let (quiet, failed) = check(&piece, Some("quiet"), &store);
    assert!(failed);
    assert_eq!(
        row(&quiet, "master", "lufs").unwrap().severity,
        GateSeverity::Fail
    );
}

#[test]
fn stems_export_selected_targets_sections_and_formats() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("scopes.mz");
    std::fs::write(&piece, SCOPES).unwrap();
    let checkpoints = Checkpoints::Dir(dir.path().join("checkpoints"));
    let stems = |out: &Path, only: &[String], section, format| {
        run_stems(
            &piece,
            &StemArgs {
                out_dir: Some(out),
                only,
                section,
                format,
                checkpoints: checkpoints.clone(),
                ..Default::default()
            },
        )
    };
    let names = |dir: &Path| -> BTreeSet<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    let only = |ids: &[&str]| ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

    let full_dir = dir.path().join("full");
    let message = stems(&full_dir, &only(&["keys"]), None, StemFormat::Wav).unwrap();
    assert!(
        message.starts_with("exported 1 WAV stem(s) to"),
        "{message}"
    );
    assert_eq!(names(&full_dir), BTreeSet::from(["keys.wav".to_owned()]));

    let bus_dir = dir.path().join("bus");
    let message = stems(&bus_dir, &only(&["keys_bus"]), None, StemFormat::Wavpack).unwrap();
    assert!(
        message.starts_with("exported 0 track + 1 bus WavPack stem(s) to"),
        "{message}"
    );
    assert_eq!(
        names(&bus_dir),
        BTreeSet::from(["bus_keys_bus.wv".to_owned()])
    );

    let section_dir = dir.path().join("loud");
    let message = stems(
        &section_dir,
        &only(&["keys", "keys_bus"]),
        Some("loud"),
        StemFormat::Wav,
    )
    .unwrap();
    assert!(
        message.contains("1 track + 1 bus WAV stem(s) of section `loud#1`"),
        "{message}"
    );
    let full = read_wav(&full_dir.join("keys.wav"));
    let loud = read_wav(&section_dir.join("keys.wav"));
    assert_eq!(loud.0.len(), 96_000);
    assert!(peak(&loud.0) > 0.01);
    assert_eq!(bits(&loud.0), bits(&full.0[..96_000]));
    assert_eq!(
        read_wav(&section_dir.join("bus_keys_bus.wav")).0.len(),
        96_000
    );

    let error = stems(&full_dir, &only(&["drums"]), None, StemFormat::Both).unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<crate::errors::Coded<RenderError>>().map(|c| &c.0),
            Some(RenderError::UnknownCapture { name, .. }) if name == "drums"
        ),
        "{error:#}"
    );
    assert!(error.to_string().starts_with("error[E0528]"), "{error}");
}
