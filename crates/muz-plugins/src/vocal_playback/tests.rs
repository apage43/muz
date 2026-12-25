use super::*;
use crate::test_alloc::heap_ops_during;
use crate::vocal_runner::{VocalBackend, VocalCache, synthesize_vocals_with};
use muz_proto::{VocalNoteSegment, VocalSynthRequest};
use muz_types::ScoreTick;

const RATE: u32 = 48_000;

/// Left holds `index + 1`, right its negation.
fn ramp(frames: usize) -> Arc<VocalAudioBuffer> {
    let left: Vec<f32> = (1..=frames).map(|i| i as f32).collect();
    let right = left.iter().map(|s| -s).collect();
    Arc::new(VocalAudioBuffer::new(RATE, left, right).unwrap())
}

fn transport(start_frame: u64, frames: u32) -> TransportSlice {
    TransportSlice {
        start_tick: ScoreTick(0),
        end_tick: ScoreTick(1),
        start_frame,
        frames,
    }
}

fn render<const CHANNELS: usize>(
    kernel: &mut VocalPlaybackKernel,
    start: u64,
    frames: usize,
) -> [Vec<f32>; CHANNELS] {
    let mut channels: [Vec<f32>; CHANNELS] = std::array::from_fn(|_| vec![9.0; frames]);
    let mut outputs = channels.each_mut().map(Vec::as_mut_slice);
    let mut block = AudioBlock {
        inputs: &[],
        sidechain: &[],
        outputs: &mut outputs,
        frames,
    };
    let slice = transport(start, frames as u32);
    assert_eq!(
        heap_ops_during(|| {
            let _ = kernel.process(slice, &[], &mut block);
        }),
        0
    );
    channels
}

#[test]
fn buffer_reads_any_position() {
    let audio = ramp(4);
    let read = |position| {
        let (mut left, mut right) = ([9.0; 3], [9.0; 3]);
        audio.read(position, &mut left, &mut right);
        assert_eq!(right, left.map(|s| -s));
        left
    };
    assert_eq!(read(0), [1.0, 2.0, 3.0]);
    assert_eq!(read(2), [3.0, 4.0, 0.0]);
    assert_eq!(read(-2), [0.0, 0.0, 1.0]);
    assert_eq!(read(-3), [0.0; 3]);
    assert_eq!(read(4), [0.0; 3]);
    assert_eq!(read(i64::MAX), [0.0; 3]);
    assert_eq!(read(i64::MIN), [0.0; 3]);
    assert!(matches!(
        VocalAudioBuffer::new(RATE, vec![0.0; 2], vec![0.0; 1]),
        Err(VocalError::ChannelLengthMismatch { left: 2, right: 1 })
    ));
}

#[test]
fn kernel_follows_the_song_position() {
    let mut kernel = VocalPlaybackKernel::new(NodeId(7), ramp(10)).with_start_frame(100);
    assert_eq!(kernel.node_id(), NodeId(7));
    assert_eq!(kernel.latency_frames(), 0);
    assert_eq!(
        kernel.horizon(),
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    );
    let [left, right] = render(&mut kernel, 96, 8);
    assert_eq!(left, [0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0]);
    assert_eq!(right, [0.0, 0.0, 0.0, 0.0, -1.0, -2.0, -3.0, -4.0]);
    // Seeking needs no history.
    let [left, _] = render(&mut kernel, 108, 4);
    assert_eq!(left, [9.0, 10.0, 0.0, 0.0]);
    let [left, _] = render(&mut kernel, 100, 2);
    assert_eq!(left, [1.0, 2.0]);

    let [mono] = render(&mut kernel, 100, 2);
    assert_eq!(mono, [0.0, 0.0]);
    let [_, _, third] = render(&mut kernel, 100, 2);
    assert_eq!(third, [0.0, 0.0]);

    kernel.reset(44_100);
    assert!(!kernel.sample_rate_matches());
    let [left, _] = render(&mut kernel, 100, 2);
    assert_eq!(left, [0.0, 0.0]);
    kernel.reset(RATE);
    let [left, _] = render(&mut kernel, 101, 1);
    assert_eq!(left, [2.0]);
}

