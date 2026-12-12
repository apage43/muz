//! Variations on the CLI's render fixes: section-only and named-section check
//! scopes, and stems of a middle section in both formats.

use crate::cli_check::{CheckOptions, run_check_with_options};
use crate::cli_render::{RenderArgs, run_render};
use crate::cli_stems::{StemArgs, StemFormat, run_stems};
use muz_kernels::write_wav_stereo;
use muz_render::{Checkpoints, RenderError};
use muz_types::{GateMetric, GateSeverity};
use std::path::{Path, PathBuf};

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

/// A loud bar, a silent bar and a loud bar. One loudness floor applies to
/// every section render and never to the full piece; another applies only to
/// renders of `quiet`.
const SCOPED: &str = r#"piece scoped
meter 4/4
tempo 120bpm
form loud:1 quiet:1 loud:1

part keys : Poly {
  score { | c4:w | r:w | e4:w | }
}
track keys = keys -> synth.studio(release = 1ms) -> master

check master: lufs(> -40LUFS, scope = section), lufs(< -200LUFS, scope = "quiet")
"#;

fn lufs_rows(piece: &Path, section: Option<&str>, store: &Path) -> (Vec<GateMetric>, bool) {
    let (json, failed) = run_check_with_options(
        piece,
        &CheckOptions {
            audio: true,
            section,
            json: true,
            checkpoints: Checkpoints::Dir(store.to_path_buf()),
            ..Default::default()
        },
    )
    .unwrap();
    let rows: Vec<GateMetric> = crate::check_report::metrics_from_json(&json).unwrap();
    (
        rows.into_iter()
            .filter(|m| m.target == "master" && m.gate_id == "lufs")
            .collect(),
        failed,
    )
}

#[test]
fn section_and_named_section_scopes_pick_the_renders_they_judge() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("scoped.mz");
    let store = dir.path().join("checkpoints");
    std::fs::write(&piece, SCOPED).unwrap();

    // The full piece: neither rule applies.
    let (rows, failed) = lufs_rows(&piece, None, &store);
    assert!(rows.is_empty(), "{rows:#?}");
    assert!(!failed);

    // `loud#2` (a repeated name): the section floor applies and passes; the
    // rule for `quiet` does not apply.
    let (rows, failed) = lufs_rows(&piece, Some("loud#2"), &store);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0].section.as_deref(), Some("loud#2"));
    assert_eq!(rows[0].severity, GateSeverity::Pass);
    assert!(!failed);

    // `quiet`: both apply; the silent section fails the floor.
    let (rows, failed) = lufs_rows(&piece, Some("quiet"), &store);
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert!(rows.iter().all(|r| r.section.as_deref() == Some("quiet#1")));
    assert!(failed);
}

