//! The daemon worker renders through muz-render: performance modifiers, the
//! piece's declared tail and exact sections, sample-identical to a render
//! prepared directly.

use super::*;
use muz_render::{PreparedRender, RenderRequest};

/// Interleaved 32-bit float stereo WAV, as `write_wav_stereo` writes it.
pub(crate) fn read_float_wav(path: &Path) -> (Vec<f32>, Vec<f32>) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"RIFF");
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            let samples: Vec<f32> = bytes[at + 8..at + 8 + len]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            let left = samples.iter().step_by(2).copied().collect();
            let right = samples.iter().skip(1).step_by(2).copied().collect();
            return (left, right);
        }
        at += 8 + len + (len & 1);
    }
    panic!("no data chunk in {}", path.display());
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

/// Two one-bar sections at 120 bpm with a declared one-second tail. The
/// part is humanized and swung, and a note struck in `a` is held into `b`.
const PIECE: &str = r#"piece worker_probe
meter 4/4
tempo 120bpm
form a:1 b:1
tail 1s

part lead : Poly {
  score { | c4:q e4:q g4~:h | g4:q a4:e b4:e c5:h | }
  with humanize(time = 8ms, vel = 10%), swing(58%)
}

track lead_trk = lead -> synth.studio() -> master @ -6dB
"#;

fn render_target(dir: &Path, section: Option<&str>, name: &str) -> (Vec<f32>, Vec<f32>) {
    let wav = dir.join(name);
    let response = execute_with(
        dir,
        DaemonRequest::RenderTarget {
            path: dir.join("probe.mz").to_string_lossy().into_owned(),
            section: section.map(str::to_owned),
            out_path: Some(wav.to_string_lossy().into_owned()),
            preview: false,
            fresh: false,
        },
        &Checkpoints::Dir(dir.join("checkpoints")),
    )
    .unwrap();
    let DaemonResponse::RenderCompleted { frames, .. } = response else {
        panic!("{response:?}");
    };
    let audio = read_float_wav(&wav);
    assert_eq!(audio.0.len() as u64, frames);
    audio
}

#[test]
fn worker_renders_modifiers_and_the_declared_tail_through_the_shared_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("probe.mz"), PIECE).unwrap();
    let (left, right) = render_target(dir.path(), None, "full.wav");

    // Form (192 000 frames) plus exactly the declared one-second tail; the
    // old worker cut every render 0.25 s after the form.
    assert_eq!(left.len(), 192_000 + 48_000);

    // Identical to the pipeline prepared directly, which performs the
    // humanize and swing modifiers.
    let ws = muz_score::compile_target(&dir.path().join("probe.mz")).unwrap();
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions::default(),
    )
    .unwrap();
    let (l, r) = prepared.render(&RenderRequest::full()).unwrap().master;
    assert_eq!(bits(&left), bits(&l));
    assert_eq!(bits(&right), bits(&r));

    // Without the modifiers the piece sounds different, so the equality
    // above is evidence that the worker performed them.
    let plain = PIECE.replace("  with humanize(time = 8ms, vel = 10%), swing(58%)\n", "");
    let plain_dir = tempfile::tempdir().unwrap();
    std::fs::write(plain_dir.path().join("probe.mz"), plain).unwrap();
    let (plain_left, _) = render_target(plain_dir.path(), None, "plain.wav");
    assert_ne!(bits(&plain_left), bits(&left));
}

#[test]
fn worker_section_renders_are_the_exact_window_of_the_full_render() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("probe.mz"), PIECE).unwrap();
    let full = render_target(dir.path(), None, "full.wav");
    for (attempt, name) in ["b1.wav", "b2.wav"].into_iter().enumerate() {
        let section = render_target(dir.path(), Some("b"), name);
        // `b` ends the form, so it takes the same tail as the full render.
        assert_eq!(section.0.len(), 96_000 + 48_000);
        assert_eq!(
            bits(&section.0),
            bits(&full.0[96_000..]),
            "attempt {attempt}: left differs from the full render's window"
        );
        assert_eq!(bits(&section.1), bits(&full.1[96_000..]));
        // The note held across the boundary sounds from the first frame.
        let head = section.0[..2_400]
            .iter()
            .fold(0.0_f32, |a, s| a.max(s.abs()));
        assert!(head > 1e-3, "held note missing at the section start");
    }
    assert!(
        std::fs::read_dir(dir.path().join("checkpoints")).is_ok(),
        "exact sections keep checkpoints in the given store"
    );
}

/// A sampled part whose sample is NaN, sounding in both sections.
const NAN_PIECE: &str = r#"piece nan_probe
meter 4/4
tempo 120bpm
form a:1 b:1

let broken = sampler.zones([
  { path: "nan.wav", root: C4, lokey: C0, hikey: C8 }
])

part p : Mono {
  score { | r:h c4:h | c4:w | }
}
track t = p -> broken -> master

check master: true_peak(< 0dBTP)
"#;

/// Writes `NAN_PIECE` and its NaN sample into `dir`.
pub(crate) fn write_nan_piece(dir: &Path) -> PathBuf {
    let nan = vec![f32::NAN; 48_000];
    muz_kernels::write_wav_stereo(&dir.join("nan.wav"), 48_000, &nan, &nan).unwrap();
    let path = dir.join("nan.mz");
    std::fs::write(&path, NAN_PIECE).unwrap();
    path
}

#[test]
fn worker_gates_report_non_finite_audio_as_a_failed_gate() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_nan_piece(dir.path());
    let path = path.to_string_lossy().into_owned();
    let store = Checkpoints::Dir(dir.path().join("checkpoints"));
    for section in [None, Some("b")] {
        let response = execute_with(
            dir.path(),
            DaemonRequest::RunGates {
                path: path.clone(),
                section: section.map(str::to_owned),
            },
            &store,
        )
        .unwrap();
        let DaemonResponse::GateReport { metrics, .. } = response else {
            panic!("{response:?}");
        };
        let row = metrics
            .iter()
            .find(|m| m.gate_id == "render.non_finite")
            .unwrap_or_else(|| panic!("{metrics:#?}"));
        assert_eq!(row.severity, muz_types::GateSeverity::Fail);
        assert_eq!(row.section.as_deref(), section.map(|_| "b#1"));
    }

    // A render job has no report to fail: it is a typed error.
    let error = execute_with(
        dir.path(),
        DaemonRequest::RenderTarget {
            path,
            section: None,
            out_path: Some(dir.path().join("nan.wav").to_string_lossy().into_owned()),
            preview: false,
            fresh: false,
        },
        &store,
    )
    .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref::<muz_render::RenderError>(),
            Some(muz_render::RenderError::NonFinite { .. })
        ),
        "{error:#}"
    );
}

#[test]
fn a_worker_preview_without_a_section_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("probe.mz"), PIECE).unwrap();
    let error = execute_with(
        dir.path(),
        DaemonRequest::RenderTarget {
            path: dir.path().join("probe.mz").to_string_lossy().into_owned(),
            section: None,
            out_path: Some(dir.path().join("x.wav").to_string_lossy().into_owned()),
            preview: true,
            fresh: false,
        },
        &Checkpoints::Off,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "render.preview_section");
    assert!(!dir.path().join("x.wav").exists());
}
