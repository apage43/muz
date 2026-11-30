//! Deterministic built-in singing voice: a glottal pulse through a cascade of
//! formant resonators, with filtered noise for consonants.

use muz_proto::{VocalNoteSegment, VocalSynthRequest};
use std::f64::consts::TAU;

/// Bumped whenever the rendered signal changes, so cached renders expire.
pub(crate) const VERSION: &str = "builtin-formant-2";
/// Length of the entrance bend and of the release fall.
const SCOOP_S: f64 = 0.09;
const FALL_S: f64 = 0.12;
const CONTROL: usize = 32;
const VOICED_RMS: f64 = 0.16;
const RELEASE_S: f64 = 0.05;
const PEAK_LIMIT: f64 = 0.97;
const F4: (f64, f64) = (3500.0, 250.0);

type Formants = [f64; 3];

const AA: Formants = [730.0, 1090.0, 2440.0];
const AE: Formants = [660.0, 1720.0, 2410.0];
const AH: Formants = [640.0, 1190.0, 2390.0];
const AO: Formants = [570.0, 840.0, 2410.0];
const EH: Formants = [530.0, 1840.0, 2480.0];
const ER: Formants = [490.0, 1350.0, 1690.0];
const IH: Formants = [390.0, 1990.0, 2550.0];
const IY: Formants = [270.0, 2290.0, 3010.0];
const UH: Formants = [440.0, 1020.0, 2240.0];
const UW: Formants = [300.0, 870.0, 2240.0];

/// Start and optional diphthong target of a vowel phone.
fn vowel(phone: &str) -> Option<(Formants, Option<Formants>)> {
    Some(match phone {
        "AA" | "A" => (AA, None),
        "AE" => (AE, None),
        "AH" | "AX" | "U" => (AH, None),
        "AO" => (AO, None),
        "EH" | "E" => (EH, None),
        "ER" => (ER, None),
        "IH" | "I" => (IH, None),
        "IY" => (IY, None),
        "UH" => (UH, None),
        "UW" => (UW, None),
        "AY" => (AA, Some(IY)),
        "EY" => (EH, Some(IY)),
        "OY" => (AO, Some(IY)),
        "AW" => (AA, Some(UW)),
        "OW" | "O" => (AO, Some(UW)),
        _ => return None,
    })
}

/// A band of noise: centre, bandwidth, output level.
#[derive(Clone, Copy, Debug)]
struct Noise {
    centre: f64,
    bandwidth: f64,
    level: f64,
}

const fn noise(centre: f64, bandwidth: f64, level: f64) -> Option<Noise> {
    Some(Noise {
        centre,
        bandwidth,
        level,
    })
}

/// One stretch of articulation with constant targets.
#[derive(Clone, Copy, Debug)]
struct Articulation {
    seconds: f64,
    formants: Option<Formants>,
    voicing: f64,
    /// Breath routed through the formant filters.
    aspiration: f64,
    noise: Option<Noise>,
}

const fn sonorant(seconds: f64, formants: Formants, voicing: f64) -> Articulation {
    Articulation {
        seconds,
        formants: Some(formants),
        voicing,
        aspiration: 0.0,
        noise: None,
    }
}

const fn obstruent(seconds: f64, voicing: f64, noise: Option<Noise>) -> Articulation {
    Articulation {
        seconds,
        formants: None,
        voicing,
        aspiration: 0.0,
        noise,
    }
}

