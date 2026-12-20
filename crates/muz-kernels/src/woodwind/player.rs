use super::{Drive, RAMP_LANES};
use crate::{engine::onset_seed, expression_lanes::pan_gains, processor::Ramp};
use muz_types::{GestureKind, devices::param::synth_woodwind as p};
use std::f32::consts::TAU;

const VOLUME: usize = 0;
const PAN: usize = 1;
const EXPRESSION: usize = 2;
const TUNING: usize = 3;
const LEVEL: usize = 4;
const VIBRATO: usize = 5;
const BRIGHTNESS: usize = 6;
const PRESSURE: usize = 7;

const IDLE: u32 = 0;
const BLOWING: u32 = 1;
const RELEASING: u32 = 2;

state!(
    pub(super) struct Player {
        state: u32,
        slot: u32,
        tone: u64,
        pitch: Ramp,
        velocity: f32,
        lanes: [Ramp; RAMP_LANES.len()],
        supplied: u32,
        cc_breath: f32,
        cc_expression: f32,
        cc_brightness: f32,
        cc_vibrato: f32,
        pitch_bend: f32,
        bend: f32,
        onset: u64,
        age: u32,
        rng: u32,
        depth: f32,
        phase: f32,
        pressure: f32,
        aperture: f32,
        embouchure: f32,
        key: f32,
        gains: [f32; 2],
        release: f32,
        quiet_frames: u32,
    }
);

