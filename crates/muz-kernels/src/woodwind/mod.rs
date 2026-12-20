//! One wind player and one continuously coupled instrument per device.

mod physics;
mod player;

use crate::{
    engine::{Engine, Unit},
    processor::{db_gain, flush_denormal},
    state::Derived,
};
use muz_rt::AudioBlock;
use muz_types::{GestureKind, NodeId, devices::param::synth_woodwind as p};
use physics::Bore;
use player::Player;
use std::f32::consts::TAU;

/// Canonical voice-expression curves the player can interpolate sample by sample.
pub const RAMP_LANES: &[u16] = &[0, 1, 2, 3, 4, 5, 6, 7];

#[derive(Clone, Copy)]
struct Drive {
    profile: u32,
    /// Fingered note, independent of the sounding pitch during glides and bends.
    midi: f32,
    frequency: f32,
    /// Pressure delivered past the tongue, not the upstream breath supply.
    pressure: f32,
    embouchure: f32,
    air: f32,
    tongue: f32,
    key: f32,
    noise: f32,
    formant: f32,
    warmth: f32,
}

#[derive(Default)]
struct OutputCoefficients {
    cutoff: f32,
    lowpass: f32,
    gain_db: f32,
    gain: f32,
}

impl OutputCoefficients {
    fn update(&mut self, params: &[f32], rate: f32) {
        let cutoff = params[p::CUTOFF].clamp(20., 20_000.);
        if self.cutoff != cutoff {
            self.cutoff = cutoff;
            self.lowpass = -(-TAU * cutoff / rate).exp_m1();
        }
        if self.gain_db != params[p::GAIN_DB] || self.gain == 0. {
            self.gain_db = params[p::GAIN_DB];
            self.gain = db_gain(self.gain_db);
        }
    }
}

pub struct Woodwind {
    player: Player,
    bore: Bore,
    low: f32,
    coefficients: Derived<OutputCoefficients>,
}
payload!(Woodwind, player, bore, low, coefficients);

pub type WoodwindKernel = Engine<Woodwind>;

impl WoodwindKernel {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(
            id,
            rate,
            Woodwind {
                player: Player::new(),
                bore: Bore::new(rate),
                low: 0.,
                coefficients: Derived::default(),
            },
            crate::registry::catalogue_defaults("synth.woodwind"),
        )
    }
}

impl Unit for Woodwind {
    const MAGIC: u32 = u32::from_le_bytes(*b"WIND");
    const STATIC_SILENCE: bool = true;

    fn reset(&mut self, rate: u32) {
        self.player = Player::new();
        self.bore.reset(rate);
        self.low = 0.;
        self.coefficients = Derived::default();
    }

    fn advance_silence(&mut self, _: &AudioBlock<'_>) -> bool {
        self.player.idle()
    }

    fn event(&mut self, event: GestureKind, frame: u64, rate: u32) {
        if matches!(event, GestureKind::ControlChange { cc: 120, .. }) {
            self.reset(rate);
        } else {
            self.player.event(event, frame);
        }
    }

    fn tick(&mut self, params: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        if self.player.idle() {
            return [0.; 2];
        }
        let (drive, gains) = self.player.advance(params, rate);
        let radiation = self.bore.tick(drive);
        let output = &mut self.coefficients.0;
        output.update(params, rate);
        self.low = flush_denormal(self.low + output.lowpass * (radiation - self.low));
        let sample = self.low * output.gain;
        // Measure before any gain or pan. Muting a lane must not discard the bore.
        if self
            .player
            .settled(radiation.abs().max(self.low.abs()), rate)
        {
            self.bore.reset(rate as u32);
            self.low = 0.;
        }
        gains.map(|gain| protect(sample * gain))
    }
}

