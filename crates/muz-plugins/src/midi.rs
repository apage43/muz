//! MIDI value conversion and per-instrument performance routing shared by both
//! plugin formats.

/// Centre of the 14-bit pitch wheel.
pub const PITCH_BEND_CENTER: u16 = 8192;
/// Highest 14-bit pitch wheel value.
pub const PITCH_BEND_MAX: u16 = 16_383;
/// Velocity of a forwarded keyswitch press.
pub const KEYSWITCH_VELOCITY: f32 = 100.0 / 127.0;
/// Frames a transient keyswitch stays pressed.
pub const KEYSWITCH_HOLD_FRAMES: u32 = 64;
/// Sustain, sostenuto and soft pedals, released again after a transport reset.
pub(crate) const PEDALS: [u8; 3] = [64, 66, 67];

/// Pitch wheel travel in semitones, each way as a positive distance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BendRange {
    pub up: f32,
    pub down: f32,
}

impl Default for BendRange {
    fn default() -> Self {
        Self::symmetric(2.0)
    }
}

impl BendRange {
    pub const fn symmetric(semitones: f32) -> Self {
        Self {
            up: semitones,
            down: semitones,
        }
    }

    pub fn is_valid(self) -> bool {
        [self.up, self.down]
            .iter()
            .all(|v| (0.0..=127.0).contains(v))
    }

    /// `semitones` limited to the wheel's travel; non-finite input is centred.
    pub fn clamp(self, semitones: f32) -> f32 {
        if semitones.is_finite() {
            semitones.max(-self.down.max(0.0)).min(self.up.max(0.0))
        } else {
            0.0
        }
    }

    /// 14-bit wheel value: `up` maps to 16383, zero to 8192, `-down` to 0.
    pub fn to_midi14(self, semitones: f32) -> u16 {
        let semitones = self.clamp(semitones);
        let (travel, steps) = if semitones >= 0.0 {
            (self.up, f32::from(PITCH_BEND_MAX - PITCH_BEND_CENTER))
        } else {
            (self.down, f32::from(PITCH_BEND_CENTER))
        };
        if travel <= 0.0 {
            return PITCH_BEND_CENTER;
        }
        let offset = (semitones / travel * steps).round() as i32;
        (i32::from(PITCH_BEND_CENTER) + offset).clamp(0, i32::from(PITCH_BEND_MAX)) as u16
    }
}

/// How `GestureKind::Keyswitch` presses the instrument's switch key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyswitchMode {
    /// Press, then release after [`KEYSWITCH_HOLD_FRAMES`].
    #[default]
    Transient,
    /// Hold until a different keyswitch is pressed.
    Latched,
}

/// Seven-bit controller data. Values in `0..=1` are normalized; larger values
/// are already in `0..=127` units, so exactly `1.0` means full scale. Negative
/// values clamp to zero and non-finite ones are rejected.
pub fn controller_to_midi7(value: f32) -> Option<u8> {
    if !value.is_finite() {
        return None;
    }
    let scaled = if value <= 1.0 { value * 127.0 } else { value };
    Some(scaled.round().clamp(0.0, 127.0) as u8)
}

/// `[status, data1, data2]` of a channel-1 control change.
pub fn control_change_bytes(controller: u8, value: u8) -> [u8; 3] {
    [0xB0, controller & 0x7F, value & 0x7F]
}

/// `[status, lsb, msb]` of a channel-1 pitch wheel message.
pub fn pitch_bend_bytes(value: u16) -> [u8; 3] {
    let value = value.min(PITCH_BEND_MAX);
    [0xE0, (value & 0x7F) as u8, (value >> 7) as u8]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_values_accept_both_scales() {
        let cases = [
            (0.0, 0),
            (0.5, 64),
            (1.0, 127),
            (2.0, 2),
            (64.0, 64),
            (127.0, 127),
            (900.0, 127),
            (-3.0, 0),
        ];
        for (value, expected) in cases {
            assert_eq!(controller_to_midi7(value), Some(expected), "{value}");
        }
        assert_eq!(controller_to_midi7(f32::NAN), None);
        assert_eq!(controller_to_midi7(f32::INFINITY), None);
        assert_eq!(control_change_bytes(64, 127), [0xB0, 64, 127]);
    }

    #[test]
    fn pitch_wheel_covers_the_configured_range() {
        let range = BendRange::default();
        assert_eq!(range.to_midi14(0.0), 8192);
        assert_eq!(range.to_midi14(2.0), 16_383);
        assert_eq!(range.to_midi14(-2.0), 0);
        assert_eq!(range.to_midi14(1.0), 12_288);
        assert_eq!(range.to_midi14(-1.0), 4096);
        assert_eq!(range.to_midi14(48.0), 16_383);
        assert_eq!(range.to_midi14(f32::NAN), 8192);

        let wide = BendRange {
            up: 12.0,
            down: 0.0,
        };
        assert_eq!(wide.to_midi14(6.0), 12_288);
        assert_eq!(wide.to_midi14(-6.0), 8192);
        assert!(wide.is_valid() && !BendRange::symmetric(-1.0).is_valid());

        assert_eq!(pitch_bend_bytes(8192), [0xE0, 0, 64]);
        assert_eq!(pitch_bend_bytes(16_383), [0xE0, 127, 127]);
        assert_eq!(pitch_bend_bytes(u16::MAX), [0xE0, 127, 127]);
    }
}