impl Player {
    pub(super) fn new() -> Self {
        Self {
            cc_breath: 1.,
            cc_expression: 1.,
            cc_brightness: 0.5,
            cc_vibrato: -1.,
            ..Self::default()
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.state == IDLE
    }

    fn owns(&self, slot: u16, tone: u64) -> bool {
        self.state == BLOWING && self.slot == u32::from(slot) && self.tone == tone
    }

    fn release(&mut self, velocity: f32) {
        if self.state == BLOWING {
            self.state = RELEASING;
            self.release = 0.011 - 0.007 * velocity.clamp(0., 1.);
        }
    }

    pub(super) fn event(&mut self, event: GestureKind, frame: u64) {
        use GestureKind::*;
        match event {
            NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            }
            | NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi: pitch_midi,
                velocity,
                ..
            } if pitch_midi.is_finite() && velocity.is_finite() => {
                let glide = if let NoteGlide {
                    predecessor_tone_id,
                    glide_frames,
                    ..
                } = event
                {
                    if !self.owns(voice_slot, predecessor_tone_id.0) {
                        return;
                    }
                    Some(glide_frames)
                } else {
                    None
                };
                let midi = pitch_midi.clamp(0., 127.) as f32;
                let movement = (midi - self.pitch.target).abs();
                if self.idle() {
                    self.key = 0.5;
                } else if movement > 0. {
                    self.key = (0.3 + 0.09 * movement).min(1.);
                }
                if glide.is_none() {
                    // Closing the tongue does not empty the lungs or erase the bore.
                    self.onset = frame;
                    self.age = 0;
                    self.phase = 0.;
                }
                if glide.is_none() || self.tone != tone_id.0 {
                    // Expressions follow the onset on the same sample. A new tone gets
                    // its own lanes; a retune of the same tone keeps ongoing ramps.
                    self.lanes = Default::default();
                    self.supplied = 0;
                    for lane in [VOLUME, EXPRESSION, LEVEL] {
                        self.lanes[lane].set(1., 0);
                    }
                    self.lanes[PRESSURE].set(velocity, 0);
                    self.lanes[BRIGHTNESS].set(self.cc_brightness, 0);
                }
                self.state = BLOWING;
                self.quiet_frames = 0;
                self.slot = voice_slot.into();
                self.tone = tone_id.0;
                self.velocity = velocity.clamp(0., 1.);
                self.pitch.set(midi, glide.unwrap_or(0));
            }
            NoteOff {
                voice_slot,
                tone_id,
                release_velocity,
            } if self.owns(voice_slot, tone_id.0) => {
                self.release(release_velocity);
            }
            VoiceExpression {
                voice_slot,
                param,
                value,
            }
            | VoiceExpressionRamp {
                voice_slot,
                param,
                target: value,
                ..
            } if self.state == BLOWING
                && self.slot == u32::from(voice_slot)
                && value.is_finite() =>
            {
                let lane = usize::from(param.0);
                if let Some(ramp) = self.lanes.get_mut(lane) {
                    let frames = match event {
                        VoiceExpressionRamp {
                            duration_frames, ..
                        } => duration_frames,
                        _ => 0,
                    };
                    self.supplied |= 1 << lane;
                    ramp.set(value, frames);
                }
            }
            PitchBend { semitones } if semitones.is_finite() => self.pitch_bend = semitones,
            ControlChange { cc, value } if value.is_finite() => {
                let value = value.clamp(0., 1.);
                match cc {
                    1 => self.cc_vibrato = value,
                    2 => self.cc_breath = value,
                    11 => self.cc_expression = value,
                    74 => self.cc_brightness = value,
                    123 => self.release(0.),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn lane_or(&self, lane: usize, fallback: f32) -> f32 {
        if self.supplied & (1 << lane) == 0 {
            fallback
        } else {
            self.lanes[lane].value
        }
    }

    fn noise(&mut self, seed: u32) -> f32 {
        if self.age == 0 {
            // IDs differ between hosts. Only the authored seed, pitch and absolute
            // onset time select the stream; a slur continues it without a restart.
            let start = onset_seed(
                f64::from(self.pitch.target),
                self.onset ^ (u64::from(seed) << 32),
            );
            self.rng = ((start ^ (start >> 32)) as u32).max(1);
        }
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        (self.rng as i32) as f32 * (1. / 2_147_483_648.)
    }

    pub(super) fn advance(&mut self, params: &[f32], rate: f32) -> (Drive, [f32; 2]) {
        let cold = self.age == 0 && self.aperture == 0.;
        let elapsed = self.age as f32 / rate;
        let noise = self.noise(params[p::SEED].round() as u32);
        let blowing = self.state == BLOWING;
        // A pressure lane replaces velocity, including at exactly zero. The
        // continuous supply crosses the speaking threshold in both directions.
        let target = if blowing {
            (self.lane_or(PRESSURE, self.velocity).clamp(0., 1.)
                * params[p::BREATH]
                * self.cc_breath
                * self.cc_expression
                * self.lanes[EXPRESSION].value.max(0.))
            .clamp(0., 1.)
        } else {
            0.
        };
        let breath_time = if !blowing {
            self.release
        } else if elapsed < 0.045 {
            0.005 + 0.012 * (1. - self.velocity)
        } else {
            0.005
        };
        self.pressure += (target - self.pressure) / (1. + rate * breath_time);
        if target == 0. && self.pressure < 1e-7 {
            self.pressure = 0.;
        }

        // The tongue briefly occludes an already pressurised mouth. Velocity
        // shortens its opening stroke; a slur never restarts the stroke clock.
        let (aperture, tongue) = if elapsed < 0.03 {
            let strength = params[p::TONGUE].clamp(0., 1.);
            let open = ease((elapsed - 0.012 * strength) / (0.014 - 0.009 * self.velocity));
            let contact = (strength * (2. + self.velocity)).min(1.);
            (
                1. - contact * (1. - open),
                4. * open * (1. - open) * strength,
            )
        } else {
            (1., 0.)
        };
        self.aperture += (aperture - self.aperture) / (1. + 0.0005 * rate);

        let depth = if self.cc_vibrato >= 0. {
            60. * self.cc_vibrato
        } else {
            params[p::VIBRATO_DEPTH]
        };
        let depth = 60. * self.lane_or(VIBRATO, depth / 60.).clamp(0., 1.);
        self.depth += (depth - self.depth) / (1. + 0.005 * rate);
        let cents = self.depth * ease((elapsed - 0.075) / 0.16) * (TAU * self.phase).sin();
        self.phase += params[p::VIBRATO_RATE].clamp(2., 9.) / rate;
        if self.phase >= 1. {
            self.phase -= 1.;
        }
        let pressure = (self.pressure * self.aperture * (1. + 0.0012 * cents)).clamp(0., 1.);
        let brightness = self.lane_or(BRIGHTNESS, self.cc_brightness).clamp(0., 1.);
        let embouchure =
            (params[p::EMBOUCHURE] + 0.8 * (brightness - 0.5) + 0.0007 * cents).clamp(0., 1.);
        let bend = (self.pitch_bend + self.lanes[TUNING].value).clamp(-96., 96.);
        let level = self.lanes[VOLUME].value.max(0.) * self.lanes[LEVEL].value.max(0.);
        let gains = pan_gains(self.lanes[PAN].value).map(|x| x * level);
        if cold {
            self.embouchure = embouchure;
            self.bend = bend;
            self.gains = gains;
        } else {
            self.embouchure += (embouchure - self.embouchure) / (1. + 0.005 * rate);
            self.bend += (bend - self.bend) / (1. + 0.003 * rate);
            for (gain, goal) in self.gains.iter_mut().zip(gains) {
                *gain += (goal - *gain) / (1. + 0.002 * rate);
            }
        }
        let pitch = self.pitch.value + self.bend + 0.01 * cents;
        let drive = Drive {
            profile: params[p::PROFILE].round().clamp(0., 4.) as u32,
            midi: self.pitch.target,
            frequency: 440. * ((pitch - 69.) / 12.).exp2(),
            pressure,
            embouchure: self.embouchure,
            air: params[p::AIR].clamp(0., 1.),
            tongue: tongue * self.pressure,
            key: self.key * params[p::KEYS].clamp(0., 1.) * noise * target,
            noise,
            formant: params[p::FORMANT],
            warmth: params[p::WARMTH].clamp(0., 1.),
        };
        self.key -= self.key / (1. + 0.003 * rate);
        if self.key < 1e-6 {
            self.key = 0.;
        }
        self.pitch.advance();
        for lane in &mut self.lanes {
            lane.advance();
        }
        self.age = self.age.saturating_add(1);
        (drive, self.gains)
    }

    /// Require uninterrupted quiet after the supply is exhausted, not just a
    /// zero crossing. Held notes at zero breath can still come back to life.
    pub(super) fn settled(&mut self, magnitude: f32, rate: f32) -> bool {
        if self.state == RELEASING && self.pressure == 0. && magnitude < 1e-7 {
            self.quiet_frames += 1;
            if self.quiet_frames as f32 >= 0.04 * rate {
                self.state = IDLE;
                self.aperture = 0.;
                return true;
            }
        } else {
            self.quiet_frames = 0;
        }
        false
    }
}

fn ease(x: f32) -> f32 {
    let u = x.clamp(0., 1.);
    u * u * (3. - 2. * u)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::note;
    use muz_types::{DefId, ParamIdx};

    #[test]
    fn held_breath_can_fall_silent_and_reopen_without_a_new_attack() {
        let mut player = Player::new();
        let mut params = crate::registry::catalogue_defaults("synth.woodwind");
        params[p::VIBRATO_DEPTH] = 0.;
        player.event(note(69.).kind, 0);
        for _ in 0..4096 {
            player.advance(&params, 48_000.);
        }
        let ramp = |target| GestureKind::VoiceExpressionRamp {
            voice_slot: 0,
            param: ParamIdx(PRESSURE as u16),
            target,
            duration_frames: 1024,
        };
        player.event(ramp(0.), 4096);
        let mut previous = player.advance(&params, 48_000.).0.pressure;
        assert!(previous > 0.7);
        for _ in 0..6144 {
            let pressure = player.advance(&params, 48_000.).0.pressure;
            assert!(pressure <= previous + 1e-5 && previous - pressure < 0.002);
            previous = pressure;
        }
        assert_eq!(previous, 0.);
        player.event(
            GestureKind::NoteGlide {
                voice_slot: 0,
                voicing_id: DefId(1),
                tone_id: DefId(2),
                predecessor_tone_id: DefId(2),
                target_pitch_midi: 70.,
                glide_frames: 256,
                velocity: 1.,
            },
            10241,
        );
        for _ in 0..1024 {
            assert_eq!(player.advance(&params, 48_000.).0.pressure, 0.);
        }
        player.event(ramp(0.6), 11265);
        for _ in 0..2048 {
            let (drive, _) = player.advance(&params, 48_000.);
            assert_eq!(drive.tongue, 0.);
            assert!(drive.pressure >= previous);
            previous = drive.pressure;
        }
        assert!(previous > 0.59);
    }

    #[test]
    fn vibrato_depth_is_in_cents_and_does_not_move_the_fingering() {
        let mut params = crate::registry::catalogue_defaults("synth.woodwind");
        params[p::VIBRATO_RATE] = 5.;
        params[p::VIBRATO_DEPTH] = 30.;
        for (midi, hz) in [(57., 220.), (81., 880.)] {
            let mut player = Player::new();
            player.event(note(midi).kind, 0);
            // At 250 ms the LFO is at its second crest, after the entrance fade.
            for _ in 0..12_000 {
                player.advance(&params, 48_000.);
            }
            let (drive, _) = player.advance(&params, 48_000.);
            let excursion = 1200. * (drive.frequency / hz).log2();
            assert!((excursion - 30.).abs() < 0.1, "{excursion} cents");
            assert_eq!(drive.midi, midi as f32);
        }
    }
}
