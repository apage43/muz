//! Streamed captures: files written while rendering hold exactly what an
//! in-memory render collects, integer formats are quantized and report
//! clipping, and a sink that cannot write stops the render with E0533.

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;

fn compile(dir: &Path, src: &str) -> CompiledWorkspace {
    let path = dir.join("piece.mz");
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

/// Two tracks, one through a bus, three bars: longer than one 65 536-frame
/// stretch, so files are written in several pieces.
const ROUTED: &str = "piece routed\nmeter 4/4\ntempo 120bpm\nform a:3\ntail 0.25s\n\
                      part p in a : Poly = score { | c4:h e4:h | g4:w | c5:w | }\n\
                      part q in a : Poly = score { | c3:w | g2:w | c3:w | }\n\
                      bus verb = [fx.gain()] -> master\n\
                      track lead = p -> synth.studio() -> [] -> verb @ -6dB\n\
                      track bass = q -> synth.studio() -> master @ -6dB\n";

fn read_wav(path: &Path) -> (hound::WavSpec, Vec<f32>) {
    let mut reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    let samples = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().map(Result::unwrap).collect(),
        hound::SampleFormat::Int => {
            let full = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.unwrap() as f32 / full)
                .collect()
        }
    };
    (spec, samples)
}

fn interleave((l, r): &muz_graph::StereoBuffer) -> Vec<f32> {
    l.iter().zip(r).flat_map(|(&a, &b)| [a, b]).collect()
}

#[test]
fn files_written_while_rendering_hold_what_memory_collects() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), ROUTED);
    let mut prepared = prepare(&ws);
    let request = RenderRequest::full()
        .stems(Selection::All)
        .buses(Selection::All);
    let memory = prepared.render(&request).unwrap();
    assert!(memory.master.0.len() > 1 << 17, "{}", memory.master.0.len());

    let out = dir.path().join("stems");
    std::fs::create_dir(&out).unwrap();
    let mut files = CaptureFiles::new(DEFAULT_SAMPLE_RATE);
    for track in ["lead", "bass"] {
        let capture = Capture::Stem(track.to_owned());
        files.target(
            capture.clone(),
            out.join(format!("{track}.wav")),
            AudioFileKind::Wav(SampleFormat::Float32),
        );
        files.target(
            capture.clone(),
            out.join(format!("{track}.wv")),
            AudioFileKind::Wavpack,
        );
        files.target(
            capture,
            out.join(format!("{track}_24.wav")),
            AudioFileKind::Wav(SampleFormat::Int24),
        );
    }
    files.target(
        Capture::Bus("verb".to_owned()),
        out.join("bus_verb.wav"),
        AudioFileKind::Wav(SampleFormat::Int16),
    );
    let streamed = prepared
        .render_streamed(&request, &mut files, &|_| true)
        .unwrap();
    assert_eq!(streamed.master, memory.master);
    assert!(streamed.stems.is_empty() && streamed.buses.is_empty());
    let written = files.finish().unwrap();
    assert_eq!(written.len(), 7, "{written:#?}");
    let frames = memory.master.0.len() as u64;
    assert!(written.iter().all(|w| w.frames == frames), "{written:#?}");
    // Nothing is left under a temporary name.
    let names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".partial")), "{names:?}");

    for track in ["lead", "bass"] {
        let expected = interleave(&memory.stems[track]);
        let (spec, float) = read_wav(&out.join(format!("{track}.wav")));
        assert_eq!((spec.bits_per_sample, spec.sample_rate), (32, 48_000));
        assert_eq!(float, expected, "{track}.wav");
        let (rate, l, r) =
            muz_kernels::read_wavpack_stereo(&out.join(format!("{track}.wv"))).unwrap();
        assert_eq!(rate, 48_000);
        assert_eq!(interleave(&(l, r)), expected, "{track}.wv");
        let (spec, int24) = read_wav(&out.join(format!("{track}_24.wav")));
        assert_eq!(spec.bits_per_sample, 24);
        let step = 1.0 / 8_388_608.0;
        assert!(
            int24
                .iter()
                .zip(&expected)
                .all(|(a, b)| (a - b).abs() <= step / 2.0 + 1e-9),
            "{track}_24.wav is not within half a step"
        );
    }
    let expected = interleave(&memory.buses["verb"]);
    let (spec, int16) = read_wav(&out.join("bus_verb.wav"));
    assert_eq!(spec.bits_per_sample, 16);
    // Rounding plus at most one step of triangular dither.
    let step = 1.0 / 32_768.0;
    assert!(
        int16
            .iter()
            .zip(&expected)
            .all(|(a, b)| (a - b).abs() <= 1.5 * step + 1e-9)
    );
    assert!(int16.iter().any(|&s| s != 0.0));
}

