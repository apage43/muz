//! Sample slices are decoded and warped at construction. Timeline zones use project frames.
use crate::{
    engine::{Engine, Unit},
    processor::db_gain,
    samples, warp,
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::{collections::HashMap, io, path::Path, sync::Arc};
struct Zone {
    spec: SampleZoneSpec,
    audio: Arc<[[f32; 2]]>,
    rate: f64,
    pan: [f32; 2],
    start: f64,
    end: f64,
    loops: Option<(f64, f64)>,
    gain: f32,
    fade: f64,
}
impl Zone {
    fn sample(&self, pos: f64, looping: bool) -> [f32; 2] {
        let taps = self.loops.filter(|&(a, b)| looping && pos >= a && pos < b);
        let y = samples::interpolate(pos, self.audio.len(), taps, |i| self.audio[i]);
        std::array::from_fn(|c| y[c] * self.gain * self.pan[c])
    }
    fn step(&self, rate: f32, pitch: f64) -> f64 {
        self.rate / rate as f64 * 2f64.powf((pitch - self.spec.root_midi) / 12.)
    }
}
state!(
    struct Voice {
        stage: u32,
        zone: u32,
        slot: u32,
        tone: u64,
        pos: f64,
        step: f64,
        level: f32,
        gain: f32,
        age: u64,
    }
);
struct Zones {
    zones: Vec<Zone>,
    timeline: Vec<usize>,
    voices: [Voice; 32],
    frame: u64,
    next: u64,
}
payload!(Zones, voices, frame, next);
pub struct SampleZoneKernel(Engine<Zones>);
impl SampleZoneKernel {
    pub const DEVICE_ID: &'static str = "sampler.zones";
    pub fn configure(&mut self, param: ParamIdx, value: f32) {
        self.0.configure(param, value);
    }
    pub fn new(id: NodeId, rate: u32, zones: Vec<SampleZoneSpec>) -> io::Result<Self> {
        Self::with_pans(id, rate, zones.into_iter().map(|z| (z, 0.)))
    }
    /// Pan is normalized from -1 (left) to 1 (right).
    pub fn with_pans(
        id: NodeId,
        rate: u32,
        specs: impl IntoIterator<Item = (SampleZoneSpec, f32)>,
    ) -> io::Result<Self> {
        let mut zones = vec![];
        let mut timeline = vec![];
        let mut cache = HashMap::new();
        for (spec, pan) in specs {
            let fail = || io::Error::from(io::ErrorKind::InvalidInput);
            if rate == 0
                || !spec.root_midi.is_finite()
                || !(-120. ..=120.).contains(&spec.gain_db)
                || !(-1. ..=1.).contains(&pan)
                || !(0.125..=8.).contains(&spec.stretch)
                || spec.lokey > spec.hikey
                || spec.lovel > spec.hivel
                || spec.song_seconds.is_some_and(|s| !s.is_finite())
                || spec.choke_group.is_some_and(|g| !(1..=16).contains(&g))
            {
                return Err(fail());
            }
            let path = Path::new(&spec.path);
            let path = if path.is_file() {
                path.into()
            } else {
                samples::resolve(path)
            };
            let (sr, mut audio): (f64, Arc<[[f32; 2]]>) = match cache.get(&path) {
                Some(pair) => Clone::clone(pair),
                None => {
                    let (sr, l, r) = samples::load(&path)?;
                    let audio: Arc<[[f32; 2]]> =
                        l.into_iter().zip(r).map(|(a, b)| [a, b]).collect();
                    let pair = (sr as f64, audio);
                    cache.insert(path, pair.clone());
                    pair
                }
            };
            let len = audio.len() as f64;
            let mut start = spec.offset_s * sr;
            let mut end = spec.end_s.map_or(len, |x| x * sr);
            if !(0. ..len).contains(&start) || !end.is_finite() || end.round() > len || end <= start
            {
                return Err(fail());
            }
            end = end.min(len);
            let mut loops = spec.loop_bounds_s.map(|(a, b)| (a * sr, b * sr));
            if let Some((a, b)) = loops {
                if !(start..end).contains(&a) || !b.is_finite() || b <= a || b.round() > end.round()
                {
                    return Err(fail());
                }
                loops = Some((a, b.min(end)))
            }
            let mut playback_rate = sr;
            if (spec.stretch - 1.).abs() > 1e-6 {
                match spec.warp {
                    WarpMode::None => playback_rate /= spec.stretch,
                    mode => {
                        let slice = &audio[start.floor() as usize..end.ceil() as usize];
                        let warped = match mode {
                            WarpMode::BeatsWsola => warp::wsola_stretch(slice, sr, spec.stretch),
                            WarpMode::Spectral => warp::spectral_stretch(slice, sr, spec.stretch),
                            WarpMode::None => unreachable!(),
                        };
                        let origin = start.floor();
                        audio = warped.into();
                        end = audio.len() as f64;
                        loops = loops
                            .map(|(a, b)| {
                                (
                                    ((a - origin) * spec.stretch).min(end),
                                    ((b - origin) * spec.stretch).min(end),
                                )
                            })
                            .filter(|(a, b)| b > a);
                        start = 0.;
                    }
                }
            }
            if spec.song_seconds.is_some() {
                timeline.push(zones.len())
            }
            let fade = if spec.end_s.is_some() || spec.reverse || spec.warp != WarpMode::None {
                (0.0015 * sr).min((end - start) * 0.25)
            } else {
                0.
            };
            zones.push(Zone {
                fade,
                gain: db_gain(spec.gain_db),
                spec,
                audio,
                rate: playback_rate,
                start,
                end,
                loops,
                pan: [1. - pan.max(0.), 1. + pan.min(0.)],
            });
        }
        Ok(Self(Engine::build(
            id,
            rate,
            Zones {
                zones,
                timeline,
                voices: Default::default(),
                frame: 0,
                next: 0,
            },
            vec![0.],
        )))
    }
}
impl Unit for Zones {
    const MAGIC: u32 = 0x5a4f4e45;
    fn reset(&mut self, _: u32) {
        self.voices.fill(Default::default());
        self.next = 0;
        self.frame = 0
    }
    fn event(&mut self, e: GestureKind, rate: u32) {
        match e {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            } => {
                let key = pitch_midi.round().clamp(0., 127.) as u8;
                let vel = (velocity * 127.).round() as u8;
                let matches = self.zones.iter().enumerate().filter(|(_, z)| {
                    z.spec.song_seconds.is_none()
                        && (z.spec.lokey..=z.spec.hikey).contains(&key)
                        && (z.spec.lovel..=z.spec.hivel).contains(&vel)
                });
                let n = matches.clone().count();
                if n == 0 {
                    return;
                }
                let (idx, z) = matches
                    .into_iter()
                    .nth((self.next % n as u64) as usize)
                    .unwrap();
                self.next = self.next.wrapping_add(1);
                if let Some(g) = z.spec.choke_group {
                    for v in &mut self.voices {
                        if v.stage != 0 && self.zones[v.zone as usize].spec.choke_group == Some(g) {
                            v.stage = 3;
                        }
                    }
                }
                let i = self
                    .voices
                    .iter()
                    .position(|v| v.stage == 0)
                    .unwrap_or_else(|| {
                        self.voices
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, v)| v.age)
                            .unwrap()
                            .0
                    });
                self.voices[i] = Voice {
                    stage: 1,
                    zone: idx as u32,
                    slot: voice_slot.into(),
                    tone: tone_id.0,
                    pos: if z.spec.reverse {
                        (z.end - 1.).max(z.start)
                    } else {
                        z.start
                    },
                    step: z.step(rate as f32, pitch_midi),
                    gain: velocity.clamp(0., 1.),
                    level: 0.,
                    age: self.next,
                };
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                for v in &mut self.voices {
                    if v.stage == 1
                        && v.slot == voice_slot as u32
                        && v.tone == tone_id.0
                        && !self.zones[v.zone as usize].spec.one_shot
                    {
                        v.stage = 2
                    }
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut out = [0.; 2];
        for &i in &self.timeline {
            let z = &self.zones[i];
            let elapsed =
                (self.frame as f64 - (z.spec.song_seconds.unwrap() * rate as f64).round()) * z.rate
                    / rate as f64;
            if elapsed >= 0. {
                let pos = if z.spec.reverse {
                    z.end - 1. - elapsed
                } else {
                    z.start + elapsed
                };
                if (z.start..z.end).contains(&pos) {
                    let y = z.sample(pos, false);
                    for ch in 0..2 {
                        out[ch] += y[ch]
                    }
                }
            }
        }
        self.frame = self.frame.wrapping_add(1);
        for v in &mut self.voices {
            if v.stage == 0 {
                continue;
            }
            let z = &self.zones[v.zone as usize];
            if v.stage == 1
                && let Some((a, b)) = z.loops
                && ((!z.spec.reverse && v.pos >= b) || (z.spec.reverse && v.pos < a))
            {
                v.pos = a + (v.pos - a).rem_euclid(b - a)
            }
            if !(z.start..z.end).contains(&v.pos) {
                v.stage = 0;
                continue;
            }
            v.level = match v.stage {
                1 => (v.level + 1. / (0.002 * rate).max(1.)).min(1.),
                2 => v.level - 1. / (0.035 * rate).max(1.),
                _ => v.level - 1. / (0.006 * rate).max(1.),
            };
            if v.level <= 0. {
                v.stage = 0;
                continue;
            }
            let y = z.sample(v.pos, v.stage == 1);
            let edge = if z.fade > 1. {
                let t = ((v.pos - z.start).min(z.end - 1. - v.pos) / z.fade).clamp(0., 1.);
                (0.5 - 0.5 * (std::f64::consts::PI * t).cos()) as f32
            } else {
                1.
            };
            for ch in 0..2 {
                out[ch] += edge * v.gain * v.level * y[ch]
            }
            v.pos += if z.spec.reverse { -v.step } else { v.step };
        }
        out.map(|v| v * db_gain(p[0]))
    }
}
impl SnapshotBlob for SampleZoneKernel {
    fn snapshot_byte_len(&self) -> usize {
        self.0.snapshot_byte_len()
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        self.0.write_snapshot(rate, dst)
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        self.0.read_snapshot(rate, src)
    }
}
impl AudioKernel for SampleZoneKernel {
    fn node_id(&self) -> NodeId {
        self.0.node_id()
    }
    fn horizon(&self) -> RenderHorizon {
        self.0.horizon()
    }
    fn reset(&mut self, rate: u32) {
        self.0.reset(rate)
    }
    fn process(&mut self, t: TransportSlice, events: &[GestureEvent], audio: &mut AudioBlock<'_>) {
        self.0.unit.frame = t.start_frame;
        self.0.process(t, events, audio)
    }
}