/// Unity through the playing range; a smooth knee for exceptional transients.
fn protect(x: f32) -> f32 {
    let excess = x.abs() - 0.875;
    if excess <= 0. {
        x
    } else {
        (0.875 + excess / (1. + 8. * excess)).copysign(x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{note, process};
    use muz_rt::SnapshotBlob;
    use muz_types::{DefId, GestureEvent, ParamIdx};

    const RATE: u32 = 48_000;

    fn clarinet() -> WoodwindKernel {
        let mut k = WoodwindKernel::new(NodeId(1), RATE);
        k.configure(ParamIdx(p::PROFILE as u16), 2.);
        k.configure(ParamIdx(p::SEED as u16), 431.);
        k
    }

    fn glide(pitch: f64, duration: u32) -> GestureEvent {
        GestureEvent {
            sample_offset: 0,
            kind: GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(3),
                tone_id: DefId(4),
                predecessor_tone_id: DefId(2),
                target_pitch_midi: pitch,
                glide_frames: duration,
                velocity: 0.8,
            },
        }
    }

    fn snapshot(k: &WoodwindKernel) -> Vec<u8> {
        let mut bytes = vec![0; k.snapshot_byte_len()];
        k.write_snapshot(RATE, &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn zero_breath_is_not_a_missing_lane_and_does_not_leak_to_the_next_tone() {
        let mut k = clarinet();
        let onset = note(62.);
        let stop_air = GestureEvent {
            sample_offset: onset.sample_offset,
            kind: GestureKind::VoiceExpression {
                voice_slot: 0,
                param: ParamIdx(7),
                value: 0.,
            },
        };
        let quiet = process(&mut k, &[onset, stop_air], &[0.; 4096], &[]);
        assert!(quiet.iter().all(|&x| x == 0.));
        let playing = process(&mut k, &[onset], &[0.; 8192], &[]);
        assert!(playing.iter().any(|x| x.abs() > 0.001));
    }

    #[test]
    fn same_pitch_slur_preserves_the_air_column_and_rejects_a_late_release() {
        let mut k = clarinet();
        process(&mut k, &[note(62.)], &[0.; 8192], &[]);
        let bytes = snapshot(&k);
        let sustained = process(&mut k, &[], &[0.; 2048], &[]);
        assert!(sustained.iter().any(|x| x.abs() > 0.001));
        k.read_snapshot(RATE, &bytes).unwrap();
        let old_off = GestureEvent {
            sample_offset: 97,
            kind: GestureKind::NoteOff {
                voice_slot: 0,
                tone_id: DefId(2),
                release_velocity: 0.,
            },
        };
        let slurred = process(&mut k, &[glide(62., 0), old_off], &[0.; 2048], &[]);
        assert_eq!(slurred, sustained);
        k.read_snapshot(RATE, &bytes).unwrap();
        let tongued = process(&mut k, &[note(62.)], &[0.; 2048], &[]);
        let difference: f32 = tongued
            .iter()
            .zip(&sustained)
            .map(|(a, b)| (a - b).abs())
            .sum();
        assert!(difference > 0.01 * sustained.iter().map(|x| x.abs()).sum::<f32>());
    }

    #[test]
    fn restoring_mid_glide_and_breath_ramp_is_exact_across_block_sizes() {
        let mut k = clarinet();
        process(&mut k, &[note(68.)], &[0.; 8192], &[]);
        let ramp = GestureEvent {
            sample_offset: 17,
            kind: GestureKind::VoiceExpressionRamp {
                voice_slot: 0,
                param: ParamIdx(7),
                target: 0.34,
                duration_frames: 3072,
            },
        };
        process(&mut k, &[glide(72., 1700), ramp], &[0.; 783], &[]);
        let bytes = snapshot(&k);
        let expected = process(&mut k, &[], &[0.; 4096], &[]);
        assert!(expected.iter().any(|x| x.abs() > 0.001));
        let mut resumed = clarinet();
        resumed.read_snapshot(RATE, &bytes).unwrap();
        let mut actual = process(&mut resumed, &[], &[0.; 333], &[]);
        actual.extend(process(&mut resumed, &[], &[0.; 3763], &[]));
        assert_eq!(actual, expected);
    }
}
