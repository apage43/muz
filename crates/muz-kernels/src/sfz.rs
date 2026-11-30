use crate::{
    engine::{Engine, Unit},
    processor::db_gain,
    samples::{self, Stereo},
    sfz_parse::{self, LoopMode, Region},
};
use muz_types::*;
use std::{collections::HashMap, io, path::Path};

state!(
    struct SampleVoice {
        stage: u32,
        region: u32,
        slot: u32,
        tone: u64,
        onset: u64,
        cursor: f64,
        step: f64,
        level: f32,
        release_step: f32,
        velocity: f32,
    }
);
state!(
    struct Held {
        active: u32,
        tone: u64,
        pitch: f64,
        velocity: f32,
        sequence: u32,
    }
);
pub struct Sfz {
    regions: Vec<Region>,
    samples: Vec<Stereo>,
    keys: [Vec<u32>; 128],
    voices: [SampleVoice; 64],
    held: [Held; 16],
    rr: [u32; 128],
    rng: u32,
    clock: u64,
}
payload!(Sfz, voices, held, rr, rng, clock);
pub type SfzKernel = Engine<Sfz>;
impl SfzKernel {
    pub fn load(id: NodeId, rate: u32, path: &Path) -> io::Result<Self> {
        let regions = if path.is_dir() {
            sfz_parse::directory(path)?
        } else {
            sfz_parse::parse(
                &std::fs::read_to_string(path)?,
                path.parent().unwrap_or(Path::new("")),
            )?
        };
        Self::from_regions(id, rate, regions)
    }
    pub fn from_text(id: NodeId, rate: u32, src: &str, base: &Path) -> io::Result<Self> {
        Self::from_regions(id, rate, sfz_parse::parse(src, base)?)
    }
    fn from_regions(id: NodeId, rate: u32, mut regions: Vec<Region>) -> io::Result<Self> {
        if regions.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut cache = HashMap::new();
        let mut data = Vec::new();
        let mut keys: [Vec<u32>; 128] = std::array::from_fn(|_| Vec::new());
        for (i, r) in regions.iter_mut().enumerate() {
            if let Some(index) = cache.get(&r.path) {
                r.sample = *index
            } else {
                r.sample = data.len();
                data.push(samples::load(&r.path)?);
                cache.insert(r.path.clone(), r.sample);
            }
            let len = data[r.sample].1.len();
            r.end = len.min(r.end.saturating_add(1));
            r.loop_end = r.end.min(r.loop_end.saturating_add(1));
            r.loop_start = r.loop_start.max(r.offset);
            for key in r.low..=r.high {
                keys[key as usize].push(i as u32);
            }
        }
        Ok(Engine::build(
            id,
            rate,
            Sfz {
                regions,
                samples: data,
                keys,
                voices: [SampleVoice::default(); 64],
                held: Default::default(),
                rr: [0; 128],
                rng: 1,
                clock: 0,
            },
            vec![0.],
        ))
    }
}
impl Sfz {
    fn release(&mut self, slot: usize, tone: u64, rate: u32) {
        for v in &mut self.voices {
            if v.stage != 0
                && v.stage != 4
                && v.slot == slot as u32
                && v.tone == tone
                && let Some(r) = self.regions.get(v.region as usize)
                && r.looping != LoopMode::OneShot
                && !r.release_trigger
            {
                v.stage = 4;
                v.release_step = v.level / (r.release * rate as f32).max(1.);
            }
        }
    }
    fn trigger(&mut self, slot: usize, h: Held, release: bool, rate: u32) {
        let key = h.pitch.round().clamp(0., 127.) as usize;
        let vel = (h.velocity * 127.).round() as u8;
        self.clock = self.clock.wrapping_add(1);
        self.rng = self.rng.wrapping_mul(1664525).wrapping_add(1013904223);
        let rand = (self.rng >> 8) as f32 / 16777216.;
        for &idx in &self.keys[key] {
            let r = &self.regions[idx as usize];
            if r.release_trigger != release
                || !(r.lovel..=r.hivel).contains(&vel)
                || rand < r.lorand
                || rand >= r.hirand
                || h.sequence % r.length + 1 != r.position
                || r.offset >= r.end
            {
                continue;
            }
            if r.group != 0 {
                for v in &mut self.voices {
                    if v.stage != 0
                        && v.onset != self.clock
                        && self
                            .regions
                            .get(v.region as usize)
                            .is_some_and(|other| other.off_by == r.group)
                    {
                        v.stage = 0;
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
                        .min_by_key(|(_, v)| v.onset)
                        .unwrap()
                        .0
                });
            let step = self.samples[r.sample].0 as f64 / rate.max(1) as f64
                * 2f64.powf(
                    (h.pitch - r.root as f64 + r.transpose as f64 + r.tune as f64 * 0.01) / 12.,
                );
            self.voices[i] = SampleVoice {
                stage: 1,
                region: idx,
                slot: slot as u32,
                tone: h.tone,
                onset: self.clock,
                cursor: r.offset as f64,
                step,
                velocity: h.velocity,
                ..Default::default()
            };
        }
    }
}
impl Unit for Sfz {
    const MAGIC: u32 = 0x53465a32;
    fn reset(&mut self, _: u32) {
        self.voices.fill(Default::default());
        self.held.fill(Default::default());
        self.rr.fill(0);
        self.rng = 1;
        self.clock = 0;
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
                let slot = voice_slot as usize % 16;
                if self.held[slot].active != 0 {
                    self.release(slot, self.held[slot].tone, rate);
                }
                let key = pitch_midi.round().clamp(0., 127.) as usize;
                let h = Held {
                    active: 1,
                    tone: tone_id.0,
                    pitch: pitch_midi,
                    velocity,
                    sequence: self.rr[key],
                };
                self.rr[key] = self.rr[key].wrapping_add(1);
                self.held[slot] = h;
                self.trigger(slot, h, false, rate);
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                let slot = voice_slot as usize % 16;
                let h = self.held[slot];
                if h.active == 0 || h.tone != tone_id.0 {
                    return;
                }
                self.release(slot, h.tone, rate);
                self.held[slot].active = 0;
                self.trigger(slot, h, true, rate);
            }
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut y = [0.; 2];
        for v in self.voices.iter_mut().filter(|v| v.stage != 0) {
            let Some(r) = self.regions.get(v.region as usize) else {
                v.stage = 0;
                continue;
            };
            let looping = (r.looping == LoopMode::Continuous
                || (r.looping == LoopMode::Sustain && v.stage != 4))
                && r.loop_end > r.loop_start;
            if looping && v.cursor >= r.loop_end as f64 {
                v.cursor = r.loop_start as f64
                    + (v.cursor - r.loop_start as f64) % (r.loop_end - r.loop_start) as f64;
            }
            let i = v.cursor as usize;
            if i >= r.end {
                v.stage = 0;
                continue;
            }
            match v.stage {
                1 => {
                    v.level = (v.level + 1. / (r.attack * rate).max(1.)).min(1.);
                    if v.level == 1. {
                        v.stage = 2;
                    }
                }
                2 => {
                    v.level =
                        (v.level - (1. - r.sustain) / (r.decay * rate).max(1.)).max(r.sustain);
                    if v.level == r.sustain {
                        v.stage = 3;
                    }
                }
                4 => {
                    v.level -= v.release_step;
                    if v.level <= 0. {
                        v.stage = 0;
                        continue;
                    }
                }
                _ => {}
            }
            let next = if looping && i + 1 >= r.loop_end {
                r.loop_start
            } else {
                (i + 1).min(r.end - 1)
            };
            let frac = v.cursor.fract() as f32;
            let (_, l, right) = &self.samples[r.sample];
            let amp = v.level * v.velocity * r.gain;
            y[0] += (l[i] + frac * (l[next] - l[i])) * amp * (1. - r.pan.max(0.));
            y[1] += (right[i] + frac * (right[next] - right[i])) * amp * (1. + r.pan.min(0.));
            v.cursor += v.step;
        }
        let g = db_gain(p[0]);
        y.map(|v| v * g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tests::{note, process, snapshot},
        write_wav_stereo,
    };
    use muz_rt::{AudioKernel, SnapshotBlob};
    const RATE: u32 = 48000;
    #[test]
    fn indexed_layers_round_robin_choke_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("samples");
        std::fs::create_dir(&base).unwrap();
        for (name, value) in [("a", 0.25), ("b", 0.75)] {
            write_wav_stereo(
                &base.join(format!("{name} note.wav")),
                RATE,
                &[value; 61],
                &[value; 61],
            )
            .unwrap();
        }
        let mut text = String::from(
            "#define $DIR samples\n#define $ROOT c4\n<control> default_path=$DIR/ <global> ampeg_sustain=100 <master> loop_mode=loop_continuous <group> key=$ROOT off_by=2 seq_length=2\n<region> sample=a note.wav seq_position=1 <region> sample=b note.wav seq_position=2\n<group> key=f#3 group=2 <region> sample=b note.wav\n",
        );
        for i in 3..12000 {
            text.push_str(&format!("<region> key={} sample=a note.wav\n", 80 + i % 40));
        }
        let mut k = SfzKernel::from_text(NodeId(0), RATE, &text, tmp.path()).unwrap();
        assert_eq!(k.unit.regions.len(), 12000);
        assert_eq!(k.unit.keys[60].len(), 2);
        assert_eq!(k.unit.keys[54].len(), 1);
        assert_eq!(k.unit.samples.len(), 2);
        let event = |slot, pitch| {
            let mut n = note(pitch);
            if let GestureKind::NoteOn {
                voice_slot,
                tone_id,
                ..
            } = &mut n.kind
            {
                *voice_slot = slot;
                *tone_id = DefId(slot.into());
            }
            n
        };
        let x = process(&mut k, &[event(0, 60.)], &[0.; 87], &[]);
        assert_eq!(x[86], 0.2);
        let blob = snapshot(&k);
        let render = |k: &mut SfzKernel| {
            let a = process(k, &[event(1, 60.)], &[0.; 41], &[]);
            let b = process(k, &[event(2, 54.)], &[0.; 33], &[]);
            assert_eq!(a[40], 0.8);
            assert_eq!(b[32], 0.6);
            [a, b]
        };
        let expected = render(&mut k);
        k.reset(RATE);
        k.read_snapshot(RATE, &blob).unwrap();
        assert_eq!(expected, render(&mut k));
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::{tests::note, write_wav_stereo};
    #[test]
    fn dispatch_velocity_and_sequence_layers() {
        use std::{fmt::Write, hint::black_box, time::Instant};
        let dir = tempfile::tempdir().unwrap();
        write_wav_stereo(&dir.path().join("layer.wav"), 48000, &[1.; 4], &[1.; 4]).unwrap();
        let mut src = String::from("<global> sample=layer.wav seq_length=6\n");
        for key in 0..125 {
            writeln!(src, "<group> key={key}").unwrap();
            for band in 0..16 {
                for seq in 1..=6 {
                    writeln!(
                        src,
                        "<region> lovel={} hivel={} seq_position={seq}",
                        band * 8,
                        band * 8 + 7
                    )
                    .unwrap();
                }
            }
        }
        let mut kernel = SfzKernel::from_text(NodeId(0), 48000, &src, dir.path()).unwrap();
        assert_eq!(kernel.unit.regions.len(), 12000);
        assert_eq!(kernel.unit.keys[64].len(), 96);
        let start = Instant::now();
        const COUNT: u32 = 100000;
        for i in 0..COUNT {
            let e = note(f64::from(i % 125));
            black_box(&mut kernel.unit).event(black_box(e.kind), 48000);
        }
        let ns = start.elapsed().as_nanos() / u128::from(COUNT);
        eprintln!("sfz_note_on_mean_ns={ns}");
        assert_eq!(kernel.unit.clock, u64::from(COUNT));
    }
}
