//! The three offline entry points agree: `mz render`, the daemon worker's
//! render job and the desk's bounce produce the same samples for one piece.

use crate::cli_render::{RenderArgs, run_render};
use muz_proto::{DaemonRequest, DaemonResponse};
use std::path::Path;

/// Two bars with a tie over the bar line, modifiers, an insert, two tracks
/// and a declared tail.
const PIECE: &str = r#"piece agreement_probe
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.75s

part lead : Poly {
  score { | c4:q e4:q g4~:h | g4:q a4:e b4:e c5:h | }
  with humanize(time = 6ms, vel = 8%), swing(56%)
}
part bass : Mono {
  score { | c2:h g2:h | f2:w | }
}

track lead_trk = lead -> synth.studio() -> [fx.gain()] -> master @ -6dB
track bass_trk = bass -> synth.studio() -> master @ -8dB
"#;

fn read_wav(path: &Path) -> (Vec<f32>, Vec<f32>) {
    let mut reader = hound::WavReader::open(path).unwrap();
    let samples: Vec<f32> = reader.samples::<f32>().map(Result::unwrap).collect();
    let left = samples.iter().step_by(2).copied().collect();
    let right = samples.iter().skip(1).step_by(2).copied().collect();
    (left, right)
}

fn bits(samples: impl IntoIterator<Item = f32>) -> Vec<u32> {
    samples.into_iter().map(f32::to_bits).collect()
}

#[test]
fn W_render_cli_worker_and_desk_render_identical_samples() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("agreement.mz");
    std::fs::write(&piece, PIECE).unwrap();

    let cli_wav = dir.path().join("cli.wav");
    run_render(
        &piece,
        &RenderArgs {
            out: Some(&cli_wav),
            ..Default::default()
        },
    )
    .unwrap();
    let cli = read_wav(&cli_wav);

    let worker_wav = dir.path().join("worker.wav");
    let response = muz_workspace::worker::run_job(
        dir.path(),
        DaemonRequest::RenderTarget {
            path: piece.to_string_lossy().into_owned(),
            out_path: Some(worker_wav.to_string_lossy().into_owned()),
            section: None,
            fresh: false,
            preview: false,
        },
    )
    .unwrap();
    assert!(
        matches!(response, DaemonResponse::RenderCompleted { .. }),
        "{response:?}"
    );
    let worker = read_wav(&worker_wav);

    // Form (192 000 frames) plus the declared tail.
    assert_eq!(cli.0.len(), 192_000 + 36_000);
    assert!(cli.0.iter().any(|s| s.abs() > 1e-3), "the piece is audible");
    assert_eq!(bits(worker.0.iter().copied()), bits(cli.0.iter().copied()));
    assert_eq!(bits(worker.1.iter().copied()), bits(cli.1.iter().copied()));
    #[cfg(feature = "desk")]
    {
        use muz_render::DEFAULT_SAMPLE_RATE;
        use muz_score::compile_target;
        use std::sync::atomic::{AtomicBool, AtomicU8};

        let ws = compile_target(&piece).unwrap();
        let cancel = AtomicBool::new(false);
        let progress = AtomicU8::new(0);
        let desk = muzdesk::engine::render_piece_bounce_offline(
            "agreement",
            &ws,
            DEFAULT_SAMPLE_RATE,
            &cancel,
            &progress,
        )
        .unwrap();

        assert_eq!(
            bits(desk.frames.iter().map(|f| f[0])),
            bits(cli.0.iter().copied())
        );
        assert_eq!(
            bits(desk.frames.iter().map(|f| f[1])),
            bits(cli.1.iter().copied())
        );
    }
}