/// Appends the articulations of one consonant phone; unknown phones are skipped.
fn consonant(phone: &str, out: &mut Vec<Articulation>) {
    // Closure then release burst.
    let mut stop = |voiced: bool, burst: Option<Noise>| {
        let voicing = if voiced { 0.18 } else { 0.0 };
        out.push(obstruent(0.045, voicing, None));
        out.push(obstruent(0.022, voicing, burst));
    };
    match phone {
        "P" => stop(false, noise(900.0, 1500.0, 0.09)),
        "B" => stop(true, noise(700.0, 1200.0, 0.06)),
        "T" => stop(false, noise(4500.0, 2500.0, 0.12)),
        "D" => stop(true, noise(3800.0, 2200.0, 0.07)),
        "K" | "C" | "Q" => stop(false, noise(2000.0, 900.0, 0.12)),
        "G" => stop(true, noise(1800.0, 900.0, 0.07)),
        "CH" => {
            stop(false, noise(3800.0, 2000.0, 0.1));
            out.push(obstruent(0.065, 0.0, noise(2800.0, 1600.0, 0.1)));
        }
        "JH" | "J" => {
            stop(true, noise(3300.0, 2000.0, 0.07));
            out.push(obstruent(0.055, 0.35, noise(2600.0, 1600.0, 0.06)));
        }
        "S" => out.push(obstruent(0.095, 0.0, noise(6500.0, 2500.0, 0.11))),
        "Z" => out.push(obstruent(0.08, 0.35, noise(6200.0, 2500.0, 0.07))),
        "SH" => out.push(obstruent(0.095, 0.0, noise(2800.0, 1500.0, 0.12))),
        "ZH" => out.push(obstruent(0.08, 0.35, noise(2600.0, 1500.0, 0.07))),
        "F" => out.push(obstruent(0.085, 0.0, noise(4500.0, 6000.0, 0.045))),
        "V" => out.push(obstruent(0.065, 0.4, noise(3500.0, 5000.0, 0.025))),
        "TH" => out.push(obstruent(0.08, 0.0, noise(6800.0, 5000.0, 0.03))),
        "DH" => out.push(obstruent(0.05, 0.4, noise(5500.0, 4500.0, 0.018))),
        "HH" | "H" => out.push(Articulation {
            seconds: 0.07,
            formants: None,
            voicing: 0.0,
            aspiration: 0.35,
            noise: None,
        }),
        "M" => out.push(sonorant(0.07, [250.0, 1000.0, 2200.0], 0.45)),
        "N" => out.push(sonorant(0.065, [250.0, 1500.0, 2500.0], 0.45)),
        "NG" => out.push(sonorant(0.07, [250.0, 2100.0, 2700.0], 0.4)),
        "L" => out.push(sonorant(0.06, [360.0, 1100.0, 2600.0], 0.6)),
        "R" => out.push(sonorant(0.06, [330.0, 1100.0, 1500.0], 0.65)),
        "W" => out.push(sonorant(0.055, [290.0, 650.0, 2200.0], 0.65)),
        "Y" => out.push(sonorant(0.055, [270.0, 2200.0, 3000.0], 0.65)),
        "KS" => {
            consonant("K", out);
            consonant("S", out);
        }
        "X" => consonant("KS", out),
        _ => {}
    }
}

struct Syllable {
    onset: Vec<Articulation>,
    /// Vowel formant targets sung in order over the nucleus.
    nucleus: Vec<Formants>,
    coda: Vec<Articulation>,
}

fn syllable(phones: &[String]) -> Syllable {
    let mut out = Syllable {
        onset: Vec::new(),
        nucleus: Vec::new(),
        coda: Vec::new(),
    };
    for phone in phones {
        let phone = phone
            .trim()
            .trim_end_matches(|c: char| c.is_ascii_digit())
            .to_ascii_uppercase();
        if let Some((start, end)) = vowel(&phone) {
            out.nucleus.push(start);
            out.nucleus.extend(end);
        } else if out.nucleus.is_empty() {
            consonant(&phone, &mut out.onset);
        } else {
            consonant(&phone, &mut out.coda);
        }
    }
    if out.nucleus.is_empty() {
        out.nucleus.push(AH);
    }
    out
}

/// Shrinks a consonant cluster to fit within `limit` seconds.
fn fit(cluster: &mut [Articulation], limit: f64) -> f64 {
    let total: f64 = cluster.iter().map(|a| a.seconds).sum();
    if total <= limit || total <= 0.0 {
        return total;
    }
    for part in cluster {
        part.seconds *= limit / total;
    }
    limit
}

/// Two-pole resonator with unity gain at DC (Klatt cascade section).
#[derive(Clone, Copy, Default)]
struct Resonator {
    a: f64,
    b: f64,
    c: f64,
    y1: f64,
    y2: f64,
}

impl Resonator {
    fn tune(&mut self, frequency: f64, bandwidth: f64, rate: f64) {
        let frequency = frequency.min(rate * 0.45);
        let radius = (-std::f64::consts::PI * bandwidth / rate).exp();
        self.c = -radius * radius;
        self.b = 2.0 * radius * (TAU * frequency / rate).cos();
        self.a = 1.0 - self.b - self.c;
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.a * x + self.b * self.y1 + self.c * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Constant-peak band-pass biquad for consonant noise.
#[derive(Clone, Copy, Default)]
struct BandPass {
    b0: f64,
    a1: f64,
    a2: f64,
    x: [f64; 2],
    y: [f64; 2],
    /// Restores unit-input loudness independently of bandwidth.
    makeup: f64,
}

impl BandPass {
    fn tune(&mut self, noise: Noise, rate: f64) {
        let centre = noise.centre.min(rate * 0.42);
        let bandwidth = noise.bandwidth.min(rate * 0.4);
        let w = TAU * centre / rate;
        let alpha = w.sin() * bandwidth / (2.0 * centre);
        let a0 = 1.0 + alpha;
        self.b0 = alpha / a0;
        self.a1 = -2.0 * w.cos() / a0;
        self.a2 = (1.0 - alpha) / a0;
        self.makeup = (rate * 0.5 / bandwidth).sqrt().min(8.0);
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * (x - self.x[1]) - self.a1 * self.y[0] - self.a2 * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y * self.makeup
    }
}

/// xorshift64* white noise in `[-1, 1)`.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let bits = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11;
        bits as f64 / (1_u64 << 52) as f64 - 1.0
    }
}

