//! Sample slices are decoded and warped at construction. Timeline zones use project frames.
use crate::{
    UnansweredNotes,
    engine::{Engine, Unit},
    mono::{HeldNotes, is_mono, overlap_glide_frames},
    processor::{Ramp, db_gain},
    samples, warp,
};
use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::devices::param::sampler_zones;
use muz_types::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
    time::SystemTime,
};

/// Upper bound on decoded stereo PCM retained strongly in the process-global
/// LRU cache (256 MiB ≈ 33.5M stereo `f32` frames). Buffers still held by live
/// `SampleZoneKernel` instances always remain deduplicated via the `Weak` map
/// even if total live audio exceeds this budget.
const MAX_STRONG_CACHE_BYTES: usize = 256 * 1024 * 1024;
const WEAK_PRUNE_INTERVAL: usize = 64;

/// Decoded stereo sample frames.
pub(crate) type Frames = [[f32; 2]];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SampleCacheKey {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

struct StrongEntry {
    rate: f64,
    audio: Arc<Frames>,
    bytes: usize,
    seq: u64,
}

struct SampleCache {
    weak: HashMap<SampleCacheKey, (f64, Weak<Frames>)>,
    strong: HashMap<SampleCacheKey, StrongEntry>,
    lru: BTreeMap<u64, SampleCacheKey>,
    strong_by_path: HashMap<PathBuf, SampleCacheKey>,
    strong_bytes: usize,
    max_strong_bytes: usize,
    next_seq: u64,
    inserts_since_prune: usize,
}

impl SampleCache {
    fn new(max_strong_bytes: usize) -> Self {
        Self {
            weak: HashMap::new(),
            strong: HashMap::new(),
            lru: BTreeMap::new(),
            strong_by_path: HashMap::new(),
            strong_bytes: 0,
            max_strong_bytes,
            next_seq: 0,
            inserts_since_prune: 0,
        }
    }

    fn get(&mut self, key: &SampleCacheKey) -> Option<(f64, Arc<Frames>)> {
        if let Some(entry) = self.strong.get_mut(key) {
            self.lru.remove(&entry.seq);
            self.next_seq = self.next_seq.wrapping_add(1);
            entry.seq = self.next_seq;
            self.lru.insert(entry.seq, key.clone());
            return Some((entry.rate, Arc::clone(&entry.audio)));
        }
        let upgraded = self
            .weak
            .get(key)
            .map(|(rate, weak)| (*rate, weak.upgrade()));
        match upgraded {
            Some((rate, Some(audio))) => {
                self.insert_strong(key.clone(), rate, Arc::clone(&audio));
                Some((rate, audio))
            }
            Some((_, None)) => {
                self.weak.remove(key);
                None
            }
            None => None,
        }
    }

    fn insert(&mut self, key: SampleCacheKey, rate: f64, audio: Arc<Frames>) -> (f64, Arc<Frames>) {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        self.weak
            .insert(key.clone(), (rate, Arc::downgrade(&audio)));
        self.insert_strong(key, rate, Arc::clone(&audio));
        self.inserts_since_prune += 1;
        if self.inserts_since_prune >= WEAK_PRUNE_INTERVAL {
            self.inserts_since_prune = 0;
            self.prune_dead_weak();
        }
        (rate, audio)
    }

    fn insert_strong(&mut self, key: SampleCacheKey, rate: f64, audio: Arc<Frames>) {
        if self.strong.contains_key(&key) {
            return;
        }
        if let Some(old_key) = self.strong_by_path.remove(&key.path)
            && old_key != key
        {
            self.remove_strong(&old_key);
        }
        let bytes = audio.len().saturating_mul(std::mem::size_of::<[f32; 2]>());
        if bytes > self.max_strong_bytes {
            return;
        }
        while self.strong_bytes.saturating_add(bytes) > self.max_strong_bytes {
            let Some((_, oldest_key)) = self.lru.pop_first() else {
                break;
            };
            if let Some(evicted) = self.strong.remove(&oldest_key) {
                self.strong_bytes = self.strong_bytes.saturating_sub(evicted.bytes);
                if self.strong_by_path.get(&oldest_key.path) == Some(&oldest_key) {
                    self.strong_by_path.remove(&oldest_key.path);
                }
            }
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        self.lru.insert(seq, key.clone());
        self.strong_by_path.insert(key.path.clone(), key.clone());
        self.strong.insert(
            key,
            StrongEntry {
                rate,
                audio,
                bytes,
                seq,
            },
        );
        self.strong_bytes = self.strong_bytes.saturating_add(bytes);
    }

    fn remove_strong(&mut self, key: &SampleCacheKey) {
        if let Some(evicted) = self.strong.remove(key) {
            self.lru.remove(&evicted.seq);
            self.strong_bytes = self.strong_bytes.saturating_sub(evicted.bytes);
            if self.strong_by_path.get(&key.path) == Some(key) {
                self.strong_by_path.remove(&key.path);
            }
        }
    }

    fn prune_dead_weak(&mut self) {
        self.weak.retain(|_, (_, weak)| weak.strong_count() > 0);
    }
}

static SAMPLE_CACHE: LazyLock<Mutex<SampleCache>> =
    LazyLock::new(|| Mutex::new(SampleCache::new(MAX_STRONG_CACHE_BYTES)));

#[cfg(test)]
static TEST_DECODE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn sample_cache_key(path: &Path) -> io::Result<SampleCacheKey> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&canonical)?;
    Ok(SampleCacheKey {
        path: canonical,
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

pub(crate) fn load_cached_audio(path: &Path) -> io::Result<(f64, Arc<Frames>)> {
    let key = sample_cache_key(path)?;
    {
        let mut cache = SAMPLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get(&key) {
            return Ok(hit);
        }
    }
    let (sr, l, r) = samples::load(&key.path)?;
    let audio: Arc<Frames> = l.into_iter().zip(r).map(|(a, b)| [a, b]).collect();
    #[cfg(test)]
    TEST_DECODE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut cache = SAMPLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    Ok(cache.insert(key, sr as f64, audio))
}

/// The file a zone names: as written when it exists, else inside the pack directory.
fn zone_path(spec: &SampleZoneSpec) -> PathBuf {
    let path = Path::new(&spec.path);
    if path.is_file() {
        path.into()
    } else {
        samples::resolve(path)
    }
}

struct Zone {
    spec: SampleZoneSpec,
    audio: Arc<Frames>,
    rate: f64,
    pan: [f32; 2],
    start: f64,
    end: f64,
    loops: Option<(f64, f64)>,
    gain: f32,
    fade: f64,
}
impl Zone {
    fn sample(&self, pos: f64, step: f64, looping: bool) -> [f32; 2] {
        let taps = self.loops.filter(|&(a, b)| looping && pos >= a && pos < b);
        let wrap = taps.map(|(a, b)| samples::LoopWrap::both(a, b));
        let audio = &*self.audio;
        let y = samples::resample(pos, step, audio.len(), taps, wrap, |i| audio[i]);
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
        voicing: u64,
        pos: f64,
        pitch: Ramp,
        step_pitch: f32,
        step: f64,
        tuning: f32,
        expression: Ramp,
        volume: Ramp,
        lane_level: Ramp,
        pan: f32,
        sustained: bool,
        level: f32,
        velocity: f32,
        velocity_gain: crate::state::Derived<Option<(f32, f32, f32)>>,
        age: u64,
    }
);
impl Zones {
    /// In `PolyLegato`, the voice an incoming note of `voicing` joins: the nearest-pitched voice
    /// still held from another voicing. Chord siblings share a voicing and never glide together.
    fn legato_source(&self, voicing: u64, pitch: f64) -> Option<usize> {
        (0..self.voices.len())
            .filter(|&i| {
                let v = &self.voices[i];
                held(v.stage) && !v.sustained && v.voicing != voicing
            })
            .min_by(|&a, &b| {
                let distance = |i: usize| (f64::from(self.voices[i].pitch.target) - pitch).abs();
                distance(a).total_cmp(&distance(b))
            })
    }

    /// The zone a slur from voice `i` to `pitch` joins, when the sounding zone does not
    /// cover the new key: one of the zones that do, chosen as for a new note.
    fn join_zone(&mut self, i: usize, pitch: f64, velocity: f32) -> Option<usize> {
        let key = pitch.round().clamp(0., 127.) as u8;
        let sounding = &self.zones[self.voices[i].zone as usize].spec;
        if (sounding.lokey..=sounding.hikey).contains(&key) {
            return None;
        }
        let vel = (velocity * 127.).round() as u8;
        // Counted and picked without collecting: this runs on the audio thread.
        let matching = (0..self.zones.len()).filter(|&z| {
            let s = &self.zones[z].spec;
            s.song_seconds.is_none()
                && (s.lokey..=s.hikey).contains(&key)
                && (s.lovel..=s.hivel).contains(&vel)
        });
        let n = matching.clone().count();
        if n == 0 {
            return None;
        }
        let pick = matching.clone().nth((self.next % n as u64) as usize);
        self.next = self.next.wrapping_add(1);
        pick
    }

    /// Joins voice `i` into zone `zone` without a new attack: the new zone starts as far
    /// into its recording as the sounding one has played (past its recorded attack) and
    /// fades in while the sounding voice fades out.
    #[allow(clippy::too_many_arguments)]
    fn join(
        &mut self,
        i: usize,
        zone: usize,
        slot: u16,
        tone: u64,
        voicing: u64,
        pitch: f64,
        velocity: f32,
        lanes: &[f32; 8],
    ) {
        let old = self.voices[i];
        let from = &self.zones[old.zone as usize];
        let played = if from.spec.reverse {
            from.end - 1. - old.pos
        } else {
            old.pos - from.start
        };
        let seconds = (played / from.rate).max(0.);
        self.voices[i].stage = 3;
        let z = &self.zones[zone];
        let mut offset = seconds * z.rate;
        match z.loops {
            Some((a, b)) if !z.spec.reverse && b > a && z.start + offset >= b => {
                offset = a - z.start + (z.start + offset - a).rem_euclid(b - a);
            }
            _ => {
                // Keep some of a recording that would otherwise already be over.
                let room = (z.end - z.start - 0.05 * z.rate).max(0.);
                offset = offset.min(room);
            }
        }
        let pos = if z.spec.reverse {
            (z.end - 1. - offset).max(z.start)
        } else {
            z.start + offset
        };
        let j = self
            .voices
            .iter()
            .enumerate()
            .position(|(k, v)| k != i && v.stage == 0)
            .unwrap_or_else(|| {
                self.voices
                    .iter()
                    .enumerate()
                    .filter(|&(k, _)| k != i)
                    .min_by_key(|(_, v)| v.age)
                    .map_or(i, |(k, _)| k)
            });
        let mut ramp = Ramp::default();
        ramp.set(pitch as f32, 0);
        self.voices[j] = Voice {
            stage: JOINING,
            zone: zone as u32,
            slot: slot.into(),
            tone,
            voicing,
            pos,
            pitch: ramp,
            step_pitch: f32::NAN,
            velocity: velocity.clamp(0., 1.),
            level: 0.,
            age: self.next,
            ..Default::default()
        };
        self.voices[j].apply_lanes(lanes);
    }
}

/// Stage of a voice that joined a slur into another zone: held, and fading in quickly
/// instead of through the attack.
const JOINING: u32 = 4;

/// Whether a voice stage is a held note.
fn held(stage: u32) -> bool {
    stage == 1 || stage == JOINING
}
impl Voice {
    /// Applies one per-note expression lane; see `consumed_expression_lanes("sampler.zones")`.
    fn set_lane(&mut self, lane: u16, value: f32, frames: u32) {
        let unit = |default| if value.is_finite() { value } else { default };
        match lane {
            0 => self.volume.set(unit(1.).max(0.), frames),
            1 => self.pan = unit(0.).clamp(-1., 1.),
            2 => self.expression.set(unit(1.), frames),
            3 => self.tuning = unit(0.),
            4 => self.lane_level.set(unit(1.).max(0.), frames),
            _ => {}
        }
    }
    fn apply_lanes(&mut self, lanes: &[f32; 8]) {
        for (lane, &value) in lanes.iter().enumerate().take(5) {
            self.set_lane(lane as u16, value, 0);
        }
    }
}
struct Zones {
    zones: Vec<Zone>,
    timeline: Vec<usize>,
    voices: Vec<Voice>,
    mode: VoiceMode,
    held: HeldNotes,
    sustain: bool,
    bend: f32,
    frame: u64,
    next: u64,
    /// Notes no zone answered; a diagnostic count, not voice state.
    unanswered: UnansweredNotes,
}
payload!(Zones, voices, held, sustain, bend, frame, next);
pub struct SampleZoneKernel(Engine<Zones>);
impl SampleZoneKernel {
    pub const DEVICE_ID: &'static str = "sampler.zones";
    /// Per-note volume, expression and level interpolate down to the sample.
    pub const RAMP_LANES: &'static [u16] = &[0, 2, 4];
    pub fn configure(&mut self, param: ParamIdx, value: f32) {
        self.0.configure(param, value);
    }
    /// Counts the notes this kernel was sent that no zone answered (shared handle).
    pub fn unanswered_notes(&self) -> UnansweredNotes {
        self.0.unit.unanswered.clone()
    }
    pub fn new(id: NodeId, rate: u32, zones: Vec<SampleZoneSpec>) -> io::Result<Self> {
        Self::with_pans(
            id,
            rate,
            zones.into_iter().map(|z| {
                let pan = z.pan;
                (z, pan)
            }),
        )
    }
    /// Pan is normalized from -1 (left) to 1 (right).
    pub fn with_pans(
        id: NodeId,
        rate: u32,
        specs: impl IntoIterator<Item = (SampleZoneSpec, f32)>,
    ) -> io::Result<Self> {
        Self::with_voice_mode(id, rate, specs, VoiceMode::Poly).map_err(|(_, err)| err)
    }

    pub(crate) fn with_voice_mode(
        id: NodeId,
        rate: u32,
        specs: impl IntoIterator<Item = (SampleZoneSpec, f32)>,
        mode: VoiceMode,
    ) -> Result<Self, (usize, io::Error)> {
        let mut zones = vec![];
        let mut timeline = vec![];
        let specs: Vec<(PathBuf, SampleZoneSpec, f32)> = specs
            .into_iter()
            .map(|(spec, pan)| (zone_path(&spec), spec, pan))
            .collect();
        let files: BTreeSet<&PathBuf> = specs.iter().map(|(path, ..)| path).collect();
        let files: Vec<PathBuf> = files.into_iter().cloned().collect();
        let audio = samples::map_files(&files, |path| load_cached_audio(path));
        let mut loaded: HashMap<_, _> = files.into_iter().zip(audio).collect();
        for (index, (path, spec, pan)) in specs.into_iter().enumerate() {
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
                return Err((index, fail()));
            }
            let (sr, mut audio): (f64, Arc<Frames>) = match &loaded[&path] {
                Ok((sr, audio)) => (*sr, Arc::clone(audio)),
                Err(_) => {
                    let failed = loaded.remove(&path).and_then(Result::err);
                    return Err((index, failed.expect("the load failed")));
                }
            };
            let len = audio.len() as f64;
            let mut start = spec.offset_s * sr;
            let mut end = spec.end_s.map_or(len, |x| x * sr);
            if !(0. ..len).contains(&start) || !end.is_finite() || end.round() > len || end <= start
            {
                return Err((index, fail()));
            }
            end = end.min(len);
            let mut loops = spec.loop_bounds_s.map(|(a, b)| (a * sr, b * sr));
            if let Some((a, b)) = loops {
                if !(start..end).contains(&a) || !b.is_finite() || b <= a || b.round() > end.round()
                {
                    return Err((index, fail()));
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
                voices: vec![Voice::default(); if is_mono(&mode) { 1 } else { 32 }],
                mode,
                held: HeldNotes::default(),
                sustain: false,
                bend: 0.,
                frame: 0,
                next: 0,
                unanswered: UnansweredNotes::default(),
            },
            crate::registry::catalogue_defaults(Self::DEVICE_ID),
        )))
    }
}
impl Unit for Zones {
    // 0x5a4f4e49: per-voice volume, level and pan lanes; voice voicing for PolyLegato.
    const MAGIC: u32 = 0x5a4f4e49;
    const SNAPSHOT_VERSION: u16 = 2;
    // `frame` is set from the transport on every block.
    const STATIC_SILENCE: bool = true;
    fn advance_silence(&mut self, audio: &AudioBlock<'_>) -> bool {
        if !self.timeline.is_empty() || self.voices.iter().any(|v| v.stage != 0) {
            return false;
        }
        self.frame = self.frame.wrapping_add(audio.frames as u64);
        true
    }
    fn reset(&mut self, _: u32) {
        self.voices.fill(Default::default());
        self.next = 0;
        self.held = HeldNotes::default();
        self.bend = 0.;
        self.sustain = false;
        self.frame = 0
    }
    fn event(&mut self, e: GestureKind, _frame: u64, rate: u32) {
        let incoming = e;
        let mono = is_mono(&self.mode);
        let e = if mono {
            let Some(e) = self.held.route(e, rate) else {
                return;
            };
            e
        } else {
            e
        };
        match e {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                ..
            }
            | GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi: pitch_midi,
                velocity,
                ..
            } => {
                let frames = match e {
                    GestureKind::NoteGlide { glide_frames, .. } => glide_frames,
                    _ => 0,
                };
                let lanes = self.held.expression().unwrap_or([f32::NAN; 8]);
                let voicing = match e {
                    GestureKind::NoteOn { voicing_id, .. }
                    | GestureKind::NoteGlide { voicing_id, .. } => voicing_id.0,
                    _ => 0,
                };
                if self.mode == VoiceMode::PolyLegato
                    && matches!(e, GestureKind::NoteOn { .. })
                    && let Some(i) = self.legato_source(voicing, pitch_midi)
                {
                    // The overlapping note continues the sounding voice without a new attack.
                    let v = &mut self.voices[i];
                    v.slot = voice_slot.into();
                    v.tone = tone_id.0;
                    v.voicing = voicing;
                    v.pitch.set(pitch_midi as f32, overlap_glide_frames(rate));
                    v.velocity = velocity.clamp(0., 1.);
                    v.apply_lanes(&lanes);
                    return;
                }
                let existing = self
                    .voices
                    .iter()
                    .position(|v| held(v.stage) && v.slot == u32::from(voice_slot));
                let preserve = matches!(e, GestureKind::NoteGlide { .. })
                    && (self.mode != VoiceMode::Mono
                        || matches!(incoming, GestureKind::NoteGlide { .. }));
                if let Some(i) = existing.filter(|_| preserve) {
                    // A slur (no glide time) to a key the sounding zone does not cover
                    // continues in the zone of the new key; a glide slides the sounding one.
                    if frames == 0
                        && let Some(zone) = self.join_zone(i, pitch_midi, velocity)
                    {
                        let slot = voice_slot;
                        self.join(
                            i, zone, slot, tone_id.0, voicing, pitch_midi, velocity, &lanes,
                        );
                        return;
                    }
                    let v = &mut self.voices[i];
                    v.pitch.set(pitch_midi as f32, frames);
                    v.velocity = velocity.clamp(0., 1.);
                    v.tone = tone_id.0;
                    v.voicing = voicing;
                    v.sustained = false;
                    v.apply_lanes(&lanes);
                    return;
                }
                let key = pitch_midi.round().clamp(0., 127.) as u8;
                let vel = (velocity * 127.).round() as u8;
                let matches = self.zones.iter().enumerate().filter(|(_, z)| {
                    z.spec.song_seconds.is_none()
                        && (z.spec.lokey..=z.spec.hikey).contains(&key)
                        && (z.spec.lovel..=z.spec.hivel).contains(&vel)
                });
                let n = matches.clone().count();
                if n == 0 {
                    self.unanswered.record(key);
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
                let start_pitch =
                    existing.map_or(pitch_midi as f32, |v| self.voices[v].pitch.value);
                let mut pitch = Ramp {
                    value: start_pitch,
                    ..Ramp::default()
                };
                pitch.set(pitch_midi as f32, frames);
                self.voices[i] = Voice {
                    stage: 1,
                    zone: idx as u32,
                    slot: voice_slot.into(),
                    tone: tone_id.0,
                    voicing,
                    pos: if z.spec.reverse {
                        (z.end - 1.).max(z.start)
                    } else {
                        z.start
                    },
                    pitch,
                    step_pitch: f32::NAN,
                    step: 0.,
                    sustained: false,
                    velocity: velocity.clamp(0., 1.),
                    velocity_gain: Default::default(),
                    level: 0.,
                    age: self.next,
                    ..Default::default()
                };
                self.voices[i].apply_lanes(&lanes);
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                for v in &mut self.voices {
                    if held(v.stage)
                        && v.slot == voice_slot as u32
                        && v.tone == tone_id.0
                        && !self.zones[v.zone as usize].spec.one_shot
                    {
                        v.sustained = self.sustain;
                        if !self.sustain {
                            v.stage = 2;
                        }
                    }
                }
            }
            GestureKind::ControlChange { cc: 64, value } => {
                self.sustain = value >= 0.5;
                if !self.sustain {
                    for v in self.voices.iter_mut().filter(|v| v.sustained) {
                        v.stage = 2;
                        v.sustained = false;
                    }
                }
            }
            GestureKind::ControlChange { cc: 120 | 123, .. } => {
                for v in self.voices.iter_mut().filter(|v| v.stage != 0) {
                    v.stage = if matches!(e, GestureKind::ControlChange { cc: 120, .. }) {
                        3
                    } else {
                        2
                    };
                    v.sustained = false;
                }
            }
            GestureKind::PitchBend { semitones } if semitones.is_finite() => self.bend = semitones,
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            }
            | GestureKind::VoiceExpressionRamp {
                voice_slot,
                param,
                target: value,
                ..
            } if value.is_finite() => {
                let frames = match e {
                    GestureKind::VoiceExpressionRamp {
                        duration_frames, ..
                    } => duration_frames,
                    _ => 0,
                };
                for v in self
                    .voices
                    .iter_mut()
                    .filter(|v| held(v.stage) && v.slot == u32::from(voice_slot))
                {
                    v.set_lane(param.0, value, frames);
                }
            }
            _ => {}
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        let mut out = [0.; 2];
        let attack = 1. / (p[sampler_zones::ATTACK_MS].clamp(0., 10000.) * rate / 1000.).max(1.);
        let tracking = p[sampler_zones::VELOCITY_TRACK].clamp(0., 2.);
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
                    let y = z.sample(pos, z.rate / rate as f64, false);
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
            let looping = matches!(v.stage, 1 | 2 | JOINING);
            if looping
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
                1 => (v.level + attack).min(1.),
                JOINING => {
                    let level = v.level + 1. / (0.006 * rate).max(1.);
                    if level >= 1. {
                        v.stage = 1;
                    }
                    level.min(1.)
                }
                2 => v.level - 1. / (p[sampler_zones::RELEASE_S].clamp(0., 20.) * rate).max(1.),
                _ => v.level - 1. / (0.006 * rate).max(1.),
            };
            if v.level <= 0. {
                v.stage = 0;
                continue;
            }
            let y = z.sample(v.pos, v.step, looping);
            let edge = if z.fade > 1. {
                let t = ((v.pos - z.start).min(z.end - 1. - v.pos) / z.fade).clamp(0., 1.);
                (0.5 - 0.5 * (std::f64::consts::PI * t).cos()) as f32
            } else {
                1.
            };
            let velocity_gain = match v.velocity_gain.0 {
                Some((velocity, track, gain)) if velocity == v.velocity && track == tracking => {
                    gain
                }
                _ => {
                    let gain = v.velocity.powf(tracking);
                    v.velocity_gain.0 = Some((v.velocity, tracking, gain));
                    gain
                }
            };
            let gain = edge
                * velocity_gain
                * v.expression.value
                * v.volume.value
                * v.lane_level.value
                * v.level;
            let pan = crate::expression_lanes::pan_gains(v.pan);
            for ch in 0..2 {
                out[ch] += gain * pan[ch] * y[ch]
            }
            let pitch = v.pitch.value + v.tuning + self.bend;
            if pitch != v.step_pitch {
                v.step_pitch = pitch;
                v.step = z.step(rate, f64::from(pitch));
            }
            v.pos += if z.spec.reverse { -v.step } else { v.step };
            v.pitch.advance();
            v.expression.advance();
            v.volume.advance();
            v.lane_level.advance();
        }
        let gain = db_gain(p[sampler_zones::GAIN_DB]);
        let pan = p[sampler_zones::PAN].clamp(-1., 1.);
        [
            out[0] * gain * (1. - pan).sqrt(),
            out[1] * gain * (1. + pan).sqrt(),
        ]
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
    fn process(
        &mut self,
        t: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        self.0.unit.frame = t.start_frame;
        self.0.process(t, events, audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn zone_spec(path: &Path) -> SampleZoneSpec {
        SampleZoneSpec {
            path: path.to_string_lossy().into_owned(),
            lokey: 0,
            hikey: 127,
            lovel: 0,
            hivel: 127,
            root_midi: 60.0,
            gain_db: 0.0,
            pan: 0.0,
            offset_s: 0.0,
            end_s: None,
            loop_bounds_s: None,
            one_shot: false,
            choke_group: None,
            reverse: false,
            stretch: 1.0,
            warp: WarpMode::None,
            song_seconds: None,
        }
    }

    #[test]
    fn sample_cache_reuses_arc_across_loads_and_invalidates_on_modify() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wav_path = tmp.path().join("tone.wav");

        let frames_v1_l = vec![0.25f32; 64];
        let frames_v1_r = vec![-0.25f32; 64];
        crate::write_wav_stereo(&wav_path, 48_000, &frames_v1_l, &frames_v1_r).unwrap();

        let before = TEST_DECODE_COUNT.load(Ordering::Relaxed);
        let k1 = SampleZoneKernel::new(NodeId(1), 48_000, vec![zone_spec(&wav_path)]).unwrap();
        let after_first = TEST_DECODE_COUNT.load(Ordering::Relaxed);
        assert_eq!(after_first, before + 1, "first load should decode once");

        let k2 = SampleZoneKernel::new(NodeId(2), 48_000, vec![zone_spec(&wav_path)]).unwrap();
        let after_second = TEST_DECODE_COUNT.load(Ordering::Relaxed);
        assert_eq!(
            after_second, after_first,
            "second load of unchanged sample must hit the global cache without re-decoding"
        );
        assert!(
            Arc::ptr_eq(&k1.0.unit.zones[0].audio, &k2.0.unit.zones[0].audio),
            "cached sample loads must share the exact same Arc<Frames> buffer"
        );

        // Even after dropping both live kernels, strong LRU should still satisfy a reload.
        let weak_ref = Arc::downgrade(&k1.0.unit.zones[0].audio);
        drop(k1);
        drop(k2);
        let k3 = SampleZoneKernel::new(NodeId(3), 48_000, vec![zone_spec(&wav_path)]).unwrap();
        assert_eq!(
            TEST_DECODE_COUNT.load(Ordering::Relaxed),
            after_first,
            "reload after drop should hit strong LRU cache"
        );
        let prev_arc = weak_ref
            .upgrade()
            .expect("buffer should remain cached in strong LRU");
        assert!(Arc::ptr_eq(&prev_arc, &k3.0.unit.zones[0].audio));

        // 1) Modifying file size & contents must invalidate the cache entry.
        let frames_v2_l = vec![0.5f32; 96];
        let frames_v2_r = vec![-0.5f32; 96];
        crate::write_wav_stereo(&wav_path, 48_000, &frames_v2_l, &frames_v2_r).unwrap();

        let k4 = SampleZoneKernel::new(NodeId(4), 48_000, vec![zone_spec(&wav_path)]).unwrap();
        let after_size_mod = TEST_DECODE_COUNT.load(Ordering::Relaxed);
        assert_eq!(
            after_size_mod,
            after_first + 1,
            "modifying file size must invalidate cache and re-decode"
        );
        assert!(
            !Arc::ptr_eq(&k3.0.unit.zones[0].audio, &k4.0.unit.zones[0].audio),
            "modified file must produce a new Arc buffer"
        );
        assert_eq!(k4.0.unit.zones[0].audio.len(), 96);
        assert!((k4.0.unit.zones[0].audio[0][0] - 0.5).abs() < 1e-3);

        // 2) Overwriting with identical file size but newer mtime must also invalidate cache.
        let frames_v3_l = vec![0.75f32; 96];
        let frames_v3_r = vec![-0.75f32; 96];
        let old_mtime = std::fs::metadata(&wav_path).unwrap().modified().unwrap();
        crate::write_wav_stereo(&wav_path, 48_000, &frames_v3_l, &frames_v3_r).unwrap();
        let new_mtime = old_mtime + Duration::from_secs(2);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&wav_path)
            .unwrap()
            .set_modified(new_mtime)
            .unwrap();

        let k5 = SampleZoneKernel::new(NodeId(5), 48_000, vec![zone_spec(&wav_path)]).unwrap();
        assert_eq!(
            TEST_DECODE_COUNT.load(Ordering::Relaxed),
            after_size_mod + 1,
            "updating mtime on same-size file must invalidate cache and re-decode"
        );
        assert!(!Arc::ptr_eq(
            &k4.0.unit.zones[0].audio,
            &k5.0.unit.zones[0].audio
        ));
        assert!((k5.0.unit.zones[0].audio[0][0] - 0.75).abs() < 1e-3);
    }

    #[test]
    fn sample_cache_lru_eviction_and_weak_pruning() {
        // Budget holds at most two 4-frame stereo buffers (4 * 8 = 32 bytes each -> 64 bytes cap).
        let mut cache = SampleCache::new(64);
        let mk_key = |name: &str| SampleCacheKey {
            path: PathBuf::from(name),
            len: 32,
            modified: None,
        };
        let mk_buf = |v: f32| -> Arc<Frames> { vec![[v, v]; 4].into() };

        let k1 = mk_key("/a.wav");
        let k2 = mk_key("/b.wav");
        let k3 = mk_key("/c.wav");

        let (_, a1) = cache.insert(k1.clone(), 48_000.0, mk_buf(1.0));
        let (_, _a2) = cache.insert(k2.clone(), 48_000.0, mk_buf(2.0));
        assert_eq!(cache.strong_bytes, 64);

        // Inserting k3 evicts k1 from strong LRU, keeping strong_bytes within cap.
        let (_, _a3) = cache.insert(k3.clone(), 48_000.0, mk_buf(3.0));
        assert!(cache.strong_bytes <= 64);
        assert!(!cache.strong.contains_key(&k1));

        // While caller still holds `a1`, k1 still upgrades via the weak map!
        let (_, upgraded) = cache.get(&k1).expect("live Arc must upgrade via weak map");
        assert!(Arc::ptr_eq(&a1, &upgraded));

        // Drop all strong refs to k2 and evict k2 from strong LRU, then prune dead weak entries.
        drop(_a2);
        let (_, _) = cache.insert(mk_key("/d.wav"), 48_000.0, mk_buf(4.0));
        let (_, _) = cache.insert(mk_key("/e.wav"), 48_000.0, mk_buf(5.0));
        assert!(!cache.strong.contains_key(&k2));
        cache.prune_dead_weak();
        assert!(
            !cache.weak.contains_key(&k2),
            "dead weak entries must be pruned cleanly"
        );
    }
}