#[test]
fn snapshots_confirm_identity() {
    let mut kernel = VocalPlaybackKernel::new(NodeId(1), ramp(8));
    let mut snapshot = vec![0; kernel.snapshot_byte_len()];
    assert_eq!(
        kernel.write_snapshot(RATE, &mut snapshot),
        Ok(snapshot.len())
    );
    assert_eq!(kernel.read_snapshot(RATE, &snapshot), Ok(()));
    assert_eq!(
        kernel.read_snapshot(44_100, &snapshot),
        Err(SnapshotError::SampleRateMismatch {
            expected: 44_100,
            found: RATE
        })
    );
    assert_eq!(
        kernel.write_snapshot(RATE, &mut [0; 4]),
        Err(SnapshotError::BufferTooSmall {
            required_bytes: snapshot.len()
        })
    );
    assert_eq!(
        kernel.read_snapshot(RATE, &snapshot[..8]),
        Err(SnapshotError::InvalidMagicOrVersion)
    );
    let mut other = VocalPlaybackKernel::new(NodeId(1), ramp(9));
    assert_eq!(
        other.read_snapshot(RATE, &snapshot),
        Err(SnapshotError::CorruptPayload)
    );
}

#[test]
fn synthesized_vocals_stream_bit_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path(), 4 << 20).unwrap();
    let request = VocalSynthRequest {
        request_digest: "playback".into(),
        voice_id: "alto".into(),
        sample_rate: RATE,
        total_frames: 24_000,
        notes: vec![VocalNoteSegment {
            tone_id: None,
            onset_s: 0.1,
            release_s: 0.4,
            pitch_midi: 64.0,
            glide_from_midi: None,
            glide_s: 0.0,
            phones: vec!["AA".into()],
            vibrato_rate_hz: 5.5,
            vibrato_depth_cents: 0.0,
            vibrato_delay_s: 0.2,
            velocity: 1.0,
            lyric: "ah".into(),
            slur: false,
            scoop_cents: 0.0,
            fall_cents: 0.0,
            take: None,
        }],
        prompt_wav: None,
        prompt_text: None,
        control_mode: None,
        cfg: None,
        steps: None,
        seed: None,
        phrase_gap_s: None,
        depends: Vec::new(),
    };
    let output = synthesize_vocals_with(&request, &cache, &VocalBackend::Builtin, false).unwrap();
    let wav = output.audio_path.clone().unwrap();
    let expected = output.left.clone();
    let from_render = VocalAudioBuffer::from_render(output).unwrap();
    let loaded = VocalAudioBuffer::load_wav(&wav, RATE).unwrap();
    assert_eq!(loaded, from_render);
    assert!(matches!(
        VocalAudioBuffer::load_wav(&wav, 44_100),
        Err(VocalError::SampleRateMismatch { .. })
    ));

    let mut kernel = VocalPlaybackKernel::new(NodeId(2), Arc::new(loaded));
    let mut streamed = Vec::new();
    while streamed.len() < expected.len() {
        let frames = 257.min(expected.len() - streamed.len());
        let [left, _] = render(&mut kernel, streamed.len() as u64, frames);
        streamed.extend(left);
    }
    assert_eq!(streamed, expected);
    assert!(streamed.iter().any(|&s| s.abs() > 0.05));
}

#[test]
fn resampled_buffer_matches_target_rate_and_duration() {
    let n = 48_000;
    let left: Vec<f32> = (0..n)
        .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 48_000.0).sin() * 0.5)
        .collect();
    let render = crate::vocal_runner::VocalRenderOutput {
        sample_rate: 48_000,
        left: left.clone(),
        right: left,
        source: crate::vocal_runner::VocalSource::ExternalBackend,
        cache_hit: true,
        audio_path: None,
        phrases: Vec::new(),
    };
    let resampled = VocalAudioBuffer::from_render_resampled(render, 44_100).unwrap();
    assert_eq!(resampled.sample_rate(), 44_100);
    assert_eq!(resampled.frames(), 44_100);
    assert!(
        resampled
            .left()
            .iter()
            .all(|s| s.is_finite() && s.abs() <= 0.55)
    );
    let mid_rms = (resampled.left()[10_000..30_000]
        .iter()
        .map(|s| s * s)
        .sum::<f32>()
        / 20_000.0)
        .sqrt();
    assert!(
        (mid_rms - 0.5 / 2.0_f32.sqrt()).abs() < 0.02,
        "mid_rms={mid_rms}"
    );
}
