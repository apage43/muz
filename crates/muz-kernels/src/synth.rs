use super::{fx::FilterState, processor::*};
use muz_types::{GestureKind, NodeId};
use std::f32::consts::TAU;

state!(
    pub(crate) struct Voice {
        stage: u32,
        tone: u64,
        phase: f32,
        lfo: f32,
        velocity: f32,
        env: f32,
        release_level: f32,
        pitch: f64,
        target: f64,
        glide: u32,
        filter: FilterState,
        formant: FilterState,
    }
);
state!(
    pub struct Studio {
        voices: [Voice; 16],
    }
);
pub type StudioSynthKernel = Processor<Studio>;
impl Processor<Studio> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(
            id,
            rate,
            &crate::registry::catalogue_defaults("synth.studio"),
        )
    }
}
fn blep(phase: f32, dt: f32) -> f32 {
    if phase < dt {
        let x = phase / dt;
        2. * x - x * x - 1.
    } else if phase > 1. - dt {
        let x = (phase - 1.) / dt;
        x * x + 2. * x + 1.
    } else {
        0.
    }
}
impl Dsp for Studio {
    const MAGIC: u32 = 0x53594e31;
    fn event(&mut self, event: GestureKind, _frame: u64) {
        match event {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            } => {
                self.voices[voice_slot as usize % 16] = Voice {
                    stage: 1,
                    pitch: pitch_midi,
                    target: pitch_midi,
                    velocity,
                    tone: tone_id.0,
                    ..Default::default()
                };
            }
            GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi,
                glide_frames,
                velocity,
                ..
            } => {
                let v = &mut self.voices[voice_slot as usize % 16];
                if v.stage == 0 {
                    v.stage = 1;
                    v.pitch = target_pitch_midi;
                }
                if v.stage == 4 {
                    v.stage = 2;
                }
                v.tone = tone_id.0;
                v.target = target_pitch_midi;
                v.glide = glide_frames;
                v.velocity = velocity;
                if glide_frames == 0 {
                    v.pitch = v.target;
                }
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                let v = &mut self.voices[voice_slot as usize % 16];
                if v.tone == tone_id.0 && v.stage != 0 {
                    v.release_level = v.env;
                    v.stage = 4;
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } if param.0 == 0 => self.voices[voice_slot as usize % 16].velocity = value,
            _ => {}
        }
    }
    fn sample(&mut self, p: &Params, rate: f32, _input: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        // The same slots serve synth.studio, sampler.clean_strat and vocal.synth.
        use muz_types::devices::param::synth_studio::*;
        let mut sum = 0.;
        for v in self.voices.iter_mut().filter(|v| v.stage != 0) {
            let sustain = p[SUSTAIN].clamp(0., 1.);
            match v.stage {
                1 => {
                    v.env += 1. / (p[ATTACK_S] * rate).max(1.);
                    if v.env >= 1. {
                        v.env = 1.;
                        v.stage = 2;
                    }
                }
                2 => {
                    v.env -= (1. - sustain) / (p[DECAY_S] * rate).max(1.);
                    if v.env <= sustain {
                        v.env = sustain;
                        v.stage = 3;
                    }
                }
                3 => v.env = sustain,
                _ => {
                    v.env -= v.release_level / (p[RELEASE_S] * rate).max(1.);
                    if v.env <= 0. {
                        v.env = 0.;
                        v.stage = 0;
                        continue;
                    }
                }
            }
            if v.glide > 0 {
                v.pitch += (v.target - v.pitch) / f64::from(v.glide);
                v.glide -= 1;
            }
            let pitch = v.pitch as f32 + p[VIBRATO_SEMITONES] * (TAU * v.lfo).sin();
            let dt = (440. * 2f32.powf((pitch - 69.) / 12.) / rate).clamp(1e-8, 0.48);
            let phase = v.phase;
            let wave = match p[WAVEFORM].round() as u32 {
                1 => {
                    let square = if phase < 0.5 { 1. } else { -1. };
                    square + blep(phase, dt) - blep((phase + 0.5).fract(), dt)
                }
                2 => (TAU * phase).sin(),
                3 => 1. - 4. * (phase - 0.5).abs(),
                _ => 2. * phase - 1. - blep(phase, dt),
            };
            v.phase = (phase + dt).fract();
            v.lfo = (v.lfo + p[VIBRATO_HZ].clamp(0., 30.) / rate).fract();
            let filtered = v.filter.filter(
                wave,
                p[CUTOFF_HZ],
                p[RESONANCE],
                p[FILTER_MODE].round() as u32,
                rate,
            );
            let filtered = if p[WAVEFORM].round() == 4. {
                filtered + v.formant.filter(wave, 1800., 5., 2, rate)
            } else {
                filtered
            };
            sum += (filtered * p[DRIVE]).tanh() * v.env * v.velocity.clamp(0., 1.);
        }
        [sum * db_gain(p[GAIN_DB]); 2]
    }
}

