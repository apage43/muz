//! Frame arithmetic of a piece: where the form ends and how its tail runs.

use muz_graph::TailPolicy;
use muz_perform::GestureSchedule;
use muz_types::SessionTopology;

pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
/// Longest tail of a piece without a `tail` declaration, in seconds.
pub const RENDER_TAIL_SECONDS: f64 = 4.5;
/// Without a `tail` declaration the tail stops once every output has stayed
/// below [`TAIL_SILENCE_PEAK`] this long.
pub const TAIL_SILENCE_SECONDS: f64 = 0.5;
pub const TAIL_SILENCE_PEAK: f32 = 0.000_031_622_777; // -90 dBFS

/// First frame after the form (the end of its last section, rounded up).
pub fn song_end_frame(topo: &SessionTopology, sample_rate: u32) -> u64 {
    let end_tick = topo
        .spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    (topo.spine.ticks_to_seconds(end_tick).0 * f64::from(sample_rate)).ceil() as u64
}

/// The piece's `tail` declaration, when finite and non-negative.
pub fn explicit_tail_seconds(topo: &SessionTopology) -> Option<f64> {
    topo.spine.tail_s.filter(|t| t.is_finite() && *t >= 0.0)
}

/// Longest possible length of a full render: the form plus the declared (or
/// default) tail, and never less than one block.
pub fn total_piece_frames(topo: &SessionTopology, sample_rate: u32) -> u64 {
    let tail_s = explicit_tail_seconds(topo).unwrap_or(RENDER_TAIL_SECONDS);
    song_end_frame(topo, sample_rate)
        .saturating_add((tail_s * f64::from(sample_rate)).round() as u64)
        .max(256)
}

/// The tail a full render takes after the form: exactly the declared tail,
/// or up to [`RENDER_TAIL_SECONDS`] stopping at silence after the last
/// scheduled event.
pub fn piece_tail_policy(
    topo: &SessionTopology,
    schedule: &GestureSchedule,
    sample_rate: u32,
) -> TailPolicy {
    let end = song_end_frame(topo, sample_rate);
    let limit = total_piece_frames(topo, sample_rate).saturating_sub(end);
    if explicit_tail_seconds(topo).is_some() {
        return TailPolicy::Fixed { frames: limit };
    }
    TailPolicy::UntilSilent {
        max_frames: limit,
        quiet_from: schedule
            .last_event_frame()
            .map_or(end, |last| end.max(last.saturating_add(1))),
        quiet_frames: (TAIL_SILENCE_SECONDS * f64::from(sample_rate)) as u64,
        peak: TAIL_SILENCE_PEAK,
    }
}