fn seed(digest: &str, note: usize) -> u64 {
    let hash = digest
        .bytes()
        .chain((note as u64).to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
        });
    hash.max(1)
}

/// Rosenberg glottal flow over one period.
fn glottal_flow(phase: f64) -> f64 {
    const OPEN: f64 = 0.4;
    const CLOSE: f64 = 0.16;
    if phase < OPEN {
        0.5 * (1.0 - (std::f64::consts::PI * phase / OPEN).cos())
    } else if phase < OPEN + CLOSE {
        (std::f64::consts::FRAC_PI_2 * (phase - OPEN) / CLOSE).cos()
    } else {
        0.0
    }
}

/// Vocal-tract length scaling inferred from the voice name.
fn tract_scale(voice_id: &str) -> f64 {
    let voice = voice_id.to_ascii_lowercase();
    let has = |word| voice.contains(word);
    if has("child") {
        1.3
    } else if has("soprano") {
        1.18
    } else if has("alto") || has("female") {
        1.12
    } else if has("bass") || has("baritone") {
        0.92
    } else {
        1.0
    }
}

fn smoothstep(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Sung pitch in semitones at `time`.
fn pitch_at(note: &VocalNoteSegment, time: f64) -> f64 {
    let since = (time - note.onset_s).max(0.0);
    let mut pitch = note.pitch_midi;
    if let Some(from) = note.glide_from_midi.filter(|p| p.is_finite())
        && note.glide_s > 0.0
    {
        pitch = from + (pitch - from) * smoothstep(since / note.glide_s);
    }
    let delay = f64::from(note.vibrato_delay_s).max(0.0);
    let elapsed = since - delay;
    let (rate, depth) = (
        f64::from(note.vibrato_rate_hz),
        f64::from(note.vibrato_depth_cents),
    );
    if elapsed > 0.0 && rate.is_finite() && depth.is_finite() {
        let fade = smoothstep(elapsed / 0.2);
        pitch += depth / 100.0 * fade * (TAU * rate * elapsed).sin();
    }
    // `scoop_cents` offsets the entrance and `fall_cents` bends the release.
    let ease = |x: f64| 0.5 - 0.5 * (std::f64::consts::PI * x.clamp(0.0, 1.0)).cos();
    let scoop = f64::from(note.scoop_cents);
    if scoop.is_finite() {
        pitch += scoop / 100.0 * (1.0 - ease(since / SCOOP_S));
    }
    let fall = f64::from(note.fall_cents);
    let length = FALL_S.min(note.release_s - note.onset_s);
    if fall.is_finite() && length > 0.0 {
        pitch += fall / 100.0 * ease((time - (note.release_s - length)) / length);
    }
    pitch.clamp(12.0, 108.0)
}

fn render_note(note: &VocalNoteSegment, rate: f64, scale: f64, rng: &mut Rng, mix: &mut [f64]) {
    let total_s = mix.len() as f64 / rate;
    let onset = note.onset_s.clamp(0.0, total_s);
    let release = note.release_s.clamp(onset, total_s);
    if release <= onset {
        return;
    }
    let length = release - onset;
    let mut parts = syllable(&note.phones);
    // A slur carries the vowel on without articulating again.
    if note.slur {
        parts.onset.clear();
    }
    let onset_len = fit(&mut parts.onset, (length * 0.45).min(0.25));
    // Leading consonants anticipate the beat where there is room.
    let start = (onset - onset_len).max(0.0);
    let vowel_start = start + onset_len;
    let coda_len = fit(&mut parts.coda, (release - vowel_start).max(0.0) * 0.45);
    let coda_start = release - coda_len;

    let mut timeline: Vec<(f64, Articulation)> = Vec::new();
    let mut at = start;
    for part in &parts.onset {
        at += part.seconds;
        timeline.push((at, *part));
    }
    let vowel_len = (coda_start - vowel_start).max(0.0);
    // A diphthong holds its first target and moves late in the note.
    let count = parts.nucleus.len();
    for (i, &formants) in parts.nucleus.iter().enumerate() {
        let end = if i + 1 == count {
            coda_start
        } else {
            vowel_start + vowel_len * 0.72 * (i + 1) as f64 / (count - 1) as f64
        };
        timeline.push((end, sonorant(0.0, formants, 1.0)));
    }
    let mut at = coda_start;
    for part in &parts.coda {
        at += part.seconds;
        timeline.push((at, *part));
    }

    let first = (start * rate).floor() as usize;
    let last = (((release + RELEASE_S) * rate).ceil() as usize).min(mix.len());
    if first >= last {
        return;
    }
    let mut voiced = vec![0.0; last - first];
    let mut hiss = vec![0.0; last - first];

    // Obstruents borrow the neighbouring vowel's tract shape.
    let initial = timeline.iter().find_map(|(_, a)| a.formants).unwrap_or(AH);
    let mut tract = initial;
    let mut target = initial;
    let mut resonators = [Resonator::default(); 4];
    let mut band = BandPass::default();
    let smoothing = |seconds: f64| 1.0 - (-1.0 / (seconds * rate)).exp();
    let (voice_k, noise_k) = (smoothing(0.008), smoothing(0.003));
    let tract_k = 1.0 - (-(CONTROL as f64) / (0.016 * rate)).exp();
    let (mut voicing, mut aspiration, mut level) = (0.0, 0.0, 0.0);
    let mut phase = 0.0;
    let mut previous_flow = 0.0;
    let mut f0 = 0.0;
    let mut segment = 0;
    let (mut vowel_energy, mut vowel_samples) = (0.0, 0_u64);

    for i in 0..voiced.len() {
        let time = (first + i) as f64 / rate;
        while segment + 1 < timeline.len() && time >= timeline[segment].0 {
            segment += 1;
        }
        let part = timeline[segment].1;
        let released = time >= release;
        if i % CONTROL == 0 {
            f0 = 440.0 * 2f64.powf((pitch_at(note, time) - 69.0) / 12.0);
            if let Some(formants) = part.formants {
                target = formants;
            } else if let Some(next) = timeline[segment..].iter().find_map(|(_, a)| a.formants) {
                target = next;
            }
            for (now, goal) in tract.iter_mut().zip(target) {
                *now += (goal - *now) * tract_k;
            }
            for (n, resonator) in resonators.iter_mut().enumerate() {
                let (frequency, bandwidth) = match n {
                    3 => F4,
                    _ => (tract[n], 60.0 + 0.04 * tract[n] + 15.0 * n as f64),
                };
                resonator.tune(frequency * scale, bandwidth * scale, rate);
            }
            if let Some(noise) = part.noise.filter(|_| !released) {
                band.tune(noise, rate);
            }
        }
        let gate = if released { 0.0 } else { 1.0 };
        voicing += (part.voicing * gate - voicing) * voice_k;
        aspiration += (part.aspiration * gate - aspiration) * voice_k;
        level += (part.noise.map_or(0.0, |n| n.level) * gate - level) * noise_k;

        phase = (phase + f0 / rate).fract();
        let flow = glottal_flow(phase);
        // Flow derivative (lip radiation), independent of pitch and rate.
        let pulse = (flow - previous_flow) * rate / f0 * 0.2;
        previous_flow = flow;
        let breath = rng.next();
        let excitation = voicing * (pulse + breath * flow * 0.025) + aspiration * breath * 0.18;
        let sample = resonators.iter_mut().fold(excitation, |x, r| r.run(x));
        // Fade the filter ring-out so notes end without a step.
        let tail = if released {
            (1.0 - (time - release) / RELEASE_S).clamp(0.0, 1.0)
        } else {
            1.0
        };
        voiced[i] = sample * tail;
        hiss[i] = band.run(rng.next()) * level * tail;
        if time >= vowel_start && time < coda_start {
            vowel_energy += voiced[i] * voiced[i];
            vowel_samples += 1;
        }
    }

    // Equal vowel loudness across pitches and vowels, then scaled by velocity.
    let rms = (vowel_energy / vowel_samples.max(1) as f64).sqrt();
    let gain = if rms > 1e-9 { VOICED_RMS / rms } else { 1.0 };
    let velocity = f64::from(note.velocity).clamp(0.0, 1.0);
    let dynamic = 0.25 + 0.75 * velocity;
    for ((out, v), n) in mix[first..last].iter_mut().zip(voiced).zip(hiss) {
        *out += (v * gain + n) * dynamic;
    }
}

/// Renders exactly `total_frames` mono samples. The request must already be
/// validated.
pub(crate) fn render(request: &VocalSynthRequest) -> Vec<f32> {
    let rate = f64::from(request.sample_rate);
    let mut mix = vec![0.0_f64; request.total_frames as usize];
    let scale = tract_scale(&request.voice_id);
    for (index, note) in request.notes.iter().enumerate() {
        let state = seed(&request.request_digest, index) ^ request.seed.unwrap_or(0);
        let mut rng = Rng(state.max(1));
        render_note(note, rate, scale, &mut rng, &mut mix);
    }
    let peak = mix.iter().fold(0.0_f64, |p, s| p.max(s.abs()));
    let limit = if peak > PEAK_LIMIT {
        PEAK_LIMIT / peak
    } else {
        1.0
    };
    mix.into_iter().map(|s| (s * limit) as f32).collect()
}