#[test]
fn integer_files_count_what_they_clip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("loud.wav");
    let left = [0.5, 1.5, -2.0, 0.999];
    let right = [0.0, 0.0, 1.0, -1.0];
    let clipped = write_audio_file(
        &path,
        AudioFileKind::Wav(SampleFormat::Int24),
        48_000,
        &left,
        &right,
    )
    .unwrap();
    // 1.5 and -2.0 clip; full scale (1.0, -1.0) does not.
    assert_eq!(clipped, 2);
    let (_, samples) = read_wav(&path);
    assert_eq!(samples[2], 8_388_607.0 / 8_388_608.0);
    assert_eq!(samples[4], -1.0);
    let float = dir.path().join("loud32.wav");
    let clipped = write_audio_file(
        &float,
        AudioFileKind::Wav(SampleFormat::Float32),
        48_000,
        &left,
        &right,
    )
    .unwrap();
    assert_eq!(clipped, 0);
    assert_eq!(read_wav(&float).1[4], -2.0);
    let warning = RenderWarning::Clipped {
        path,
        samples: 2,
        bits: 24,
    };
    assert_eq!(warning.code(), "W0354");
    assert!(warning.to_string().contains("24-bit"), "{warning}");
}

/// A sink that refuses the bass stem.
struct Refusing;

impl CaptureSink for Refusing {
    fn restart(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn append(&mut self, capture: &Capture, _: &[f32], _: &[f32]) -> std::io::Result<()> {
        match capture {
            Capture::Stem(track) if track == "bass" => {
                Err(std::io::Error::other("the disk is full"))
            }
            _ => Ok(()),
        }
    }
}

#[test]
fn a_sink_that_cannot_write_stops_the_render() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), ROUTED);
    let mut prepared = prepare(&ws);
    let error = prepared
        .render_streamed(
            &RenderRequest::full().stems(Selection::All),
            &mut Refusing,
            &|_| true,
        )
        .unwrap_err();
    assert_eq!(error.code(), "E0533");
    assert_eq!(
        error.to_string(),
        "writing stem `bass` failed: the disk is full"
    );
    // A failed capture leaves the prepared render usable.
    prepared.render(&RenderRequest::full()).unwrap();
}