state!(
    pub(crate) struct Hit {
        note: u32,
        age: u32,
        phase: f32,
        metal: f32,
        last_noise: f32,
        rng: u32,
        velocity: f32,
    }
);
state!(
    pub struct Drums {
        hits: [Hit; 16],
    }
);
pub type DrumSynthKernel = Processor<Drums>;
impl Processor<Drums> {
    pub fn new(id: NodeId, rate: u32) -> Self {
        Self::build(
            id,
            rate,
            &crate::registry::catalogue_defaults("synth.drums"),
        )
    }
}
impl Dsp for Drums {
    const MAGIC: u32 = 0x44524d31;
    fn event(&mut self, event: GestureKind, frame: u64) {
        if let GestureKind::NoteOn {
            voice_slot,
            pitch_midi,
            velocity,
            ..
        } = event
        {
            let note = pitch_midi.round() as u32;
            if note == 42 {
                for h in &mut self.hits {
                    if h.note == 46 {
                        h.velocity = 0.;
                    }
                }
            }
            self.hits[voice_slot as usize % 16] = Hit {
                note,
                rng: {
                    let seed = crate::engine::onset_seed(pitch_midi, frame);
                    (seed as u32 ^ (seed >> 32) as u32 ^ note) | 1
                },
                velocity,
                ..Default::default()
            };
        }
    }
    fn sample(&mut self, p: &Params, rate: f32, _input: [f32; 2], _key: [f32; 2]) -> [f32; 2] {
        let mut mix = 0.;
        for h in self.hits.iter_mut().filter(|h| h.velocity > 0.) {
            let t = h.age as f32 / rate;
            h.rng ^= h.rng << 13;
            h.rng ^= h.rng >> 17;
            h.rng ^= h.rng << 5;
            let noise = (h.rng as i32) as f32 / 2147483648.;
            let bright = (noise - h.last_noise) * 0.5;
            h.last_noise = noise;
            let (freq, decay) = match h.note {
                35 | 36 => (48. + 120. * (-t * 42.).exp(), 8.),
                38 | 40 => (175. + 60. * (-t * 30.).exp(), 14.),
                42 => (3800., 55.),
                46 => (3800., 8.),
                49 => (2700., 3.5),
                39 => (700., 17.),
                n => (
                    75. * 2f32.powf((n as f32 - 41.) / 12.) + 48. * (-t * 25.).exp(),
                    9.,
                ),
            };
            h.phase = (h.phase + (freq / rate).min(0.45)).fract();
            h.metal = (h.metal + (freq * 1.414 / rate).min(0.47)).fract();
            let body = (TAU * h.phase).sin();
            let wave = match h.note {
                35 | 36 => body + 0.45 * bright * (-t * 500.).exp(),
                38 | 40 => 0.5 * body * (-t * 18.).exp() + 0.85 * bright,
                42 | 46 | 49 => 0.85 * bright + 0.15 * body * (TAU * h.metal).sin(),
                39 => {
                    bright
                        * (if t < 0.032 {
                            0.35 + 0.65 * (-220. * (t % 0.011)).exp()
                        } else {
                            0.55
                        })
                }
                _ => body + 0.18 * bright * (-t * 150.).exp(),
            };
            mix += wave * h.velocity * (-t * decay).exp();
            h.age = h.age.saturating_add(1);
            if t * decay > 12. {
                h.velocity = 0.;
            }
        }
        [mix * db_gain(p[muz_types::devices::param::synth_drums::GAIN_DB]); 2]
    }
}
