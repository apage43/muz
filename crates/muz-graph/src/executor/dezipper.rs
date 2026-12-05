//! Click-free live mix moves.
//!
//! A gain that jumps between two samples is an audible click. The executor
//! therefore glides the levels a live performer moves (live mix overrides and
//! edge mutes). Scheduled automation is not glided: its events, `step` curves
//! included, apply exactly at their frame, so a render is what the score says.

/// Length of the glide of a live fader, pan or mute move.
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