/// Unselected stems never reach the sink; a dropped `CaptureFiles` leaves no
/// file behind.
#[test]
fn only_selected_captures_reach_the_sink() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), ROUTED);
    let mut prepared = prepare(&ws);
    let mut memory = MemoryCaptures::default();
    prepared
        .render_streamed(
            &RenderRequest::full().stems(Selection::Only(["bass".to_owned()].into())),
            &mut memory,
            &|_| true,
        )
        .unwrap();
    assert_eq!(memory.stems.keys().collect::<Vec<_>>(), ["bass"]);
    assert!(memory.buses.is_empty() && memory.nodes.is_empty());

    let path = dir.path().join("bass.wav");
    let mut files = CaptureFiles::new(DEFAULT_SAMPLE_RATE);
    files.target(
        Capture::Stem("bass".to_owned()),
        path.clone(),
        AudioFileKind::Wav(SampleFormat::Float32),
    );
    prepared
        .render_streamed(
            &RenderRequest::full().stems(Selection::All),
            &mut files,
            &|_| true,
        )
        .unwrap();
    drop(files);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn check_capture_follows_occurrences_and_preserves_full_capture_measurements() {
    use muz_gates::{AcousticCapture, AcousticCheckInput, evaluate_acoustic_report};
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        &format!(
            r#"{ROUTED}
part extra in a : Poly = score {{ | e4:w | d4:w | c4:w | }}
track spare = extra -> synth.studio() -> master @ -9dB
check master: true_peak(< 0dBTP), sub_mono_corr(< 150Hz, > -1)
check p: stem_null(< -90dB, scope = "a#1")
check lead: true_peak(< 0dBTP, scope = section)
check bass: true_peak(< 0dBTP, scope = section)
check verb: true_peak(< 0dBTP, scope = "a")
check spare: monophonic(0beats)
"#
        ),
    );
    let mut prepared = prepare(&ws);
    let whole = AcousticCapture::for_render(&prepared.topology, None);
    assert_eq!(whole, AcousticCapture::default());
    let scope = Some("a#1");
    let required = AcousticCapture::for_render(&prepared.topology, scope);
    assert_eq!(required.tracks, ["lead".into(), "bass".into()].into());
    assert_eq!(required.buses, ["verb".into()].into());
    assert_eq!(required.references, ["p".into()].into());
    let request = RenderRequest::section("a", SectionMode::Exact).checkpoints(Checkpoints::Off);
    let all = prepared
        .render(&request.clone().stems(Selection::All).buses(Selection::All))
        .unwrap();
    let selected = prepared
        .render(
            &request
                .stems(Selection::Only(required.tracks))
                .buses(Selection::Only(required.buses)),
        )
        .unwrap();
    assert_eq!(selected.stems.len(), 2);
    assert!(!selected.stems.contains_key("spare"));
    assert_eq!(selected.buses.len(), 1);
    let references =
        std::collections::BTreeMap::from([("p".to_owned(), all.stems["lead"].clone())]);
    let report = |mut output: RenderOutput| {
        output.stems.extend(output.buses);
        evaluate_acoustic_report(&AcousticCheckInput {
            topology: &prepared.topology,
            section: scope,
            sample_rate: 48_000,
            start_frame: output.start_frame,
            master: (&output.master.0, &output.master.1),
            stems: &output.stems,
            references: &references,
        })
    };
    let rows = report(selected);
    assert_eq!(rows.len(), 15);
    assert!(rows.iter().any(|m| m.gate_id == "stem_null"
        && m.target == "p"
        && m.severity == muz_types::GateSeverity::Pass));
    assert_eq!(rows, report(all));
}

#[test]
fn master_sink_restarts_without_publishing_cancelled_audio() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), ROUTED);
    let mut prepared = prepare(&ws);
    let request = RenderRequest {
        receipt: true,
        ..RenderRequest::full()
    };
    let baseline = prepared.render(&request).unwrap();
    let dest = dir.path().join("master.wav");
    std::fs::write(&dest, b"previous").unwrap();
    let mut sink = CaptureFiles::new(48000);
    sink.target(
        Capture::Master,
        dest.clone(),
        AudioFileKind::Wav(SampleFormat::Float32),
    );
    let cancel = |p: RenderProgress| p.frame < 100_000;
    let run = prepared.render_streamed(&request, &mut sink, &cancel);
    assert!(matches!(run, Err(RenderError::Cancelled)));
    assert_eq!(std::fs::read(&dest).unwrap(), b"previous");
    let run = prepared
        .render_streamed(&request, &mut sink, &|_| true)
        .unwrap();
    assert_eq!(
        run.receipt.as_ref().unwrap().pcm_sha256,
        baseline.receipt.as_ref().unwrap().pcm_sha256
    );
    assert_eq!(run.end_frame, baseline.end_frame);
    assert_eq!(run.tail_frames, baseline.tail_frames);
    assert_eq!(run.master.0.capacity() + run.master.1.capacity(), 0);
    sink.finish().unwrap();
    assert_eq!(read_wav(&dest).1, interleave(&baseline.master));
    let mut cancelled = CaptureFiles::new(48000);
    cancelled.target(
        Capture::Master,
        dir.path().join("other.wav"),
        AudioFileKind::Wav(SampleFormat::Float32),
    );
    assert!(
        prepared
            .render_streamed(&request, &mut cancelled, &cancel)
            .is_err()
    );
    drop(cancelled);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