#[test]
fn stems_of_a_middle_section_match_the_full_render_in_both_formats() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("scoped.mz");
    std::fs::write(&piece, SCOPED).unwrap();
    let checkpoints = Checkpoints::Dir(dir.path().join("checkpoints"));
    let only = vec!["keys".to_owned(), "master".to_owned()];
    let full_dir = dir.path().join("full");
    run_stems(
        &piece,
        &StemArgs {
            out_dir: Some(&full_dir),
            only: &only,
            format: StemFormat::Wav,
            checkpoints: checkpoints.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    let section_dir = dir.path().join("loud2");
    let message = run_stems(
        &piece,
        &StemArgs {
            out_dir: Some(&section_dir),
            only: &only,
            section: Some("loud#2"),
            format: StemFormat::Both,
            checkpoints,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        message.contains("1 track + 1 bus WavPack + WAV stem(s) of section `loud#2`"),
        "{message}"
    );
    let mut names: Vec<String> = std::fs::read_dir(&section_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["bus_master.wav", "bus_master.wv", "keys.wav", "keys.wv"]
    );
    // The last section takes the piece's tail; its first 96 000 frames are
    // the full render's frames 192 000..288 000.
    for name in ["keys.wav", "bus_master.wav"] {
        let full = read_wav(&full_dir.join(name));
        let section = read_wav(&section_dir.join(name));
        assert!(section.0.len() >= 96_000, "{name}");
        assert_eq!(
            bits(&section.0),
            bits(&full.0[192_000..192_000 + section.0.len()]),
            "{name}"
        );
    }
}

/// A sampled part whose sample is NaN, sounding from the second beat.
fn nan_piece(dir: &Path) -> PathBuf {
    let nan = vec![f32::NAN; 48_000];
    write_wav_stereo(&dir.join("nan.wav"), 48_000, &nan, &nan).unwrap();
    let path = dir.join("nan.mz");
    std::fs::write(
        &path,
        r#"piece nan_cli
meter 4/4
tempo 120bpm
form a:1 b:1

let broken = sampler.zones([
  { path: "nan.wav", root: C4, lokey: C0, hikey: C8 }
])

part p : Mono {
  score { | r:q c4:h. | c4:w | }
}
track t = p -> broken -> master

check master: true_peak(< 0dBTP)
"#,
    )
    .unwrap();
    path
}

/// DESIGN 18: non-finite audio is an error at render time and a failed check.
#[test]
fn non_finite_audio_fails_render_with_its_source_and_fails_check() {
    let dir = tempfile::tempdir().unwrap();
    let piece = nan_piece(dir.path());
    let wav = dir.path().join("nan.wav.out.wav");
    let error = run_render(
        &piece,
        &RenderArgs {
            out: Some(&wav),
            ..Default::default()
        },
    )
    .unwrap_err();
    let Some(RenderError::NonFinite { frame, source, .. }) = error
        .downcast_ref::<crate::errors::Coded<RenderError>>()
        .map(|c| &c.0)
    else {
        panic!("{error:#}");
    };
    // The note starts on the second beat.
    assert!((24_000..24_256).contains(frame), "{frame}");
    assert_eq!(source.as_deref(), Some("t.instrument"), "{error}");
    assert!(error.to_string().starts_with("error[E0524]"), "{error}");
    assert!(!wav.exists(), "no audio is written");

    for section in [None, Some("b")] {
        let (json, failed) = run_check_with_options(
            &piece,
            &CheckOptions {
                audio: true,
                section,
                json: true,
                checkpoints: Checkpoints::Dir(dir.path().join("checkpoints")),
                ..Default::default()
            },
        )
        .expect("a check reports the render failure as a failed check");
        assert!(failed);
        let rows: Vec<GateMetric> = crate::check_report::metrics_from_json(&json).unwrap();
        let row = rows
            .iter()
            .find(|m| m.gate_id == "render.non_finite")
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(row.severity, GateSeverity::Fail);
        assert_eq!(row.target, "master");
        assert_eq!(row.section.as_deref(), section.map(|_| "b#1"));
    }
}

#[test]
fn a_recording_receipt_identifies_the_written_file_and_portable_score() {
    let dir = tempfile::tempdir().unwrap();
    let render = |folder: &str, src: &str| {
        let root = dir.path().join(folder);
        std::fs::create_dir_all(&root).unwrap();
        let piece = root.join("piece.mz");
        let wav = root.join("copy.wav");
        std::fs::write(&piece, src).unwrap();
        let message = run_render(
            &piece,
            &RenderArgs {
                out: Some(&wav),
                receipt: true,
                tail: Some(0.25),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(message.contains("copy.wav.receipt.json"));
        let receipt: muz_proto::RecordingReceipt =
            serde_json::from_slice(&std::fs::read(root.join("copy.wav.receipt.json")).unwrap())
                .unwrap();
        assert_eq!(
            receipt.file_sha256.unwrap(),
            muz_render::file_sha256(&wav).unwrap()
        );
        assert_eq!(receipt.tail_frames, 12000);
        assert_eq!(receipt.overrides["tail_s"], "0.25");
        assert_eq!(receipt.checkpoint, "full_render");
        (
            receipt.identity,
            receipt.realization_sha256,
            receipt.pcm_sha256,
        )
    };
    let a = render("a", SCOPED);
    assert_eq!(a, render("b", SCOPED));
    let comment = render("c", &format!("// note\n{SCOPED}"));
    assert_ne!(comment.0.source_sha256, a.0.source_sha256);
    assert_eq!(comment.1, a.1);
    assert_eq!(comment.2, a.2);
    let changed = render("d", &SCOPED.replace("e4:w", "g4:w"));
    assert_ne!(changed.1, a.1);
    assert_ne!(changed.2, a.2);
}
