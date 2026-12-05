//! Click-free fader, pan and mute moves for every host.
//!
//! A gain that jumps between two samples is an audible click. The executor
//! therefore glides every level it owns (live mix overrides, edge mutes) and
//! turns a stepped `gain_db` or `pan` change on a built-in device into a short
//! linear ramp, so the CLI, the daemon and the desk all get the same moves.
use muz_types::{DeviceSpec, GestureEvent, GestureKind, ParamIdx, ParamScale};

/// Length of the glide that replaces a step in a fader, pan or mute level.
pub const FADER_RAMP_SECONDS: f64 = 0.01;

/// Frames of [`FADER_RAMP_SECONDS`] at `rate`.
pub(super) fn ramp_frames(rate: u32) -> u32 {
    ((FADER_RAMP_SECONDS * f64::from(rate)).round() as u32).max(1)
}

/// A linear gain that glides to each new target over a fixed number of frames.
#[derive(Clone, Copy, Debug)]
pub(super) struct Level {
    pub value: f32,
    target: f32,
    remaining: u32,
}
impl Level {
    pub fn new(value: f32) -> Self {
        Self {
            value,
            target: value,
            remaining: 0,
        }
    }
    /// Jumps to `value`: used when a stream (re)starts, where there is nothing to glide from.
    pub fn snap(&mut self, value: f32) {
        *self = Self::new(value);
    }
    /// Glides from the current value to `target` over `frames` frames.
    pub fn retarget(&mut self, target: f32, frames: u32) {
        if target != self.target {
            self.target = target;
            self.remaining = frames;
            if frames == 0 {
                self.value = target;
            }
        }
    }
    pub fn steady(&self) -> bool {
        self.remaining == 0
    }
    /// The gain for the next frame.
    pub fn next(&mut self) -> f32 {
        if self.remaining != 0 {
            self.value += (self.target - self.value) / self.remaining as f32;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.value = self.target;
            }
        }
        self.value
    }
}

/// Fader and pan parameters of a built-in device: `gain_db` and `pan` with a continuous
/// scale. Hosted plugins and patch programs keep their own parameter semantics.
pub(super) fn fader_params(spec: &DeviceSpec) -> Vec<ParamIdx> {
    if muz_types::devices::builtin_device(&spec.type_id).is_none() {
        return Vec::new();
    }
    spec.params
        .iter()
        .filter(|p| matches!(p.id.as_str(), "gain_db" | "pan"))
        .filter(|p| {
            matches!(
                p.scale,
                ParamScale::Linear { .. } | ParamScale::Decibel { .. }
            )
        })
        .map(|p| p.index)
        .collect()
}

/// Turns each step of a fader or pan parameter into a glide of `frames` frames.
///
/// `events` belong to the slice starting at timeline frame `slice_start`, in a stream that
/// began at `origin`. Two kinds of set are not steps and stay sets:
/// - a set at the stream's first frame is its starting state (initial automation, or the chase
///   at a section or seek origin), with nothing to glide from;
/// - a set followed at the same offset by a ramp of the same parameter is that ramp's starting
///   value (automation writes every ramp this way); gliding it would start the ramp from
///   wherever the parameter happened to be.
pub(super) fn glide_fader_steps(
    events: &mut [GestureEvent],
    faders: &[ParamIdx],
    frames: u32,
    slice_start: u64,
    origin: u64,
) {
    for i in 0..events.len() {
        let GestureKind::ParamSet { param, value } = events[i].kind else {
            continue;
        };
        let offset = events[i].sample_offset;
        if !faders.contains(&param) || slice_start.saturating_add(offset.into()) == origin {
            continue;
        }
        let anchors_ramp = events[i + 1..]
            .iter()
            .take_while(|e| e.sample_offset == offset)
            .any(|e| matches!(e.kind, GestureKind::ParamLinearRamp { param: p, .. } if p == param));
        if anchors_ramp {
            continue;
        }
        events[i].kind = GestureKind::ParamLinearRamp {
            param,
            target: value,
            duration_frames: frames,
        };
    }
}
