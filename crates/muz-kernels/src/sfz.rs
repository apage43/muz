use crate::mono::{HeldNotes, expression_events, is_mono, overlap_glide_frames};
use crate::{
    UnansweredNotes,
    engine::{Engine, Unit},
    fx::FilterState,
    notes_report::KeyCoverage,
    samples::{self, Stereo},
    sfz_parse::{self, Opcodes, Program, SfzParseErrorKind},
};
use dsp::{RegionDsp, VoiceDsp};
use muz_types::devices::param::{sampler_clean_strat, sampler_dir, sampler_sfz};
use muz_types::*;
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::Path,
    sync::Arc,
};

/// Decodes each sample once. `paths` pairs a sample with the first region that uses it, so a
/// sample that cannot be read is an [`sfz_parse::SfzSampleError`] naming both.
fn decode_samples(
    paths: &[(&std::path::PathBuf, &sfz_parse::SourceLine)],
    rate: u32,
) -> io::Result<Vec<(Stereo, samples::SampleMetadata)>> {
    let decode = |&(path, origin): &(&std::path::PathBuf, &sfz_parse::SourceLine)| {
        if path.as_os_str().is_empty() {
            return Ok(((rate, Vec::new(), Vec::new()), Default::default()));
        }
        let path = sfz_parse::case_path(path);
        let data = samples::decode(&path).map_err(|e| {
            io::Error::new(
                e.kind(),
                sfz_parse::SfzSampleError {
                    sample: path.clone(),
                    region_file: origin.path.clone(),
                    region_line: origin.line,
                    kind: e.kind(),
                },
            )
        })?;
        Ok((data.stereo, data.meta))
    };
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(12)
        .min(paths.len());
    if workers < 2 {
        return paths.iter().map(&decode).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut output = Vec::new();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(path) = paths.get(i) else { break };
            output.push((i, decode(path)));
        }
        output
    };
    let mut output = std::thread::scope(|scope| {
        let jobs: Vec<_> = (1..workers)
            .map_while(|_| std::thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        let mut output = work();
        for job in jobs {
            output.extend(job.join().unwrap());
        }
        output
    });
    output.sort_unstable_by_key(|(i, _)| *i);
    output.into_iter().map(|(_, v)| v).collect()
}

#[derive(PartialEq, Clone, Copy)]
enum Trigger {
    Attack,
    First,
    Legato,
    Release,
    ReleaseKey,
}
#[derive(PartialEq)]
enum Loop {
    None,
    Once,
    Sustain,
    Continuous,
}
#[derive(PartialEq)]
enum Off {
    Immediate,
    Normal,
    Fast,
    Time,
}
#[derive(Default)]
struct Gates(Vec<(usize, f32, f32)>);
impl Gates {
    /// Errors name the offending `opcode=value`.
    fn compile(op: &Opcodes, prefix: &str) -> Result<Self, String> {
        let mut gates = BTreeMap::new();
        for (opcode, v) in op {
            let bad = || format!("{opcode}={v}");
            let Some(k) = opcode.strip_prefix(prefix) else {
                continue;
            };
            let (suffix, low) = if let Some(n) = k.strip_prefix("locc") {
                (n, true)
            } else if let Some(n) = k.strip_prefix("hicc") {
                (n, false)
            } else {
                continue;
            };
            let n: usize = suffix.parse().map_err(|_| bad())?;
            if n >= 128 {
                return Err(bad());
            }
            let entry = gates.entry(n).or_insert((0., 1.));
            let v = number(v).map_err(|_| bad())? / 127.;
            if low { entry.0 = v } else { entry.1 = v }
        }
        if let Some((n, _)) = gates
            .iter()
            .find(|&(_, &(lo, hi))| lo < 0. || hi > 1. || lo > hi)
        {
            let get = |k: String| op.get(&k).map_or(String::new(), |v| format!("{k}={v}"));
            let (lo, hi) = (
                get(format!("{prefix}locc{n}")),
                get(format!("{prefix}hicc{n}")),
            );
            return Err(format!("{lo} {hi}").trim().to_string());
        }
        Ok(Self(
            gates.into_iter().map(|(n, (lo, hi))| (n, lo, hi)).collect(),
        ))
    }
    fn matches(&self, cc: &[f32; 128]) -> bool {
        self.0.iter().all(|&(i, a, b)| (a..=b).contains(&cc[i]))
    }
}
struct Region {
    sample: usize,
    root: f64,
    track: f64,
    transpose: f64,
    offset: dsp::Param,
    end: usize,
    loops: (usize, usize),
    mode: Loop,
    trigger: Trigger,
    velocity: (u8, u8),
    random: (f32, f32),
    scope: usize,
    sequence: (u32, u32),
    group: u32,
    off_by: u32,
    off: Off,
    off_time: f64,
    polyphony: usize,
    note_polyphony: usize,
    sustain_cc: usize,
    delay: dsp::Param,
    delay_random: f64,
    amp_random: f32,
    pitch_random: f64,
    offset_random: f64,
    switch: Option<u8>,
    previous: Option<u8>,
    up: Option<u8>,
    down: Option<u8>,
    gates: Gates,
    on: Gates,
    rt_decay: f32,
    bend: [f64; 2],
    dsp: Arc<RegionDsp>,
}
state!(
    struct SampleVoice {
        active: bool,
        released: bool,
        delay: u64,
        pitch_random: f64,
        slot: u32,
        tone: u64,
        key: u8,
        velocity: u8,
        onset: u64,
        region: u32,
        cursor: f64,
        cached_pitch: Option<f64>,
        step: f64,
        pitch: f64,
        target: f64,
        glide: u32,
        gain: f32,
        expression: f32,
        volume: f32,
        level: f32,
        lane_pan: f32,
        pan: [f32; 2],
        tuning: f64,
        looped: bool,
        fade: f32,
        fade_step: f32,
    }
);
// The studio voicing a `sampler.clean_strat` applies to each sample voice.
state!(
    struct StudioVoice {
        stage: u32,
        env: f32,
        release_level: f32,
        lfo: f32,
        filter: [FilterState; 2],
    }
);
/// Which device's parameters the engine reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `gain_db` only (`sampler.dir`, and programs built directly).
    #[default]
    GainOnly,
    /// `sampler.sfz`: `gain_db` and `pan` act on the output; `release_s` and `attack_ms` were
    /// applied to the regions when the program loaded.
    Sfz,
    /// `sampler.clean_strat` with an asset: the program replaces the studio oscillator and the
    /// rest of the studio voicing (envelope, filter, drive, vibrato, gain) shapes each voice.
    CleanStrat,
}
const _: () = assert!(
    sampler_sfz::GAIN_DB == sampler_dir::GAIN_DB
        && sampler_sfz::GAIN_DB == sampler_clean_strat::GAIN_DB,
    "every SFZ layout reads `gain_db` from one slot"
);
/// The studio voicing parameters, read once per frame.
#[derive(Clone, Copy)]
struct Voicing {
    attack: f32,
    decay: f32,
    sustain: f32,
    release: f32,
    g: f32,
    k: f32,
    mode: u32,
    drive: f32,
    vibrato_step: f32,
    vibrato_depth: f32,
}
impl Voicing {
    fn new(p: &[f32], rate: f32) -> Self {
        use muz_types::devices::param::sampler_clean_strat::*;
        let cutoff = p[CUTOFF_HZ];
        Self {
            attack: 1. / (p[ATTACK_S] * rate).max(1.),
            decay: (p[DECAY_S] * rate).max(1.),
            sustain: p[SUSTAIN].clamp(0., 1.),
            release: (p[RELEASE_S] * rate).max(1.),
            // The studio synth's state-variable filter.
            g: (std::f32::consts::PI * (cutoff / rate).clamp(0.00001, 0.48)).tan(),
            k: p[RESONANCE].clamp(0.1, 30.).recip(),
            mode: p[FILTER_MODE].round() as u32,
            drive: p[DRIVE],
            vibrato_step: p[VIBRATO_HZ].clamp(0., 30.) / rate,
            vibrato_depth: p[VIBRATO_SEMITONES],
        }
    }
}
impl StudioVoice {
    fn start() -> Self {
        Self {
            stage: 1,
            ..Default::default()
        }
    }
    /// Advances the studio envelope (the synth's linear ADSR); false once its release ends.
    fn envelope(&mut self, s: &Voicing, released: bool) -> bool {
        if released && (1..=3).contains(&self.stage) {
            self.release_level = self.env;
            self.stage = 4;
        }
        match self.stage {
            1 => {
                self.env += s.attack;
                if self.env >= 1. {
                    self.env = 1.;
                    self.stage = 2;
                }
            }
            2 => {
                self.env -= (1. - s.sustain) / s.decay;
                if self.env <= s.sustain {
                    self.env = s.sustain;
                    self.stage = 3;
                }
            }
            3 => self.env = s.sustain,
            4 => {
                self.env -= self.release_level / s.release;
                if self.env <= 0. {
                    self.env = 0.;
                    self.stage = 0;
                }
            }
            _ => {}
        }
        self.stage != 0
    }
    /// Vibrato offset in semitones for this frame.
    fn vibrato(&mut self, s: &Voicing) -> f64 {
        if s.vibrato_depth == 0. {
            return 0.;
        }
        let offset = s.vibrato_depth * (std::f32::consts::TAU * self.lfo).sin();
        self.lfo = (self.lfo + s.vibrato_step).fract();
        offset.into()
    }
    /// Filter, drive and envelope, in the studio synth's order.
    fn shape(&mut self, s: &Voicing, y: [f32; 2]) -> [f32; 2] {
        std::array::from_fn(|ch| {
            let filtered = self.filter[ch].with_coefficients(y[ch], s.g, s.k, s.mode);
            (filtered * s.drive).tanh() * self.env
        })
    }
}
state!(
    struct Sequence {
        event: u64,
        count: u64,
    }
);
state!(
    struct Held {
        active: bool,
        sustained: bool,
        slot: u32,
        tone: u64,
        voicing: u64,
        pitch: f64,
        key: u8,
        velocity: f32,
        started: u64,
    }
);
pub struct Sfz {
    regions: Vec<Region>,
    samples: Vec<Stereo>,
    keys: [Vec<u32>; 128],
    cc_regions: [Vec<u32>; 128],
    voices: Vec<SampleVoice>,
    active_slots: Vec<usize>,
    voices_changed: bool,
    dsp: Vec<VoiceDsp>,
    held: Vec<Held>,
    mode: VoiceMode,
    mono_notes: HeldNotes,
    rr: Vec<Sequence>,
    clock: u64,
    frame: u64,
    cc: [f32; 128],
    defaults: [f32; 128],
    generation: u64,
    bend: f32,
    switch: Option<u8>,
    default_switch: Option<u8>,
    musical_previous: Option<u8>,
    previous: Option<u8>,
    switch_keys: [bool; 128],
    down: [u32; 128],
    musical_keys: u32,
    legacy: bool,
    labels: BTreeMap<u8, String>,
    switch_labels: BTreeMap<u8, String>,
    lanes: Vec<u16>,
    layout: Layout,
    /// One per sample voice for `Layout::CleanStrat`, else empty.
    studio: Vec<StudioVoice>,
    /// Notes no region answered; a diagnostic count, not voice state.
    unanswered: UnansweredNotes,
}
payload!(
    Sfz,
    voices,
    studio,
    dsp,
    held,
    mono_notes,
    rr,
    clock,
    frame,
    cc,
    generation,
    bend,
    switch,
    musical_previous,
    previous,
    down,
    musical_keys
);
pub type SfzKernel = Engine<Sfz>;
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn mix64(mut n: u64) -> u64 {
    n = n.wrapping_add(0x9e37_79b9_7f4a_7c15);
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    n ^ (n >> 31)
}
fn number(s: &str) -> io::Result<f32> {
    s.parse::<f32>()
        .ok()
        .filter(|x| x.is_finite())
        .ok_or_else(invalid)
}
impl SfzKernel {
    pub fn load(id: NodeId, rate: u32, path: &Path) -> io::Result<Self> {
        Self::from_path(id, rate, path)
    }
    pub fn from_path(id: NodeId, rate: u32, path: &Path) -> io::Result<Self> {
        Self::from_path_with_options(id, rate, path, None)
    }
    pub fn from_path_with_options(
        id: NodeId,
        rate: u32,
        path: &Path,
        opts: Option<&SfzProgramOptions>,
    ) -> io::Result<Self> {
        Self::from_path_with_voice_mode(id, rate, path, opts, VoiceMode::Poly)
    }

    pub(crate) fn from_path_with_voice_mode(
        id: NodeId,
        rate: u32,
        path: &Path,
        opts: Option<&SfzProgramOptions>,
        mode: VoiceMode,
    ) -> io::Result<Self> {
        Self::from_path_with_overrides(id, rate, path, opts, mode, &[])
    }

    /// Loads a program and then forces each `(opcode, value)` onto every
    /// region, overriding whatever the program set at any level.
    pub(crate) fn from_path_with_overrides(
        id: NodeId,
        rate: u32,
        path: &Path,
        opts: Option<&SfzProgramOptions>,
        mode: VoiceMode,
        overrides: &[(String, String)],
    ) -> io::Result<Self> {
        let defaults = Default::default();
        let opts = opts.unwrap_or(&defaults);
        let mut program = if path.is_dir() {
            sfz_parse::directory(path)?
        } else {
            sfz_parse::parse(
                Some(path),
                "",
                path.parent().unwrap_or(Path::new(".")),
                opts,
            )?
        };
        for region in &mut program.regions {
            for (opcode, value) in overrides {
                region.ops.insert(opcode.clone(), value.clone());
            }
        }
        Self::prepare(id, rate, program, opts, path.is_dir(), mode)
    }
    pub fn from_text(id: NodeId, rate: u32, text: &str, base: &Path) -> io::Result<Self> {
        let opts = Default::default();
        Self::prepare(
            id,
            rate,
            sfz_parse::parse(None, text, base, &opts)?,
            &opts,
            true,
            VoiceMode::Poly,
        )
    }
    pub fn from_text_with_options(
        id: NodeId,
        rate: u32,
        text: &str,
        base: &Path,
        opts: &SfzProgramOptions,
    ) -> io::Result<Self> {
        Self::prepare(
            id,
            rate,
            sfz_parse::parse(None, text, base, opts)?,
            opts,
            false,
            VoiceMode::Poly,
        )
    }
    /// Reads the parameters of `layout`'s device, `defaults` in its `ParamIdx` order.
    pub(crate) fn with_layout(mut self, layout: Layout, defaults: Vec<f32>) -> Self {
        self.unit.layout = layout;
        self.unit.studio = match layout {
            Layout::CleanStrat => vec![StudioVoice::default(); self.unit.voices.len()],
            _ => Vec::new(),
        };
        self.with_defaults(defaults)
    }
    /// Counts the notes this kernel was sent that no region answered (shared handle).
    pub fn unanswered_notes(&self) -> UnansweredNotes {
        self.unit.unanswered.clone()
    }
    pub fn controller_label(&self, cc: u8) -> Option<&str> {
        self.unit.labels.get(&cc).map(String::as_str)
    }
    /// Keys that select articulations: every region `sw_last` inside its `sw_lokey..sw_hikey`
    /// range, ascending, with the `sw_label` the program gives it. A `Keyswitch` gesture for any
    /// other key leaves no region selectable until a declared key is pressed.
    pub fn keyswitches(&self) -> Vec<(u8, Option<&str>)> {
        (0..128u8)
            .filter(|&k| self.unit.switch_keys[k as usize])
            .map(|k| (k, self.unit.switch_labels.get(&k).map(String::as_str)))
            .collect()
    }
    /// The articulation key active before any keyswitch (`sw_default`).
    pub fn default_keyswitch(&self) -> Option<u8> {
        self.unit.default_switch
    }
    /// Per-note expression lanes (`EXPRESSION_LANES` indices) this program responds to,
    /// ascending: volume, pan, expression, tuning and level always; brightness only when a
    /// region routes controller 74, pressure only when one routes controller 129.
    pub fn consumed_expression_lanes(&self) -> &[u16] {
        &self.unit.lanes
    }
    /// `consumed_expression_lanes` for the program at `path` (a file or a sample directory),
    /// from its source text alone: no sample is decoded.
    pub fn program_expression_lanes(
        path: &Path,
        opts: Option<&SfzProgramOptions>,
    ) -> io::Result<Vec<u16>> {
        let defaults = Default::default();
        let program = if path.is_dir() {
            sfz_parse::directory(path)?
        } else {
            let root = path.parent().unwrap_or(Path::new("."));
            sfz_parse::parse(Some(path), "", root, opts.unwrap_or(&defaults))?
        };
        Ok(Self::program_lanes(&program))
    }
    pub(crate) fn program_coverage(program: &Program) -> KeyCoverage {
        crate::notes_report::sfz_program_coverage(program)
    }
    pub(crate) fn program_lanes(program: &Program) -> Vec<u16> {
        crate::expression_lanes::sfz_program_lanes(
            program
                .regions
                .iter()
                .flat_map(|r| r.ops.keys().map(String::as_str)),
        )
    }
    fn prepare(
        id: NodeId,
        rate: u32,
        program: Program,
        opts: &SfzProgramOptions,
        legacy: bool,
        mode: VoiceMode,
    ) -> io::Result<Self> {
        if rate < 3 {
            return Err(invalid());
        }
        if program.regions.is_empty() {
            let source = sfz_parse::SourceLine {
                path: program.source.clone(),
                ..Default::default()
            };
            return Err(source.error(SfzParseErrorKind::NoRegions, ""));
        }
        let lanes = Self::program_lanes(&program);
        // Preserve first-use sample indices regardless of decoder completion order.
        let mut paths = HashMap::new();
        let mut unique = Vec::new();
        for r in &program.regions {
            paths.entry(r.path.clone()).or_insert_with(|| {
                unique.push((&r.path, &r.origin));
                unique.len() - 1
            });
        }
        let loaded = decode_samples(&unique, rate)?;
        let (samples, metadata): (Vec<_>, Vec<_>) = loaded.into_iter().unzip();
        let mut regions = vec![];
        let mut scopes = HashMap::new();
        let mut configs = BTreeMap::<Opcodes, Arc<RegionDsp>>::new();
        let mut keys: [Vec<u32>; 128] = std::array::from_fn(|_| vec![]);
        let mut cc_regions: [Vec<u32>; 128] = std::array::from_fn(|_| vec![]);
        let mut switch_keys = [false; 128];
        let mut switch_labels = BTreeMap::new();
        let mut default_switch = None;
        for source in program.regions {
            let op = source.ops;
            let path = source.path;
            let origin = source.origin;
            // Opcode value errors name the region header and the offending `opcode=value`.
            let located = |text: String| origin.error(SfzParseErrorKind::BadValue, text);
            let bad = |k: &str| located(format!("{k}={}", op.get(k).map_or("", String::as_str)));
            let sample = paths[&path];
            let meta = metadata[sample];
            let len = samples[sample].1.len();
            let get = |k: &str, d: &'static str| op.get(k).map_or(d, String::as_str);
            let num = |k: &str, d: f32| op.get(k).map_or(Ok(d), |s| number(s).map_err(|_| bad(k)));
            let int = |k: &str, d: u32| op.get(k).map_or(Ok(d), |s| s.parse().map_err(|_| bad(k)));
            let key = |k: &str| {
                op.get(k)
                    .filter(|v| v.as_str() != "-1")
                    .map(|s| sfz_parse::key(s).ok_or_else(|| bad(k)))
                    .transpose()
            };
            let fixed = key("key")?;
            let low = fixed.or(key("lokey")?).unwrap_or(0);
            let high = fixed.or(key("hikey")?).unwrap_or(127);
            let root = if matches!(get("pitch_keycenter", ""), "sample" | "-1") {
                meta.root.unwrap_or(60)
            } else {
                key("pitch_keycenter")?.or(fixed).unwrap_or(60)
            };
            if high < low {
                return Err(located(format!("lokey={low} hikey={high}")));
            }
            let index = regions.len() as u32;
            let on = Gates::compile(&op, "on_").map_err(located)?;
            if on.0.is_empty() {
                for k in low..=high {
                    if get("key", "") == "-1" || get("hikey", "") == "-1" {
                        break;
                    }
                    keys[k as usize].push(index)
                }
            } else {
                for &(cc, _, _) in &on.0 {
                    cc_regions[cc].push(index)
                }
            }
            if let Some(k) = key("sw_last")?
                && (key("sw_lokey")?.unwrap_or(0)..=key("sw_hikey")?.unwrap_or(127)).contains(&k)
            {
                switch_keys[k as usize] = true;
                if let Some(label) = op.get("sw_label") {
                    switch_labels.entry(k).or_insert_with(|| label.clone());
                }
            }
            default_switch = key("sw_default")?.or(default_switch);
            let end = if get("end", "") == "-1" {
                0
            } else {
                len.min((int("end", u32::MAX)? as usize).saturating_add(1))
            };
            let offset = int("offset", 0)? as usize;
            let (a, b) = meta.loops.unwrap_or((0, end.saturating_sub(1)));
            let loops = (
                (int("loop_start", a as u32)? as usize).max(offset),
                (int("loop_end", b as u32)? as usize)
                    .saturating_add(1)
                    .min(end),
            );
            let mode = match get(
                "loop_mode",
                if meta.loops.is_some() {
                    "loop_continuous"
                } else {
                    "no_loop"
                },
            ) {
                "loop_continuous" => Loop::Continuous,
                "loop_sustain" => Loop::Sustain,
                "one_shot" => Loop::Once,
                "no_loop" => Loop::None,
                _ => return Err(bad("loop_mode")),
            };
            let trigger = match get("trigger", "attack") {
                "attack" => Trigger::Attack,
                "first" => Trigger::First,
                "legato" => Trigger::Legato,
                "release" => Trigger::Release,
                "release_key" => Trigger::ReleaseKey,
                _ => return Err(bad("trigger")),
            };
            let off = match get("off_mode", "fast") {
                "fast"
                    if legacy && !op.contains_key("off_time") && !op.contains_key("off_mode") =>
                {
                    Off::Immediate
                }
                "fast" => Off::Fast,
                "normal" => Off::Normal,
                "time" => Off::Time,
                _ => return Err(bad("off_mode")),
            };
            // Sample selection does not affect the compiled per-voice signal chain.
            let config: Opcodes = op
                .iter()
                .filter(|(k, _)| {
                    [
                        "ampeg",
                        "fileg",
                        "pitcheg",
                        "fil",
                        "cutoff",
                        "resonance",
                        "eq",
                        "eg",
                        "lfo",
                        "var",
                        "xf",
                        "amp",
                        "volume",
                        "gain",
                        "pan",
                        "width",
                        "position",
                        "pitch",
                        "tune_",
                        "global_",
                        "master_",
                        "group_",
                    ]
                    .iter()
                    .any(|p| k.starts_with(p))
                        && !matches!(k.as_str(), "pitch_keycenter" | "pitch_keytrack")
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let dsp = if let Some(dsp) = configs.get(&config) {
                dsp.clone()
            } else {
                let dsp = Arc::new(
                    RegionDsp::compile_with_curves(&config, &program.curves).map_err(located)?,
                );
                configs.insert(config, dsp.clone());
                dsp
            };
            let length = int("seq_length", 1)?;
            let position = int("seq_position", 1)?;
            if length == 0 {
                return Err(bad("seq_length"));
            }
            if position == 0 {
                return Err(bad("seq_position"));
            }
            let next = scopes.len();
            let scope = *scopes.entry((source.group_id, length)).or_insert(next);
            regions.push(Region {
                sample,
                scope,
                root: root.into(),
                track: num("pitch_keytrack", 100.)? as f64 / 100.,
                transpose: num("transpose", 0.)? as f64 + num("tune", 0.)? as f64 / 100.,
                offset: dsp::Param::compile(&op, "offset", 0., &program.curves).map_err(located)?,
                polyphony: int("polyphony", u32::MAX)?.max(1) as usize,
                note_polyphony: int("note_polyphony", u32::MAX)?.max(1) as usize,
                sustain_cc: usize::try_from(int("sustain_cc", 64)?)
                    .ok()
                    .filter(|&cc| cc < 128)
                    .ok_or_else(|| bad("sustain_cc"))?,
                end,
                loops,
                mode,
                trigger,
                velocity: (
                    int("lovel", 0)?.min(127) as u8,
                    int("hivel", 127)?.min(127) as u8,
                ),
                random: (num("lorand", 0.)?, num("hirand", 1.)?),
                sequence: (length, position),
                group: int("group", 0)?,
                off_by: int("off_by", 0)?,
                off,
                off_time: num("off_time", 0.006)?.max(0.) as f64,
                delay: dsp::Param::compile(&op, "delay", 0., &program.curves).map_err(located)?,
                delay_random: num("delay_random", 0.)? as f64,
                amp_random: num("amp_random", 0.)?,
                pitch_random: num("pitch_random", 0.)? as f64,
                offset_random: num("offset_random", 0.)? as f64,
                switch: key("sw_last")?,
                previous: key("sw_previous")?,
                up: key("sw_up")?,
                down: key("sw_down")?,
                gates: Gates::compile(&op, "").map_err(located)?,
                on,
                rt_decay: num("rt_decay", 0.)?,
                bend: [
                    -num("bend_down", -200.)? as f64 / 200.,
                    num("bend_up", 200.)? as f64 / 200.,
                ],
                dsp,
            });
        }
        let n = if opts.max_voices == 0 {
            256
        } else {
            usize::from(opts.max_voices)
        };
        let mut cc = std::array::from_fn(|i| {
            program.cc[i].unwrap_or(match i {
                7 if !legacy => 100. / 127.,
                7 | 11 => 1.,
                _ => 0.,
            })
        });
        if let Some((sw, controllers)) = opts
            .default_articulation
            .as_ref()
            .and_then(|name| opts.articulations.get(name))
        {
            default_switch = sw.or(default_switch);
            for &(i, v) in controllers {
                if let Some(slot) = cc.get_mut(i as usize) {
                    *slot = v.min(127) as f32 / 127.;
                }
            }
        }
        Ok(Engine::build(
            id,
            rate,
            Sfz {
                regions,
                samples,
                keys,
                cc_regions,
                active_slots: Vec::with_capacity(n),
                voices_changed: false,
                voices: vec![Default::default(); n],
                dsp: vec![Default::default(); n],
                held: vec![Default::default(); if is_mono(&mode) { 1 } else { 1024.max(n) }],
                mode,
                mono_notes: HeldNotes::default(),
                rr: vec![Default::default(); scopes.len()],
                clock: 0,
                frame: 0,
                cc,
                defaults: cc,
                generation: 0,
                bend: 0.,
                switch: default_switch,
                default_switch,
                musical_previous: None,
                previous: None,
                switch_keys,
                down: [0; 128],
                musical_keys: 0,
                legacy,
                labels: program.labels,
                switch_labels,
                lanes,
                layout: Layout::GainOnly,
                studio: Vec::new(),
                unanswered: UnansweredNotes::default(),
            },
            vec![0.],
        ))
    }
}
impl Sfz {
    fn held_index(&self, slot: u16) -> Option<usize> {
        let index = slot as usize % self.held.len();
        let matches = |h: &Held| h.active && !h.sustained && h.slot == u32::from(slot);
        if matches(&self.held[index]) {
            Some(index)
        } else {
            self.held.iter().position(matches)
        }
    }
    /// In `PolyLegato`, the held note an incoming note of `voicing` joins: the nearest-pitched
    /// note still held from another voicing whose voice is sounding. Chord siblings share a
    /// voicing, so they never glide into one another.
    fn legato_source(&self, voicing: u64, pitch: f64) -> Option<usize> {
        (0..self.held.len())
            .filter(|&s| {
                let h = &self.held[s];
                h.active
                    && !h.sustained
                    && h.voicing != voicing
                    && self
                        .voices
                        .iter()
                        .any(|v| v.active && !v.released && v.slot == s as u32 && v.tone == h.tone)
            })
            .min_by(|&a, &b| {
                let distance = |s: usize| (self.held[s].pitch - pitch).abs();
                distance(a).total_cmp(&distance(b))
            })
    }
    fn allocate_note(&self, slot: u16) -> usize {
        if let Some(i) = self.held_index(slot) {
            return i;
        }
        let i = slot as usize % self.held.len();
        if !self.held[i].active {
            return i;
        }
        self.held.iter().position(|h| !h.active).unwrap_or_else(|| {
            self.held
                .iter()
                .enumerate()
                .min_by_key(|(_, h)| h.started)
                .unwrap()
                .0
        })
    }
    fn trigger(
        &mut self,
        slot: u32,
        h: Held,
        trigger: Trigger,
        controller: Option<(u8, bool)>,
        legato: bool,
        rate: u32,
    ) {
        self.clock = self.clock.wrapping_add(1);
        let identity = controller.map_or(h.tone, |(cc, _)| mix64(self.frame) ^ u64::from(cc));
        let random =
            ((mix64(mix64(mix64(0) ^ identity) ^ if trigger == Trigger::Attack { 1 } else { 2 })
                >> 11) as f64
                / (1u64 << 53) as f64) as f32;
        let vel = (h.velocity * 127.).round() as u8;
        let candidates = controller.map_or(&self.keys[h.key as usize], |(cc, _)| {
            &self.cc_regions[cc as usize]
        });
        // A struck note that starts no voice, on a key that is not a keyswitch and has no
        // release-triggered region to sound later, is dropped: count it.
        let counts = controller.is_none()
            && trigger == Trigger::Attack
            && !self.switch_keys[h.key as usize]
            && !candidates.iter().any(|&idx| {
                matches!(
                    self.regions[idx as usize].trigger,
                    Trigger::Release | Trigger::ReleaseKey
                )
            });
        let mut started = false;
        for &idx in candidates {
            let r = &self.regions[idx as usize];
            let matches = match (trigger, r.trigger) {
                (Trigger::Attack, Trigger::First) => !legato,
                (Trigger::Attack, Trigger::Legato) => legato,
                (a, b) => a == b,
            };
            if controller.is_none()
                && (!matches
                    || !(r.velocity.0..=r.velocity.1).contains(&vel)
                    || !r.gates.matches(&self.cc)
                    || r.switch.is_some_and(|k| Some(k) != self.switch)
                    || r.previous.is_some_and(|k| Some(k) != self.previous)
                    || r.down.is_some_and(|k| self.down[k as usize] == 0)
                    || r.up.is_some_and(|k| self.down[k as usize] != 0)
                    || random < r.random.0
                    || random >= r.random.1 && r.random.1 != 1.)
                || !r.on.matches(&self.cc)
            {
                continue;
            }
            let seq = &mut self.rr[r.scope];
            if seq.event != self.clock {
                seq.event = self.clock;
                seq.count = seq.count.wrapping_add(1)
            }
            if controller.is_some_and(|(_, changed)| !changed)
                || seq.count.wrapping_sub(1) % u64::from(r.sequence.0) + 1
                    != u64::from(r.sequence.1)
            {
                continue;
            }
            if r.group != 0 {
                for (v, dsp) in self.voices.iter_mut().zip(&mut self.dsp) {
                    if v.active && v.onset != self.clock {
                        let old = &self.regions[v.region as usize];
                        if old.off_by == r.group {
                            if v.delay > 0 {
                                v.active = false;
                                continue;
                            }
                            v.released = true;
                            match old.off {
                                Off::Normal => dsp.release(),
                                Off::Immediate => v.active = false,
                                Off::Fast => {
                                    v.fade_step = 1. / (old.off_time * rate as f64).max(1.) as f32
                                }
                                Off::Time => dsp.release_timed(if old.off_time == 0. {
                                    0.
                                } else {
                                    (-9. / (old.off_time.max(0.006) * rate as f64)).exp()
                                }),
                            }
                        }
                    }
                }
            }
            if r.end == 0 {
                continue;
            }
            // A polyphony limit steals a whole note, including its other sample layers.
            if r.polyphony < self.voices.len() || r.note_polyphony < self.voices.len() {
                loop {
                    let group = self.voices.iter().filter(|v| {
                        v.active
                            && v.fade_step == 0.
                            && self.regions[v.region as usize].group == r.group
                    });
                    let group_full = group.clone().count() >= r.polyphony;
                    if !group_full
                        && group.clone().filter(|v| v.key == h.key).count() < r.note_polyphony
                    {
                        break;
                    }
                    let victim = group
                        .filter(|v| group_full || (v.key == h.key && v.velocity <= vel))
                        .min_by_key(|v| (if group_full { 0 } else { v.velocity }, v.onset))
                        .map(|v| (v.slot, v.tone));
                    let Some(owner) = victim else { break };
                    for v in &mut self.voices {
                        if v.active && (v.slot, v.tone) == owner {
                            v.released = true;
                            v.fade_step = 1. / (0.006 * rate as f32).max(1.);
                            if v.delay > 0 {
                                v.active = false
                            }
                        }
                    }
                }
            }
            let i = self
                .voices
                .iter()
                .position(|v| !v.active)
                .unwrap_or_else(|| {
                    self.voices
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, v)| v.onset)
                        .unwrap()
                        .0
                });
            let pitch = if controller.is_some() {
                r.root
            } else {
                h.pitch
            };
            let trigger_key = if controller.is_some() {
                r.root as u8
            } else {
                h.key
            };
            let mut dsp = r.dsp.start(
                trigger_key,
                if self.legacy {
                    h.velocity
                } else {
                    vel as f32 / 127.
                },
                rate.into(),
            );
            dsp.legacy(self.legacy);
            let mut virtual_cc = [0.; 16];
            virtual_cc[3] = if controller.is_some() || trigger != Trigger::Attack {
                0.
            } else {
                h.velocity
            };
            virtual_cc[5] = trigger_key as f32 / 127.;
            virtual_cc[7] = random;
            virtual_cc[12] = self
                .musical_previous
                .map_or(0., |k| h.key as f32 - k as f32);
            if controller.is_some() {
                dsp.latch_controller_trigger(&r.dsp, &self.cc, &virtual_cc)
            } else {
                dsp.latch(&r.dsp, &self.cc, &virtual_cc)
            }
            self.dsp[i] = dsp;
            if let Some(studio) = self.studio.get_mut(i) {
                *studio = StudioVoice::start();
            }
            started = true;
            let gain = if matches!(trigger, Trigger::Release | Trigger::ReleaseKey) {
                crate::processor::db_gain(
                    -r.rt_decay * self.frame.saturating_sub(h.started) as f32 / rate as f32,
                )
            } else {
                1.
            };
            self.voices[i] = SampleVoice {
                active: true,
                slot,
                delay: ((r.delay.at_note(&self.cc, &virtual_cc) + random as f64 * r.delay_random)
                    * rate as f64)
                    .round() as u64,
                pitch_random: random as f64 * r.pitch_random * 0.01,
                tone: h.tone,
                key: h.key,
                velocity: vel,
                onset: self.clock,
                region: idx,
                cursor: (r.offset.at_note(&self.cc, &virtual_cc) + random as f64 * r.offset_random)
                    .max(0.),
                pitch,
                target: pitch,
                gain: gain * crate::processor::db_gain(random * r.amp_random),
                expression: 1.,
                volume: 1.,
                level: 1.,
                pan: [1.; 2],
                fade: 1.,
                ..Default::default()
            };
        }
        if counts && !started {
            self.unanswered.record(h.key);
        }
    }
    fn release(&mut self, slot: u32, h: Held, pedals: bool) -> bool {
        let mut sustained = false;
        for (v, dsp) in self.voices.iter_mut().zip(&mut self.dsp) {
            if v.active && v.slot == slot && v.tone == h.tone {
                let r = &self.regions[v.region as usize];
                if r.mode != Loop::Once
                    && !matches!(r.trigger, Trigger::Release | Trigger::ReleaseKey)
                {
                    if pedals && !v.released && self.cc[r.sustain_cc] >= 0.5 {
                        sustained = true;
                        continue;
                    }
                    if v.released {
                        continue;
                    }
                    if v.delay > 0 {
                        v.active = false;
                        continue;
                    }
                    v.released = true;
                    dsp.release();
                }
            }
        }
        sustained
    }
    fn apply_event(&mut self, e: GestureKind, rate: u32) {
        self.voices_changed |= !matches!(
            e,
            GestureKind::PitchBend { .. }
                | GestureKind::Keyswitch { .. }
                | GestureKind::VoiceExpression { .. }
        );
        match e {
            GestureKind::NoteOn {
                voice_slot,
                tone_id,
                pitch_midi,
                velocity,
                voicing_id,
            } => {
                if self.mode == VoiceMode::PolyLegato
                    && let Some(s) = self.legato_source(voicing_id.0, pitch_midi)
                {
                    // The overlapping note continues the sounding voice without a new attack.
                    let predecessor_tone_id = DefId(self.held[s].tone);
                    self.held[s].slot = voice_slot.into();
                    self.held[s].voicing = voicing_id.0;
                    self.apply_event(
                        GestureKind::NoteGlide {
                            voice_slot,
                            tone_id,
                            predecessor_tone_id,
                            voicing_id,
                            target_pitch_midi: pitch_midi,
                            glide_frames: overlap_glide_frames(rate),
                            velocity,
                        },
                        rate,
                    );
                    return;
                }
                let s = self.allocate_note(voice_slot);
                let old = self.held[s];
                if old.active {
                    if !old.sustained {
                        self.key_up(old.key)
                    }
                    self.release(s as u32, old, false);
                }
                let key = pitch_midi.round().clamp(0., 127.) as u8;
                let h = Held {
                    active: true,
                    slot: voice_slot.into(),
                    key,
                    pitch: pitch_midi,
                    tone: tone_id.0,
                    voicing: voicing_id.0,
                    velocity: velocity.clamp(0., 1.),
                    started: self.frame,
                    ..Default::default()
                };
                let legato = self.musical_keys > 0;
                self.down[key as usize] += 1;
                if self.switch_keys[key as usize] {
                    self.switch = Some(key)
                } else {
                    self.musical_keys += 1
                }
                self.held[s] = h;
                self.trigger(s as u32, h, Trigger::Attack, None, legato, rate);
                self.previous = Some(key);
                if !self.switch_keys[key as usize] {
                    self.musical_previous = Some(key)
                }
            }
            GestureKind::NoteOff {
                voice_slot,
                tone_id,
                ..
            } => {
                let Some(s) = self.held_index(voice_slot) else {
                    return;
                };
                let h = self.held[s];
                if h.active && !h.sustained && h.tone == tone_id.0 {
                    self.key_up(h.key);
                    self.trigger(s as u32, h, Trigger::ReleaseKey, None, false, rate);
                    if self.release(s as u32, h, true) {
                        self.held[s].sustained = true
                    } else {
                        self.trigger(s as u32, h, Trigger::Release, None, false, rate);
                        self.held[s].active = false
                    }
                }
            }
            GestureKind::Keyswitch { key } if key < 128 => {
                self.switch = Some(key);
                self.previous = Some(key)
            }
            GestureKind::PitchBend { semitones } => self.bend = semitones,
            GestureKind::ControlChange { cc, value } if cc < 128 => {
                let old = self.cc[cc as usize];
                self.cc[cc as usize] = value.clamp(0., 1.);
                self.generation = self.generation.wrapping_add(1);
                if cc == 120 {
                    self.voices.fill(Default::default());
                    return;
                }
                if cc == 123 {
                    for i in 0..self.held.len() {
                        let h = self.held[i];
                        if h.active && !h.sustained {
                            self.apply_event(
                                GestureKind::NoteOff {
                                    voice_slot: h.slot as u16,
                                    tone_id: DefId(h.tone),
                                    release_velocity: 0.,
                                },
                                rate,
                            )
                        }
                    }
                    return;
                }
                if old >= 0.5 && value < 0.5 {
                    for s in 0..self.held.len() {
                        let h = self.held[s];
                        if h.active && h.sustained && !self.release(s as u32, h, true) {
                            self.trigger(s as u32, h, Trigger::Release, None, false, rate);
                            self.held[s].active = false;
                        }
                    }
                }
                if !self.cc_regions[cc as usize].is_empty() {
                    let h = Held {
                        velocity: value.clamp(0., 1.),
                        key: 60,
                        pitch: 60.,
                        ..Default::default()
                    };
                    self.trigger(
                        u32::MAX,
                        h,
                        Trigger::Attack,
                        Some((cc, old != self.cc[cc as usize])),
                        false,
                        rate,
                    )
                }
            }
            GestureKind::VoiceExpression {
                voice_slot,
                param,
                value,
            } => {
                let Some(s) = self.held_index(voice_slot) else {
                    return;
                };
                for (v, dsp) in self.voices.iter_mut().zip(&mut self.dsp) {
                    if v.active && v.slot == s as u32 && v.tone == self.held[s].tone {
                        let unit = |default| if value.is_finite() { value } else { default };
                        match param.0 {
                            0 => v.volume = unit(1.).max(0.),
                            1 => v.lane_pan = unit(0.).clamp(-1., 1.),
                            2 => v.expression = unit(1.),
                            4 => v.level = unit(1.).max(0.),
                            6 => dsp.note_controller(74, value),
                            7 => dsp.note_controller(129, value),
                            3 => {
                                v.tuning = if value.is_finite() {
                                    f64::from(value)
                                } else {
                                    0.
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            GestureKind::NoteGlide {
                voice_slot,
                tone_id,
                target_pitch_midi,
                glide_frames,
                velocity,
                voicing_id,
                ..
            } => {
                let Some(s) = self.held_index(voice_slot) else {
                    self.apply_event(
                        GestureKind::NoteOn {
                            voice_slot,
                            tone_id,
                            voicing_id,
                            pitch_midi: target_pitch_midi,
                            velocity,
                        },
                        rate,
                    );
                    return;
                };
                // A slur (no glide time) to a key the sounding regions do not cover
                // continues in the regions of the new key; a glide slides the sounding ones.
                if glide_frames == 0 && self.slur_changes_regions(s, target_pitch_midi) {
                    self.join(s, tone_id, voicing_id, target_pitch_midi, velocity, rate);
                    return;
                }
                let h = &mut self.held[s];
                for (v, dsp) in self.voices.iter_mut().zip(&mut self.dsp) {
                    if v.active && !v.released && v.slot == s as u32 && v.tone == h.tone {
                        if h.tone != tone_id.0 {
                            v.expression = 1.;
                            v.volume = 1.;
                            v.level = 1.;
                            v.lane_pan = 0.;
                            v.tuning = 0.;
                            dsp.note_controller(74, f32::NAN);
                            dsp.note_controller(129, f32::NAN);
                        }
                        v.glide = glide_frames;
                        v.target = target_pitch_midi;
                        v.tone = tone_id.0;
                        if glide_frames == 0 {
                            v.pitch = v.target
                        }
                    }
                }
                h.tone = tone_id.0;
                h.pitch = target_pitch_midi;
                h.velocity = velocity;
                let old = h.key;
                let new = target_pitch_midi.round().clamp(0., 127.) as u8;
                h.key = new;
                self.key_up(old);
                self.down[new as usize] += 1;
                if !self.switch_keys[new as usize] {
                    self.musical_keys += 1;
                }
            }
            _ => {}
        }
    }
    /// Whether a slur of held note `s` to `pitch` leaves the regions it sounds: none of
    /// them is mapped to the new key.
    fn slur_changes_regions(&self, s: usize, pitch: f64) -> bool {
        let key = pitch.round().clamp(0., 127.) as usize;
        let tone = self.held[s].tone;
        let mut sounding = self
            .voices
            .iter()
            .filter(|v| v.active && !v.released && v.slot == s as u32 && v.tone == tone)
            .peekable();
        sounding.peek().is_some() && sounding.all(|v| !self.keys[key].contains(&v.region))
    }

    /// Joins held note `s` into the regions of `pitch` without a new attack: the sounding
    /// voices fade out quickly, and the new key's regions start as far into their
    /// recordings as the sounding ones have played (past the recorded attack), at their
    /// sustain level, fading in. A region written for legato transitions (`trigger=legato`)
    /// plays as written.
    fn join(
        &mut self,
        s: usize,
        tone: DefId,
        voicing: DefId,
        pitch: f64,
        velocity: f32,
        rate: u32,
    ) {
        let fast = 1. / (0.006 * rate as f32).max(1.);
        let old = self.held[s];
        let mut seconds = 0f64;
        for v in &mut self.voices {
            if v.active && !v.released && v.slot == s as u32 && v.tone == old.tone {
                let r = &self.regions[v.region as usize];
                let sr = f64::from(self.samples[r.sample].0).max(1.);
                seconds = seconds.max(v.cursor / sr);
                v.released = true;
                v.fade_step = fast;
                if v.delay > 0 {
                    v.active = false;
                }
            }
        }
        let key = pitch.round().clamp(0., 127.) as u8;
        let h = &mut self.held[s];
        h.tone = tone.0;
        h.voicing = voicing.0;
        h.pitch = pitch;
        h.velocity = velocity.clamp(0., 1.);
        h.key = key;
        let h = *h;
        self.key_up(old.key);
        self.down[key as usize] += 1;
        if !self.switch_keys[key as usize] {
            self.musical_keys += 1;
        }
        self.trigger(s as u32, h, Trigger::Attack, None, true, rate);
        self.previous = Some(key);
        if !self.switch_keys[key as usize] {
            self.musical_previous = Some(key)
        }
        let clock = self.clock;
        for (v, dsp) in self.voices.iter_mut().zip(&mut self.dsp) {
            if !v.active || v.onset != clock || v.slot != s as u32 || v.tone != tone.0 {
                continue;
            }
            let r = &self.regions[v.region as usize];
            if r.trigger == Trigger::Legato {
                continue;
            }
            let sr = f64::from(self.samples[r.sample].0).max(1.);
            let mut cursor = (seconds * sr).max(v.cursor);
            let (a, b) = (r.loops.0 as f64, r.loops.1 as f64);
            if b > a && matches!(r.mode, Loop::Continuous | Loop::Sustain) && cursor >= b {
                cursor = a + (cursor - a) % (b - a);
                v.looped = true;
            } else {
                // Keep some of a recording that would otherwise already be over.
                cursor = cursor.min((r.end as f64 - 0.05 * sr).max(v.cursor));
            }
            v.cursor = cursor;
            v.delay = 0;
            v.fade = 0.;
            v.fade_step = -fast;
            dsp.skip_attack();
        }
    }
    fn key_up(&mut self, key: u8) {
        self.down[key as usize] = self.down[key as usize].saturating_sub(1);
        if !self.switch_keys[key as usize] {
            self.musical_keys = self.musical_keys.saturating_sub(1)
        }
    }
}
impl Unit for Sfz {
    // 0x53465a38: per-voice studio voicing for `sampler.clean_strat` programs.
    const MAGIC: u32 = 0x53465a38;
    fn reset(&mut self, _: u32) {
        self.active_slots.clear();
        self.voices.fill(Default::default());
        self.studio.fill(Default::default());
        self.dsp.fill(Default::default());
        self.held.fill(Default::default());
        self.mono_notes = HeldNotes::default();
        self.rr.fill(Default::default());
        self.down.fill(0);
        self.cc = self.defaults;
        self.generation = 0;
        self.bend = 0.;
        self.switch = self.default_switch;
        self.previous = None;
        self.musical_previous = None;
        self.frame = 0;
        self.clock = 0;
        self.musical_keys = 0;
    }
    fn advance_silence(&mut self, audio: &muz_rt::AudioBlock<'_>) -> bool {
        let frames = audio.frames;
        if self.voices_changed || !self.active_slots.is_empty() {
            return false;
        }
        self.frame = self.frame.wrapping_add(frames as u64);
        true
    }
    fn restored(&mut self) {
        self.voices_changed = true;
    }
    fn event(&mut self, event: GestureKind, _frame: u64, rate: u32) {
        use GestureKind::*;
        if !is_mono(&self.mode) {
            self.apply_event(event, rate);
            return;
        }
        if matches!(event, ControlChange { cc: 120 | 123, .. }) {
            self.mono_notes = HeldNotes::default();
            self.apply_event(event, rate);
            return;
        }
        let Some(routed) = self.mono_notes.route(event, rate) else {
            return;
        };
        let transition = matches!(routed, NoteOn { .. } | NoteGlide { .. });
        if let NoteGlide {
            voice_slot,
            voicing_id,
            tone_id,
            target_pitch_midi,
            glide_frames,
            velocity,
            ..
        } = routed
            && self.mode == VoiceMode::Mono
            && !matches!(event, NoteGlide { .. })
        {
            let pitch = self
                .voices
                .iter()
                .find(|v| v.active && !v.released && v.slot == 0)
                .map(|v| v.pitch);
            for v in self.voices.iter_mut().filter(|v| v.slot == 0) {
                v.active = false;
            }
            self.apply_event(
                NoteOn {
                    voice_slot,
                    voicing_id,
                    tone_id,
                    pitch_midi: target_pitch_midi,
                    velocity,
                },
                rate,
            );
            if let Some(pitch) = pitch {
                for v in self.voices.iter_mut().filter(|v| v.active && v.slot == 0) {
                    v.pitch = pitch;
                    v.target = target_pitch_midi;
                    v.glide = glide_frames;
                }
            }
        } else {
            if matches!(routed, NoteOn { .. }) {
                for v in self.voices.iter_mut().filter(|v| v.slot == 0) {
                    v.active = false;
                }
            }
            self.apply_event(routed, rate);
        }
        if transition && let Some(lanes) = self.mono_notes.expression() {
            for event in expression_events(lanes) {
                self.apply_event(event, rate);
            }
        }
    }
    fn tick(&mut self, p: &[f32], rate: f32, _: [f32; 2]) -> [f32; 2] {
        self.frame = self.frame.wrapping_add(1);
        let mut out = [0.; 2];
        if self.voices_changed {
            self.active_slots.clear();
            self.active_slots.extend(
                self.voices
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| v.active.then_some(i)),
            );
            self.voices_changed = false;
        }
        if self.active_slots.is_empty() {
            return out;
        }
        let voicing = (self.layout == Layout::CleanStrat).then(|| Voicing::new(p, rate));
        for &i in &self.active_slots {
            let v = &mut self.voices[i];
            if v.delay > 0 {
                v.delay -= 1;
                continue;
            }
            let Some(r) = self.regions.get(v.region as usize) else {
                self.voices_changed = true;
                v.active = false;
                continue;
            };
            let (a, b) = r.loops;
            let looping =
                b > a && (r.mode == Loop::Continuous || r.mode == Loop::Sustain && !v.released);
            if looping && v.cursor >= b as f64 {
                v.looped = true;
                v.cursor = a as f64 + (v.cursor - a as f64) % (b - a) as f64
            }
            let j = v.cursor as usize;
            if j >= r.end {
                self.voices_changed = true;
                v.active = false;
                continue;
            }
            let (sr, l, right) = &self.samples[r.sample];
            let loop_bounds = (looping && (v.looped || v.cursor >= b as f64 - 2.))
                .then_some((a as f64, b as f64));
            let wrap = looping.then_some(samples::LoopWrap {
                start: a as f64,
                end: b as f64,
                below: v.looped,
                above: true,
            });
            let input = samples::resample(v.cursor, v.step, l.len(), loop_bounds, wrap, |idx| {
                [l[idx], right[idx]]
            });

            let dsp = &mut self.dsp[i];
            let cents = dsp.pitch_cents_with_generation(&r.dsp, &self.cc, self.generation);
            let mut y = dsp.next_with_generation(
                &r.dsp,
                input,
                &self.cc,
                0.,
                v.expression * v.volume * v.level * v.gain * v.fade,
                self.generation,
            );
            let mut vibrato = 0.;
            if let (Some(s), Some(studio)) = (&voicing, self.studio.get_mut(i)) {
                if !studio.envelope(s, v.released) {
                    self.voices_changed = true;
                    v.active = false;
                    continue;
                }
                y = studio.shape(s, y);
                vibrato = studio.vibrato(s);
            }
            let lane_pan = crate::expression_lanes::pan_gains(v.lane_pan);
            for ch in 0..2 {
                out[ch] += y[ch] * v.pan[ch] * lane_pan[ch]
            }
            if v.glide > 0 {
                v.pitch += (v.target - v.pitch) / v.glide as f64;
                v.glide -= 1
            }
            let semis = (v.pitch - r.root) * r.track
                + r.transpose
                + v.tuning
                + v.pitch_random
                + vibrato
                + cents as f64 / 100.
                + self.bend as f64 * r.bend[usize::from(self.bend >= 0.)];
            if v.cached_pitch != Some(semis) {
                v.step = *sr as f64 / rate as f64 * 2f64.powf(semis / 12.);
                v.cached_pitch = Some(semis);
            }
            v.cursor += v.step;
            v.fade -= v.fade_step;
            // A voice joined from a slur fades in (a negative step) up to full level.
            if v.fade_step < 0. && v.fade >= 1. {
                v.fade = 1.;
                v.fade_step = 0.;
            }
            if dsp.finished() || v.fade <= 0. {
                self.voices_changed = true;
                v.active = false
            }
        }
        // Every layout keeps `gain_db` in the same slot (asserted beside `Layout`).
        let out = out.map(|v| v * crate::processor::db_gain(p[sampler_sfz::GAIN_DB]));
        match self.layout {
            Layout::Sfz => {
                let pan = crate::expression_lanes::pan_gains(p[sampler_sfz::PAN]);
                [out[0] * pan[0], out[1] * pan[1]]
            }
            Layout::GainOnly | Layout::CleanStrat => out,
        }
    }
}

mod dsp {
    //! Prepared SFZ signal processing. All strings, curves and routes are resolved off
    //! the audio thread; per-voice state contains only fixed-size arrays and scalars.
    //! Units follow sfzformat.com: envelope seconds/percent, pitch/filter cents,
    //! volume/resonance/EQ dB, and normalized MIDI controller values.
    use std::collections::BTreeMap;
    use std::f32::consts::TAU;

    type Ops = BTreeMap<String, String>;
    /// Borrowed controller view: no 576-byte controller materialization per voice/frame.
    struct ControllerSources<'a> {
        physical: &'a [f32; 128],
        virtual_sources: &'a [f32; 16],
        note_brightness: Option<&'a f32>,
    }
    impl std::ops::Index<usize> for ControllerSources<'_> {
        type Output = f32;
        #[inline]
        fn index(&self, i: usize) -> &f32 {
            if i == 74
                && let Some(value) = self.note_brightness
            {
                value
            } else if i < 128 {
                &self.physical[i]
            } else {
                &self.virtual_sources[i - 128]
            }
        }
    }
    #[derive(Clone, Debug)]
    struct Route {
        cc: usize,
        amount: f32,
        curve: [f32; 128],
        raw: bool,
    }
    #[derive(Clone, Debug)]
    pub(super) struct Param {
        base: f32,
        routes: Vec<Route>,
    }
    impl Param {
        pub(super) fn compile(
            ops: &Ops,
            name: &str,
            default: f32,
            curves: &BTreeMap<u16, Vec<f32>>,
        ) -> Result<Self, String> {
            let base = number(ops, name, default)?;
            let mut routes = Vec::new();
            for (k, v) in ops {
                let Some(rest) = k.strip_prefix(name) else {
                    continue;
                };
                let cc = rest
                    .strip_prefix("_oncc")
                    .or_else(|| rest.strip_prefix("_cc"))
                    .or_else(|| rest.strip_prefix("cc"));
                let Some(cc) = cc.and_then(|x| x.parse::<usize>().ok()) else {
                    continue;
                };
                // 129 is channel aftertouch, fed per note by the pressure expression lane.
                if cc >= 128 && ![129, 131, 133, 135, 140].contains(&cc) {
                    return Err(format!(
                        "{k}: extended controller semantics are not yet verified"
                    ));
                }
                let amount = parse_num(k, v)?;
                let curve_id = number(ops, &format!("{name}_curvecc{cc}"), 0.)?;
                if curve_id.fract() != 0. || !(0. ..=255.).contains(&curve_id) {
                    return Err(format!("{name}: invalid curve index"));
                }
                routes.push(Route {
                    cc,
                    amount,
                    curve: curve_table(curve_id as u16, curves)?,
                    raw: cc >= 128 && curve_id == 0.,
                });
            }
            Ok(Self { base, routes })
        }
        pub(super) fn at_note(&self, physical: &[f32; 128], virtual_sources: &[f32; 16]) -> f64 {
            self.get(&ControllerSources {
                physical,
                virtual_sources,
                note_brightness: None,
            }) as f64
        }
        fn product(&self, cc: &impl std::ops::Index<usize, Output = f32>) -> f32 {
            self.base
                * self
                    .routes
                    .iter()
                    .map(|r| {
                        r.amount / 100.
                            * if r.raw {
                                cc[r.cc]
                            } else {
                                lookup(&r.curve, cc[r.cc])
                            }
                    })
                    .product::<f32>()
        }
        fn get(&self, cc: &impl std::ops::Index<usize, Output = f32>) -> f32 {
            self.base
                + self
                    .routes
                    .iter()
                    .map(|r| {
                        r.amount
                            * if r.raw {
                                cc[r.cc]
                            } else {
                                lookup(&r.curve, cc[r.cc])
                            }
                    })
                    .sum::<f32>()
        }
    }
    fn parse_num(k: &str, v: &str) -> Result<f32, String> {
        let x = v
            .parse::<f32>()
            .map_err(|_| format!("{k}: expected finite numeric value, got {v}"))?;
        if !x.is_finite() {
            return Err(format!("{k}: nonfinite value"));
        }
        Ok(x)
    }
    fn number(ops: &Ops, k: &str, d: f32) -> Result<f32, String> {
        ops.get(k).map(|v| parse_num(k, v)).unwrap_or(Ok(d))
    }
    fn key_number(ops: &Ops, k: &str, d: f32) -> Result<f32, String> {
        let Some(v) = ops.get(k) else { return Ok(d) };
        if let Ok(x) = v.parse::<f32>()
            && x.is_finite()
        {
            return Ok(x);
        }
        let lower = v.to_ascii_lowercase();
        let b = lower.as_bytes();
        let semitone = match b.first() {
            Some(b'c') => 0,
            Some(b'd') => 2,
            Some(b'e') => 4,
            Some(b'f') => 5,
            Some(b'g') => 7,
            Some(b'a') => 9,
            Some(b'b') => 11,
            _ => return Err(format!("{k}: invalid note {v}")),
        };
        let accidental = match b.get(1) {
            Some(b'#') => 1,
            Some(b'b') => -1,
            _ => 0,
        };
        let offset = if accidental == 0 { 1 } else { 2 };
        let octave = lower[offset..]
            .parse::<i32>()
            .map_err(|_| format!("{k}: invalid note {v}"))?;
        let key = (i64::from(octave) + 1) * 12 + semitone + accidental;
        if !(0..=127).contains(&key) {
            return Err(format!("{k}: note outside MIDI range"));
        }
        Ok(key as f32)
    }
    pub(super) fn curve_table(
        id: u16,
        curves: &BTreeMap<u16, Vec<f32>>,
    ) -> Result<[f32; 128], String> {
        if let Some(v) = curves.get(&id) {
            if v.len() != 128 || v.iter().any(|x| !x.is_finite()) {
                return Err(format!(
                    "curve {id}: expected 128 finite interpolated points"
                ));
            }
            return Ok(std::array::from_fn(|i| v[i]));
        }
        if id <= 6 {
            return Ok(std::array::from_fn(|i| {
                let x = i as f32 / 127.;
                match id {
                    0 => x,
                    1 => 2. * x - 1.,
                    2 => 1. - x,
                    3 => 1. - 2. * x,
                    4 => x * x,
                    5 => x.sqrt(),
                    6 => (1. - x).sqrt(),
                    _ => unreachable!(),
                }
            }));
        }
        Err(format!(
            "curve {id}: no verified built-in or user definition"
        ))
    }
    fn lookup(table: &[f32; 128], x: f32) -> f32 {
        let p = x.clamp(0., 1.) * 127.;
        let i = p as usize;
        let j = (i + 1).min(127);
        table[i] + (table[j] - table[i]) * (p - i as f32)
    }
    fn db(x: f32) -> f32 {
        10f32.powf(x / 20.)
    }

    #[derive(Clone, Debug)]
    struct Envelope {
        time: [Param; 5],
        sustain: Param,
        start: Param,
        vel: [f32; 6],
        shapers: [PreparedShape; 3],
        dynamic: bool,
        legacy_decay: bool,
        depth: Param,
    }
    impl Envelope {
        fn compile(o: &Ops, p: &str, c: &BTreeMap<u16, Vec<f32>>) -> Result<Self, String> {
            let names = ["delay", "attack", "hold", "decay", "release"];
            let mut times = Vec::new();
            let mut vel = [0.; 6];
            for (i, n) in names.iter().enumerate() {
                times.push(Param::compile(
                    o,
                    &format!("{p}_{n}"),
                    if *n == "release" { 0.001 } else { 0. },
                    c,
                )?);
                vel[i] = number(o, &format!("{p}_vel2{n}"), 0.)?;
            }
            vel[5] = number(o, &format!("{p}_vel2sustain"), 0.)?;
            let dynamic = number(o, &format!("{p}_dynamic"), 0.)?;
            if dynamic != 0. && dynamic != 1. {
                return Err(format!("{p}_dynamic: expected 0 or 1"));
            }
            Ok(Self {
                time: times.try_into().unwrap(),
                sustain: Param::compile(o, &format!("{p}_sustain"), 100., c)?,
                start: Param::compile(o, &format!("{p}_start"), 0., c)?,
                vel,
                shapers: [
                    PreparedShape::new(number(o, &format!("{p}_attack_shape"), 0.)?),
                    PreparedShape::new(number(o, &format!("{p}_decay_shape"), -10.3616)?),
                    PreparedShape::new(number(o, &format!("{p}_release_shape"), -10.3616)?),
                ],
                dynamic: dynamic == 1.,
                legacy_decay: !o.contains_key(&format!("{p}_decay_shape")),
                depth: Param::compile(o, &format!("{p}_depth"), 0., c)?,
            })
        }
    }
    state!(
        pub(super) struct EnvState {
            stage: u8,
            elapsed: f64,
            value: f32,
            origin: f32,
            times: [f32; 5],
            sustain: f32,
            initialized: bool,
        }
    );

    #[derive(Clone, Copy, Debug)]
    struct PreparedShape {
        shape: f32,
        negative_exp: f32,
        denominator: f32,
    }
    impl PreparedShape {
        fn new(shape: f32) -> Self {
            let (negative_exp, denominator) = if shape.abs() < 1e-5 {
                (0., 0.)
            } else if shape > 0. {
                ((-shape).exp(), -(-shape).exp_m1())
            } else {
                (0., shape.exp_m1())
            };
            Self {
                shape,
                negative_exp,
                denominator,
            }
        }
        fn value(&self, p: f32) -> f32 {
            if self.shape.abs() < 1e-5 {
                p
            } else if self.shape > 0. {
                ((self.shape * (p - 1.)).exp() - self.negative_exp) / self.denominator
            } else {
                (self.shape * p).exp_m1() / self.denominator
            }
        }
    }

    impl EnvState {
        fn update_parameters(
            &mut self,
            e: &Envelope,
            cc: &impl std::ops::Index<usize, Output = f32>,
            vel: f32,
        ) {
            for i in 0..5 {
                self.times[i] = (e.time[i].get(cc) + e.vel[i] * vel).max(0.);
            }
            self.sustain = (e.sustain.get(cc) + e.vel[5] * vel).clamp(0., 100.) / 100.;
        }
        fn latch(
            &mut self,
            e: &Envelope,
            cc: &impl std::ops::Index<usize, Output = f32>,
            vel: f32,
        ) {
            self.update_parameters(e, cc, vel);
            self.value = e.start.get(cc).clamp(0., 100.) / 100.;
            self.origin = self.value;
            self.initialized = true;
        }
        fn release(&mut self) {
            if self.stage < 5 {
                self.stage = 5;
                self.elapsed = 0.;
                self.origin = self.value;
            }
        }
        /// Goes straight to the sustain level, as if the attack had already been played;
        /// an envelope without sustain goes to the start of its decay.
        fn skip_attack(&mut self) {
            if self.stage < 4 {
                let (stage, value) = if self.sustain > 0. {
                    (4, self.sustain)
                } else {
                    (3, 1.)
                };
                self.stage = stage;
                self.value = value;
                self.origin = value;
                self.elapsed = 0.;
            }
        }
        fn step(
            &mut self,
            e: &Envelope,
            cc: &impl std::ops::Index<usize, Output = f32>,
            vel: f32,
            rate: f64,
            controls_changed: bool,
        ) -> f32 {
            if !self.initialized {
                self.latch(e, cc, vel)
            } else if e.dynamic && controls_changed {
                self.update_parameters(e, cc, vel)
            }
            // At most six instantaneous stage transitions, regardless of sample rate.
            for _ in 0..6 {
                if self.stage == 4 {
                    self.value = self.sustain;
                    // A zero-sustain SFZ envelope is free-running. Do not retain a
                    // silent looping voice until the host eventually sends note-off.
                    if self.sustain <= 0. {
                        self.stage = 5;
                        self.elapsed = 0.;
                        self.origin = 0.;
                        continue;
                    }
                    return self.value;
                }
                if self.stage == 6 {
                    self.value = 0.;
                    return 0.;
                }
                let idx = match self.stage {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 => 3,
                    5 => 4,
                    _ => unreachable!(),
                };
                let duration = self.times[idx] as f64;
                if duration <= self.elapsed + 1e-9 {
                    self.value = match self.stage {
                        0 => self.value,
                        1 | 2 => 1.,
                        3 => self.sustain,
                        5 => 0.,
                        _ => 0.,
                    };
                    self.stage += 1;
                    self.elapsed = 0.;
                    self.origin = self.value;
                    continue;
                }
                self.elapsed = (self.elapsed + 1. / rate).min(duration);
                let p = (self.elapsed / duration) as f32;
                self.value = match self.stage {
                    0 => self.origin,
                    1 => self.origin + (1. - self.origin) * e.shapers[0].value(p),
                    2 => 1.,
                    // SFZ1 decay time describes the fullscale-to-zero exponential
                    // rate, not a fixed-duration interpolation to sustain. Verified
                    // against sfizz 1.2.3 ADSREnvelope.cpp and synthetic decay render.
                    3 if e.legacy_decay => (-9. * p).exp().max(self.sustain),
                    3 => 1. + (self.sustain - 1.) * e.shapers[1].value(p),
                    5 => self.origin * (1. - e.shapers[2].value(p)),
                    _ => 0.,
                };
                if self.stage == 3 && e.legacy_decay && self.value <= self.sustain {
                    self.stage = 4;
                }
                return self.value;
            }
            self.value
        }
    }
    #[derive(Clone, Debug)]
    struct Lfo {
        enabled: bool,
        freq: Param,
        delay: Param,
        fade: Param,
        phase: Param,
        pitch: Param,
        volume: Param,
        cutoff: Param,
        wave: u8,
        cross: Vec<(usize, Param)>,
        eq_freq: [Param; 3],
        eq_gain: [Param; 3],
        secondary: Option<(u8, f32, f32, f32)>,
    }
    impl Lfo {
        fn compile(
            o: &Ops,
            p: &str,
            c: &BTreeMap<u16, Vec<f32>>,
            legacy: bool,
        ) -> Result<Self, String> {
            let wave = number(o, &format!("{p}_wave"), if legacy { 1. } else { 0. })?;
            if wave.fract() != 0. || !(0. ..=7.).contains(&wave) {
                return Err(format!("{p}_wave: unsupported waveform {wave}"));
            }
            let secondary = if o.contains_key(&format!("{p}_wave2")) {
                let w = number(o, &format!("{p}_wave2"), 1.)?;
                if w.fract() != 0. || !(0. ..=7.).contains(&w) {
                    return Err(format!("{p}_wave2: unsupported waveform {w}"));
                }
                Some((
                    w as u8,
                    number(o, &format!("{p}_ratio2"), 1.)?,
                    number(o, &format!("{p}_scale2"), 1.)?,
                    number(o, &format!("{p}_offset2"), 0.)?,
                ))
            } else {
                None
            };
            let mut cross = Vec::new();
            for source in 1..=3 {
                let field = format!("{p}_freq_lfo{source:02}");
                if o.keys()
                    .any(|k| k == &field || k.starts_with(&format!("{field}_")))
                {
                    cross.push((source - 1, Param::compile(o, &field, 0., c)?));
                }
            }
            let mut eq_freq = Vec::new();
            let mut eq_gain = Vec::new();
            for n in 1..=3 {
                eq_freq.push(Param::compile(o, &format!("{p}_eq{n}freq"), 0., c)?);
                eq_gain.push(Param::compile(o, &format!("{p}_eq{n}gain"), 0., c)?);
            }
            Ok(Self {
                enabled: o.keys().any(|k| k.starts_with(&format!("{p}_"))),
                cross,
                eq_freq: eq_freq.try_into().unwrap(),
                eq_gain: eq_gain.try_into().unwrap(),
                freq: Param::compile(o, &format!("{p}_freq"), 0., c)?,
                delay: Param::compile(o, &format!("{p}_delay"), 0., c)?,
                fade: Param::compile(o, &format!("{p}_fade"), 0., c)?,
                phase: Param::compile(o, &format!("{p}_phase"), 0., c)?,
                pitch: Param::compile(
                    o,
                    &format!("{p}_{}", if p == "pitchlfo" { "depth" } else { "pitch" }),
                    0.,
                    c,
                )?,
                volume: Param::compile(
                    o,
                    &format!("{p}_{}", if p == "amplfo" { "depth" } else { "volume" }),
                    0.,
                    c,
                )?,
                cutoff: Param::compile(
                    o,
                    &format!("{p}_{}", if p == "fillfo" { "depth" } else { "cutoff" }),
                    0.,
                    c,
                )?,
                wave: wave as u8,
                secondary,
            })
        }
    }
    fn wave(w: u8, p: f64) -> f32 {
        let p = p.rem_euclid(1.) as f32;
        match w {
            0 => {
                if p < 0.25 {
                    4. * p
                } else if p < 0.75 {
                    2. - 4. * p
                } else {
                    4. * p - 4.
                }
            }
            1 => (TAU * p).sin(),
            2 => {
                if p < 0.75 {
                    1.
                } else {
                    -1.
                }
            }
            3 => {
                if p < 0.5 {
                    1.
                } else {
                    -1.
                }
            }
            4 => {
                if p < 0.25 {
                    1.
                } else {
                    -1.
                }
            }
            5 => {
                if p < 0.125 {
                    1.
                } else {
                    -1.
                }
            }
            6 => 2. * p - 1.,
            7 => 1. - 2. * p,
            _ => unreachable!(),
        }
    }
    #[derive(Clone, Debug)]
    struct Filter {
        cutoff: Param,
        resonance: Param,
        kind: u8,
        keytrack: f32,
        keycenter: f32,
        veltrack: f32,
    }
    impl Filter {
        fn compile(o: &Ops, n: usize, c: &BTreeMap<u16, Vec<f32>>) -> Result<Option<Self>, String> {
            let suffix = if n == 0 { "" } else { "2" };
            let ck = format!("cutoff{suffix}");
            if !o
                .keys()
                .any(|k| k == &ck || k.starts_with(&format!("{ck}_")))
            {
                return Ok(None);
            }
            let fk = if n == 0 { "fil_type" } else { "fil2_type" };
            let kind = match o.get(fk).map(String::as_str).unwrap_or("lpf_2p") {
                "lpf_1p" => 0,
                "hpf_1p" => 1,
                "lpf_2p" => 2,
                "hpf_2p" => 3,
                "bpf_2p" => 4,
                "brf_2p" => 5,
                "lpf_4p" => 6,
                "lpf_6p" => 7,
                x => return Err(format!("{fk}: unsupported filter {x}")),
            };
            Ok(Some(Self {
                cutoff: Param::compile(o, &ck, 20000., c)?,
                resonance: Param::compile(o, &format!("resonance{suffix}"), 0., c)?,
                kind,
                keytrack: if n == 0 {
                    number(o, "fil_keytrack", 0.)?
                } else {
                    0.
                },
                keycenter: key_number(o, "fil_keycenter", 60.)?,
                veltrack: if n == 0 {
                    number(o, "fil_veltrack", 0.)?
                } else {
                    0.
                },
            }))
        }
    }
    #[derive(Clone, Debug)]
    struct Eq {
        freq: Param,
        bw: Param,
        gain: Param,
    }
    state!(
        pub(super) struct Biquad {
            z: [[f32; 2]; 2],
            coefficient_key: [u32; 5],
            coefficients: ([f32; 3], [f32; 2]),
            coefficient_valid: bool,
        }
    );

    impl Biquad {
        fn store_process(
            &mut self,
            x: [f32; 2],
            key: [u32; 5],
            b: [f32; 3],
            a: [f32; 2],
        ) -> [f32; 2] {
            self.coefficient_key = key;
            self.coefficients = (b, a);
            self.coefficient_valid = true;
            self.process(x, b, a)
        }
        fn process(&mut self, x: [f32; 2], b: [f32; 3], a: [f32; 2]) -> [f32; 2] {
            std::array::from_fn(|i| {
                let y = b[0] * x[i] + self.z[i][0];
                self.z[i][0] = b[1] * x[i] - a[0] * y + self.z[i][1];
                self.z[i][1] = b[2] * x[i] - a[1] * y;
                if y.abs() < 1e-30 { 0. } else { y }
            })
        }
        fn filter(&mut self, x: [f32; 2], kind: u8, f: f32, r: f32, rate: f32) -> [f32; 2] {
            let key = [0, kind as u32, f.to_bits(), r.to_bits(), rate.to_bits()];
            if self.coefficient_valid && self.coefficient_key == key {
                return self.process(x, self.coefficients.0, self.coefficients.1);
            }
            let f = f.clamp(1., (rate * 0.49).max(1.));
            if kind < 2 {
                let a = (-TAU * f / rate).exp();
                let b = if kind == 0 {
                    [1. - a, 0., 0.]
                } else {
                    [(1. + a) * 0.5, -(1. + a) * 0.5, 0.]
                };
                return self.store_process(x, key, b, [-a, 0.]);
            }
            let w = TAU * f / rate;
            let cs = w.cos();
            let alpha = w.sin() / (2. * (db(r.clamp(0., 40.))));
            let inv = 1. / (1. + alpha);
            let b = match kind {
                2 => [(1. - cs) * 0.5, 1. - cs, (1. - cs) * 0.5],
                3 => [(1. + cs) * 0.5, -(1. + cs), (1. + cs) * 0.5],
                4 => [alpha, 0., -alpha],
                5 => [1., -2. * cs, 1.],
                _ => unreachable!(),
            };
            self.store_process(
                x,
                key,
                b.map(|v| v * inv),
                [-2. * cs * inv, (1. - alpha) * inv],
            )
        }
        fn eq(&mut self, x: [f32; 2], f: f32, bw: f32, g: f32, rate: f32) -> [f32; 2] {
            if g.abs() < 1e-6 {
                return x;
            }
            let key = [1, f.to_bits(), bw.to_bits(), g.to_bits(), rate.to_bits()];
            if self.coefficient_valid && self.coefficient_key == key {
                return self.process(x, self.coefficients.0, self.coefficients.1);
            }
            let w = TAU * f.clamp(1., (rate * 0.49).max(1.)) / rate;
            let sn = w.sin();
            let cs = w.cos();
            let a = 10f32.powf(g / 40.);
            let alpha = sn * ((2f32.ln() / 2.) * bw.clamp(0.01, 16.) * w / sn).sinh();
            let inv = 1. / (1. + alpha / a);
            self.store_process(
                x,
                key,
                [
                    (1. + alpha * a) * inv,
                    -2. * cs * inv,
                    (1. - alpha * a) * inv,
                ],
                [-2. * cs * inv, (1. - alpha / a) * inv],
            )
        }
    }

    // ARIA variables: https://sfzformat.com/opcodes/varNN_mod/.
    // mult combines normalized shaped sources by product; add combines by sum.
    #[derive(Clone, Debug)]
    struct Variable {
        sources: Param,
        mult: bool,
        cutoff: f32,
    }
    impl Variable {
        fn compile(o: &Ops, p: &str, c: &BTreeMap<u16, Vec<f32>>) -> Result<Self, String> {
            let mult = match o
                .get(&format!("{p}_mod"))
                .map(String::as_str)
                .unwrap_or("add")
            {
                "mult" => true,
                "add" => false,
                x => return Err(format!("{p}_mod: unsupported method {x}")),
            };
            let sources = Param::compile(o, p, 0., c)?;
            for r in &sources.routes {
                if !(0. ..=1.).contains(&r.amount) {
                    return Err(format!("{p}_oncc{}: source depth must be 0..1", r.cc));
                }
            }
            Ok(Self {
                sources,
                mult,
                cutoff: number(o, &format!("{p}_cutoff"), 0.)?,
            })
        }
        fn value(&self, cc: &impl std::ops::Index<usize, Output = f32>) -> f32 {
            let vals = self.sources.routes.iter().map(|r| {
                r.amount
                    * if r.raw {
                        cc[r.cc]
                    } else {
                        lookup(&r.curve, cc[r.cc])
                    }
            });
            if self.mult {
                vals.product()
            } else {
                vals.sum()
            }
        }
    }
    #[derive(Clone, Debug)]
    struct Fade {
        source: usize,
        lo: f32,
        hi: f32,
        out: bool,
        power: bool,
    }
    impl Fade {
        fn gain(
            &self,
            key: u8,
            velocity: f32,
            cc: &impl std::ops::Index<usize, Output = f32>,
        ) -> f32 {
            let x = match self.source {
                144 => key as f32,
                145 => velocity * 127.,
                n => cc[n] * 127.,
            };
            let p = if self.hi == self.lo {
                if x >= self.hi { 1. } else { 0. }
            } else {
                ((x - self.lo) / (self.hi - self.lo)).clamp(0., 1.)
            };
            let p = if self.out { 1. - p } else { p };
            if self.power { p.sqrt() } else { p }
        }
    }
    fn compile_fades(o: &Ops) -> Result<Vec<Fade>, String> {
        let mut result = Vec::new();
        for (source, suffix, curve) in [(144, "key", "xf_keycurve"), (145, "vel", "xf_velcurve")]
            .into_iter()
            .chain((0..128).map(|n| (n, "cc", "xf_cccurve")))
        {
            let power = match o.get(curve).map(String::as_str).unwrap_or("power") {
                "power" => true,
                "gain" => false,
                x => return Err(format!("{curve}: unknown fade curve {x}")),
            };
            for (out, p) in [(false, "xfin"), (true, "xfout")] {
                let tail = if suffix == "cc" {
                    format!("cc{source}")
                } else {
                    suffix.to_string()
                };
                let low = format!("{p}_lo{tail}");
                let high = format!("{p}_hi{tail}");
                if !o.contains_key(&low) && !o.contains_key(&high) {
                    continue;
                }
                let lo = if suffix == "key" {
                    key_number(o, &low, 0.)?
                } else {
                    number(o, &low, 0.)?
                };
                let hi = if suffix == "key" {
                    key_number(o, &high, 127.)?
                } else {
                    number(o, &high, 127.)?
                };
                if !(0. ..=127.).contains(&lo) || !(lo..=127.).contains(&hi) {
                    return Err(format!("{low}/{high}: invalid fade range"));
                }
                result.push(Fade {
                    source,
                    lo,
                    hi,
                    out,
                    power,
                });
            }
        }
        Ok(result)
    }
    fn canonical_modulation(k: &str) -> String {
        if let Some(rest) = k.strip_prefix("lfo")
            && let Some((n, f)) = rest.split_once('_')
            && let Ok(n) = n.parse::<usize>()
        {
            let field = if let Some(rest) = f.strip_prefix("freq_lfo") {
                let (src, tail) = rest
                    .split_once('_')
                    .map(|(a, b)| (a, format!("_{b}")))
                    .unwrap_or((rest, String::new()));
                if let Ok(src) = src.parse::<usize>() {
                    format!("freq_lfo{src:02}{tail}")
                } else {
                    f.to_string()
                }
            } else {
                f.to_string()
            };
            return format!("lfo{n:02}_{field}");
        }
        k.to_string()
    }
    // Corpus numbered envelopes use at most three points; the public bound is eight.
    // Bounds are preparation errors, never callback-time resizing.
    #[derive(Clone, Debug)]
    struct MultiEg {
        index: usize,
        time: Vec<Param>,
        level: Vec<Param>,
        curves: Vec<[f32; 128]>,
        sustain: usize,
        pitch: Param,
    }
    state!(
        pub(super) struct MultiState {
            point: usize,
            elapsed: f64,
            origin: f32,
            value: f32,
            initialized: bool,
            released: bool,
            release_started: bool,
        }
    );

    fn eg_name(k: &str) -> Option<(usize, &str)> {
        let k = k.strip_prefix("eg")?;
        let (n, field) = k.split_once('_')?;
        let n = n.parse::<usize>().ok()?;
        if !(1..=32).contains(&n) {
            return None;
        }
        Some((n - 1, field))
    }
    impl MultiEg {
        fn compile(index: usize, o: &Ops, c: &BTreeMap<u16, Vec<f32>>) -> Result<Self, String> {
            let p = format!("eg{}_", index + 1);
            let mut count = 1;
            for k in o.keys() {
                if let Some((n, f)) = eg_name(k) {
                    if n != index {
                        continue;
                    }
                    let field = f.split('_').next().unwrap();
                    for stem in ["time", "level", "curve"] {
                        if let Some(i) = field
                            .strip_prefix(stem)
                            .and_then(|x| x.parse::<usize>().ok())
                        {
                            if i >= 8 {
                                return Err(format!(
                                    "{k}: envelope point exceeds supported bound 7"
                                ));
                            }
                            count = count.max(i + 1);
                        }
                    }
                }
            }
            let mut time = Vec::new();
            let mut level = Vec::new();
            let mut curves = Vec::new();
            for i in 0..count {
                time.push(Param::compile(o, &format!("{p}time{i}"), 0., c)?);
                level.push(Param::compile(o, &format!("{p}level{i}"), 0., c)?);
                let curve = number(o, &format!("{p}curve{i}"), 0.)?;
                if curve.fract() != 0. || !(0. ..=255.).contains(&curve) {
                    return Err(format!("{p}curve{i}: invalid curve index"));
                }
                curves.push(curve_table(curve as u16, c)?);
            }
            let sustain = number(o, &format!("{p}sustain"), (count - 1) as f32)?;
            if sustain.fract() != 0. || sustain < 0. || sustain >= count as f32 {
                return Err(format!("{p}sustain: invalid point"));
            }
            Ok(Self {
                index,
                time,
                level,
                curves,
                sustain: sustain as usize,
                pitch: Param::compile(o, &format!("{p}pitch"), 0., c)?,
            })
        }
        fn step(
            &self,
            s: &mut MultiState,
            cc: &impl std::ops::Index<usize, Output = f32>,
            rate: f64,
        ) -> f32 {
            if !s.initialized {
                s.value = self.level[0].get(cc).clamp(-1., 1.);
                s.origin = s.value;
                s.point = 0;
                s.initialized = true;
            }
            if s.released && !s.release_started {
                s.release_started = true;
                s.point = self.sustain + 1;
                s.elapsed = 0.;
                s.origin = s.value;
            }
            for _ in 0..8 {
                if s.point >= self.time.len() {
                    return s.value;
                }
                if s.point == self.sustain && !s.released {
                    // sustain after arriving, not before the preceding segment
                    if s.elapsed >= self.time[s.point].get(cc).max(0.) as f64 {
                        return s.value;
                    }
                }
                let duration = self.time[s.point].get(cc).max(0.) as f64;
                if s.elapsed + 1e-9 >= duration {
                    s.value = self.level[s.point].get(cc).clamp(-1., 1.);
                    if s.point == self.sustain && !s.released {
                        return s.value;
                    }
                    s.origin = s.value;
                    s.point += 1;
                    s.elapsed = 0.;
                    continue;
                }
                s.elapsed = (s.elapsed + 1. / rate).min(duration);
                let p = lookup(&self.curves[s.point], (s.elapsed / duration) as f32);
                s.value = s.origin + (self.level[s.point].get(cc).clamp(-1., 1.) - s.origin) * p;
                return s.value;
            }
            s.value
        }
    }
    /// Immutable, prepared region DSP. Sharing this data does not copy curves per voice.
    #[derive(Clone, Debug)]
    pub struct RegionDsp {
        legacy_velocity: bool,
        position: f32,
        volume: Param,
        scope_volume: f32,
        scope_tune: f32,
        pitch: Param,
        amplitude: Param,
        pan: Param,
        width: Param,
        velocity_curve: [f32; 128],
        implicit_gain: [bool; 2],
        veltrack: Param,
        pitch_veltrack: Param,
        keytrack: f32,
        keycenter: f32,
        envelopes: [Envelope; 3],
        envelope_active: [bool; 3],
        constant_pitch: Option<f32>,
        multi: Vec<MultiEg>,
        lfos: [Lfo; 6],
        lfo_order: Vec<usize>,
        lfo_active: Vec<usize>,
        variables: [Variable; 2],
        fades: Vec<Fade>,
        filters: [Option<Filter>; 2],
        eqs: [Eq; 3],
    }
    impl RegionDsp {
        pub fn compile_with_curves(o: &Ops, c: &BTreeMap<u16, Vec<f32>>) -> Result<Self, String> {
            let mut normalized = o.clone();
            for (k, v) in o {
                if let Some((i, f)) = eg_name(k) {
                    let canonical = format!("eg{}_{f}", i + 1);
                    if canonical != *k {
                        if normalized.get(&canonical).is_some_and(|other| other != v) {
                            return Err(format!("{k}: conflicting numbered envelope alias"));
                        }
                        normalized.insert(canonical, v.clone());
                    }
                }
            }
            let mut aliases = BTreeMap::new();
            for (k, v) in &normalized {
                let canonical = canonical_modulation(k);
                if aliases
                    .insert(canonical.clone(), v.clone())
                    .is_some_and(|old| old != *v)
                {
                    return Err(format!("{k}: conflicting LFO alias"));
                }
            }
            let mut resolved = aliases.clone();
            for (k, v) in &aliases {
                let canonical = k
                    .strip_prefix("gain_cc")
                    .map(|cc| format!("volume_cc{cc}"))
                    .or_else(|| k.strip_prefix("tune_").map(|f| format!("pitch_{f}")));
                if let Some(canonical) = canonical {
                    if resolved.get(&canonical).is_some_and(|old| old != v) {
                        return Err(format!("{k}: conflicting modulation alias"));
                    }
                    resolved.insert(canonical, v.clone());
                }
            }
            let o = &resolved;
            let mut velocity_curve = std::array::from_fn(|i| (i as f32 / 127.).powi(2));
            let mut anchors = BTreeMap::new();
            anchors.insert(0, 0.);
            anchors.insert(127, 1.);
            let mut custom = false;
            for (k, v) in o {
                if let Some(i) = k
                    .strip_prefix("amp_velcurve_")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    if i > 127 {
                        return Err(format!("{k}: invalid velocity"));
                    }
                    let v = parse_num(k, v)?;
                    if !(0. ..=1.).contains(&v) {
                        return Err(format!("{k}: expected 0..1"));
                    }
                    anchors.insert(i, v);
                    custom = true;
                }
            }
            if custom {
                let a: Vec<_> = anchors.into_iter().collect();
                for pair in a.windows(2) {
                    let ((i, x), (j, y)) = (pair[0], pair[1]);
                    for (n, out) in velocity_curve.iter_mut().enumerate().take(j + 1).skip(i) {
                        *out = x + (y - x) * (n - i) as f32 / (j - i) as f32;
                    }
                }
            }
            let mut lfos = [
                Lfo::compile(o, "lfo01", c, false)?,
                Lfo::compile(o, "lfo02", c, false)?,
                Lfo::compile(o, "lfo03", c, false)?,
                Lfo::compile(o, "pitchlfo", c, true)?,
                Lfo::compile(o, "amplfo", c, true)?,
                Lfo::compile(o, "fillfo", c, true)?,
            ];
            // SFZ lfoN_freq_lfoX names SOURCE N and TARGET X. See
            // https://sfzformat.com/tutorials/vibrato/ ("Affect rate of other LFO").
            // Store incoming routes on each target for current-sample evaluation.
            // Sforzando DC clock probes confirm additive Hz at corpus depth 1.
            let outgoing: [Vec<(usize, Param)>; 6] =
                std::array::from_fn(|i| std::mem::take(&mut lfos[i].cross));
            for (source, targets) in outgoing.into_iter().enumerate() {
                for (target, depth) in targets {
                    lfos[target].cross.push((source, depth));
                }
            }
            // Current-sample acyclic evaluation; source precedes destination. Cyclic
            // frequency modulation has no verified semantics and is rejected.
            let mut lfo_order = [0; 6];
            let mut ready = [false; 6];
            for slot in &mut lfo_order {
                let Some(i) =
                    (0..6).find(|&i| !ready[i] && lfos[i].cross.iter().all(|(src, _)| ready[*src]))
                else {
                    return Err("LFO frequency modulation cycle".into());
                };
                *slot = i;
                ready[i] = true;
            }
            let lfo_order = lfo_order
                .into_iter()
                .filter(|&i| {
                    lfos[i].enabled
                        || lfos
                            .iter()
                            .any(|l| l.cross.iter().any(|(src, _)| *src == i))
                })
                .collect();
            let variables = [
                Variable::compile(o, "var01", c)?,
                Variable::compile(o, "var02", c)?,
            ];
            let fades = compile_fades(o)?;
            let mut multi = Vec::new();
            for n in 0..32 {
                if o.keys().any(|k| eg_name(k).is_some_and(|(i, _)| i == n)) {
                    multi.push(MultiEg::compile(n, o, c)?);
                }
            }
            let mut eqs = Vec::new();
            for n in 1..=3 {
                eqs.push(Eq {
                    freq: Param::compile(o, &format!("eq{n}_freq"), [50., 500., 5000.][n - 1], c)?,
                    bw: Param::compile(o, &format!("eq{n}_bw"), 1., c)?,
                    gain: Param::compile(o, &format!("eq{n}_gain"), 0., c)?,
                });
            }
            let amplitude = Param::compile(o, "amplitude", 100., c)?;
            let implicit_gain = [
                !amplitude.routes.iter().any(|r| r.cc == 7),
                !amplitude.routes.iter().any(|r| r.cc == 11),
            ];
            let mut pitch = Param::compile(o, "pitch", 0., c)?;
            if let Some(tune) = o.get("tune") {
                if o.get("pitch").is_some_and(|p| p != tune) {
                    return Err("pitch/tune aliases require ordered source normalization".into());
                }
                pitch.base = 0.;
            }
            let envelopes = [
                Envelope::compile(o, "ampeg", c)?,
                Envelope::compile(o, "pitcheg", c)?,
                Envelope::compile(o, "fileg", c)?,
            ];
            let envelope_active = [
                true,
                envelopes[1].depth.base != 0. || !envelopes[1].depth.routes.is_empty(),
                envelopes[2].depth.base != 0. || !envelopes[2].depth.routes.is_empty(),
            ];
            let constant_pitch = if pitch.routes.is_empty()
                && multi.is_empty()
                && !envelope_active[1]
                && lfos
                    .iter()
                    .all(|l| l.pitch.base == 0. && l.pitch.routes.is_empty())
                && !o.keys().any(|k| k.starts_with("pitch_veltrack"))
            {
                Some(
                    number(o, "global_tune", 0.)?
                        + number(o, "master_tune", 0.)?
                        + number(o, "group_tune", 0.)?
                        + pitch.base,
                )
            } else {
                None
            };
            Ok(Self {
                legacy_velocity: !o.keys().any(|s| s.starts_with("amp_vel")),
                position: number(o, "position", 0.)?.clamp(-100., 100.) / 100.,
                envelope_active,
                constant_pitch,
                scope_volume: number(o, "global_volume", 0.)?
                    + number(o, "master_volume", 0.)?
                    + number(o, "group_volume", 0.)?,
                scope_tune: number(o, "global_tune", 0.)?
                    + number(o, "master_tune", 0.)?
                    + number(o, "group_tune", 0.)?,
                pitch,
                implicit_gain,
                volume: Param::compile(o, "volume", 0., c)?,
                amplitude,
                pan: Param::compile(o, "pan", 0., c)?,
                width: Param::compile(o, "width", 100., c)?,
                velocity_curve,
                veltrack: Param::compile(o, "amp_veltrack", 100., c)?,
                pitch_veltrack: Param::compile(o, "pitch_veltrack", 0., c)?,
                keytrack: number(o, "amp_keytrack", 0.)?,
                keycenter: key_number(o, "amp_keycenter", 60.)?,
                multi,
                envelopes,
                lfo_active: (0..lfos.len()).filter(|&i| lfos[i].enabled).collect(),
                lfos,
                lfo_order,
                variables,
                fades,
                filters: [Filter::compile(o, 0, c)?, Filter::compile(o, 1, c)?],
                eqs: eqs.try_into().unwrap(),
            })
        }
        pub fn start(&self, note: u8, velocity: f32, sample_rate: f64) -> VoiceDsp {
            VoiceDsp {
                legacy: false,
                note,

                vel: velocity,
                rate: sample_rate.max(1.),
                time: 0.,
                env: [EnvState::default(); 3],
                phases: [0.; 6],
                lfo_values: [0.; 6],
                filters: [Biquad::default(); 6],
                filter_hz_cache: [None; 2],
                controller_cache: ControllerCache::default(),
                eqs: [Biquad::default(); 3],
                initialized: false,
                velocity_gain: 1.,
                pitch_velocity: 0.,
                volume_cache: (f32::NAN, 0.),
                pan_cache: (f32::NAN, [0.; 2]),
                timed_release: None,
                virtual_sources: [0.; 16],
                note_brightness: None,
                multi: [MultiState::default(); 32],
            }
        }
    }
    state!(
        pub(super) struct LfoControl {
            freq: f32,
            delay: f32,
            fade: f32,
            volume: f32,
            pitch: f32,
            cutoff: f32,
            eq_freq: [f32; 3],
            eq_gain: [f32; 3],
            cross: [f32; 3],
        }
    );

    state!(
        pub(super) struct ControllerCache {
            generation: Option<u64>,
            volume: f32,
            amplitude: f32,
            width: f32,
            pan: f32,
            implicit_gain: [f32; 2],
            fade: f32,
            lfos: [LfoControl; 6],
            filter_route: [f32; 2],
            resonance: [f32; 2],
            eqs: [[f32; 3]; 3],
            filter_env_depth: f32,
            pitch: f32,
            pitch_env_depth: f32,
            multi_pitch: [f32; 32],
            eq_active: [bool; 3],
            volume_modulated: bool,
            filter_modulated: bool,
            pitch_modulated: bool,
        }
    );

    state!(
        pub(super) struct TimedRelease {
            value: f64,
            multiplier: f64,
            fade_step: f64,
        }
    );

    impl TimedRelease {
        fn next(&mut self, rate: f64) -> f32 {
            if self.fade_step == 0. {
                let next = self.value * self.multiplier;
                if next > 1e-4 {
                    self.value = next;
                    return next as f32;
                }
                // sfizz finishes its exponential release with a 50 ms linear
                // transition below -80 dB, rather than truncating at off_time.
                self.fade_step = self.value.max(1e-4) / (rate * 0.05);
            }
            self.value = (self.value - self.fade_step).max(0.);
            self.value as f32
        }
    }

    // Fixed-size callback state. `start`, `next`, release and expression use no heap.
    state!(
        pub(super) struct VoiceDsp {
            legacy: bool,
            note: u8,
            vel: f32,
            rate: f64,
            time: f64,
            env: [EnvState; 3],
            phases: [f64; 6],
            lfo_values: [f32; 6],
            filters: [Biquad; 6],
            filter_hz_cache: [Option<(u32, f32)>; 2],
            controller_cache: ControllerCache,
            eqs: [Biquad; 3],
            initialized: bool,
            velocity_gain: f32,
            pitch_velocity: f32,
            volume_cache: (f32, f32),
            pan_cache: (f32, [f32; 2]),
            timed_release: Option<TimedRelease>,
            virtual_sources: [f32; 16],
            note_brightness: Option<f32>,
            multi: [MultiState; 32],
        }
    );

    impl VoiceDsp {
        pub(super) fn note_controller(&mut self, controller: u8, value: f32) {
            let value = value.is_finite().then(|| value.clamp(0., 1.));
            if controller == 74 {
                self.note_brightness = value;
            } else {
                self.virtual_sources[1] = value.unwrap_or(0.);
            }
            self.controller_cache.generation = None;
        }

        // Controller changes are rare compared with sample ticks. Keep preparation
        // of this fixed-size snapshot out of the voice's hot instruction path.
        #[cold]
        #[inline(never)]
        fn refresh_controller_cache(
            d: &RegionDsp,
            note: u8,
            velocity: f32,
            pitch_velocity: f32,
            cc: &impl std::ops::Index<usize, Output = f32>,
            generation: Option<u64>,
        ) -> ControllerCache {
            ControllerCache {
                generation,
                eq_active: std::array::from_fn(|i| {
                    d.eqs[i].gain.get(cc).abs() >= 1e-6
                        || d.lfo_active
                            .iter()
                            .any(|&j| d.lfos[j].eq_gain[i].get(cc) != 0.)
                }),
                volume_modulated: d.lfo_active.iter().any(|&i| d.lfos[i].volume.get(cc) != 0.),
                filter_modulated: d.lfo_active.iter().any(|&i| d.lfos[i].cutoff.get(cc) != 0.),
                pitch_modulated: d.lfo_active.iter().any(|&i| d.lfos[i].pitch.get(cc) != 0.),
                lfos: std::array::from_fn(|i| {
                    let l = &d.lfos[i];
                    LfoControl {
                        freq: l.freq.get(cc),
                        delay: l.delay.get(cc),
                        fade: l.fade.get(cc),
                        volume: l.volume.get(cc),
                        pitch: l.pitch.get(cc),
                        cutoff: l.cutoff.get(cc),
                        eq_freq: std::array::from_fn(|j| l.eq_freq[j].get(cc)),
                        eq_gain: std::array::from_fn(|j| l.eq_gain[j].get(cc)),
                        cross: std::array::from_fn(|j| {
                            l.cross.get(j).map(|(_, p)| p.get(cc)).unwrap_or(0.)
                        }),
                    }
                }),
                filter_route: std::array::from_fn(|i| {
                    d.filters[i]
                        .as_ref()
                        .map(|f| {
                            f.cutoff.get(cc) - f.cutoff.base
                                + if i == 0 {
                                    d.variables
                                        .iter()
                                        .map(|v| v.value(cc) * v.cutoff)
                                        .sum::<f32>()
                                } else {
                                    0.
                                }
                        })
                        .unwrap_or(0.)
                }),
                resonance: std::array::from_fn(|i| {
                    d.filters[i]
                        .as_ref()
                        .map(|f| f.resonance.get(cc))
                        .unwrap_or(0.)
                }),
                eqs: std::array::from_fn(|i| {
                    [
                        d.eqs[i].freq.get(cc),
                        d.eqs[i].bw.get(cc),
                        d.eqs[i].gain.get(cc),
                    ]
                }),
                filter_env_depth: d.envelopes[2].depth.get(cc),
                pitch: d.scope_tune + d.pitch.get(cc) + pitch_velocity,
                pitch_env_depth: d.envelopes[1].depth.get(cc),
                multi_pitch: {
                    let mut depths = [0.; 32];
                    for e in &d.multi {
                        depths[e.index] = e.pitch.get(cc);
                    }
                    depths
                },
                volume: d.scope_volume
                    + d.volume.get(cc)
                    + (note as f32 - d.keycenter) * d.keytrack,
                amplitude: d.amplitude.product(cc),
                width: d.width.get(cc).clamp(-100., 100.),
                pan: d.pan.get(cc).clamp(-100., 100.),
                implicit_gain: std::array::from_fn(|i| {
                    if d.implicit_gain[i] {
                        cc[if i == 0 { 7 } else { 11 }].clamp(0., 1.).powi(2)
                    } else {
                        1.
                    }
                }),
                fade: d
                    .fades
                    .iter()
                    .map(|f| f.gain(note, velocity, cc))
                    .product::<f32>(),
            }
        }
        /// Capture note-on controls at the event boundary without advancing time.
        /// Hosts must call this immediately after `start`; lazy initialization in
        /// `next` exists for isolated DSP use, not event ordering inside a callback.
        /// Repeated calls preserve a restored voice's existing latched state.
        pub fn latch(&mut self, d: &RegionDsp, cc: &[f32; 128], virtual_sources: &[f32; 16]) {
            self.virtual_sources = *virtual_sources;
            self.controller_cache.generation = None;
            if self.initialized {
                return;
            }
            let sources = ControllerSources {
                physical: cc,
                virtual_sources: &self.virtual_sources,
                note_brightness: self.note_brightness.as_ref(),
            };
            let cc = &sources;
            let tracking = d.veltrack.get(cc) / 100.;
            let curve = lookup(&d.velocity_curve, self.vel);
            self.velocity_gain = if tracking < 0. {
                tracking.abs() * (1. - curve)
            } else {
                1. - tracking * (1. - curve)
            };
            if self.legacy && d.legacy_velocity {
                self.velocity_gain = self.vel;
            }
            self.pitch_velocity = self.vel * d.pitch_veltrack.get(cc);
            for (s, e) in self.env.iter_mut().zip(&d.envelopes) {
                s.latch(e, cc, self.vel);
            }
            for &i in &d.lfo_order {
                self.phases[i] = d.lfos[i].phase.get(cc) as f64;
            }
            for e in &d.multi {
                let s = &mut self.multi[e.index];
                s.value = e.level[0].get(cc).clamp(-1., 1.);
                s.origin = s.value;
                s.initialized = true;
            }
            self.initialized = true;
        }
        /// Controller-triggered regions retain event strength for tracking envelopes,
        /// filters and pitch, but SFZ amp_veltrack applies only to note-on velocity.
        pub fn latch_controller_trigger(
            &mut self,
            d: &RegionDsp,
            cc: &[f32; 128],
            virtual_sources: &[f32; 16],
        ) {
            self.latch(d, cc, virtual_sources);
            self.velocity_gain = 1.;
        }

        pub(super) fn legacy(&mut self, legacy: bool) {
            self.legacy = legacy;
        }
        /// Starts the amplitude envelope at its sustain level (see [`EnvState::skip_attack`]);
        /// for a note joined from a slur. Call after [`Self::latch`].
        pub(super) fn skip_attack(&mut self) {
            self.env[0].skip_attack();
        }
        pub fn release(&mut self) {
            for e in &mut self.env {
                e.release();
            }
            for s in &mut self.multi {
                s.released = true;
            }
        }
        pub fn release_timed(&mut self, multiplier: f64) {
            // Subsequent group chokes and key releases must not restart the fade.
            if self.timed_release.is_some() {
                return;
            }
            self.release();
            self.timed_release = Some(TimedRelease {
                value: self.env[0].value as f64,
                multiplier,
                fade_step: 0.,
            });
        }

        pub fn finished(&self) -> bool {
            self.env[0].stage == 6
        }
        pub fn pitch_cents_with_generation(
            &self,
            d: &RegionDsp,
            cc: &[f32; 128],
            generation: u64,
        ) -> f32 {
            if let Some(pitch) = d.constant_pitch {
                return pitch;
            }
            if self.controller_cache.generation != Some(generation) || !self.initialized {
                // CC events occur before next() refreshes coefficients: evaluate the
                // new controller depths against the original previous-frame state.
                return self.pitch_cents(d, cc);
            }
            let cached = &self.controller_cache;
            cached.pitch
                + d.multi
                    .iter()
                    .map(|e| self.multi[e.index].value * cached.multi_pitch[e.index])
                    .sum::<f32>()
                + self.env[1].value * cached.pitch_env_depth
                + if cached.pitch_modulated {
                    d.lfo_active
                        .iter()
                        .map(|&j| self.lfo_values[j] * cached.lfos[j].pitch)
                        .sum::<f32>()
                } else {
                    0.
                }
        }
        pub fn pitch_cents(&self, d: &RegionDsp, cc: &[f32; 128]) -> f32 {
            if let Some(pitch) = d.constant_pitch {
                return pitch;
            }
            let sources = ControllerSources {
                physical: cc,
                virtual_sources: &self.virtual_sources,
                note_brightness: self.note_brightness.as_ref(),
            };
            let cc = &sources;
            d.scope_tune
                + d.pitch.get(cc)
                + if self.initialized {
                    self.pitch_velocity
                } else {
                    self.vel * d.pitch_veltrack.get(cc)
                }
                + d.multi
                    .iter()
                    .map(|e| self.multi[e.index].value * e.pitch.get(cc))
                    .sum::<f32>()
                + self.env[1].value * d.envelopes[1].depth.get(cc)
                + d.lfo_active
                    .iter()
                    .map(|&j| self.lfo_values[j] * d.lfos[j].pitch.get(cc))
                    .sum::<f32>()
        }

        pub fn next_with_generation(
            &mut self,
            d: &RegionDsp,
            input: [f32; 2],
            cc: &[f32; 128],
            _pitch_expression: f32,
            gain_expression: f32,
            generation: u64,
        ) -> [f32; 2] {
            self.next_inner(d, input, cc, gain_expression, Some(generation))
        }
        fn next_inner(
            &mut self,
            d: &RegionDsp,
            mut input: [f32; 2],
            cc: &[f32; 128],
            gain_expression: f32,
            generation: Option<u64>,
        ) -> [f32; 2] {
            if !self.initialized {
                let virtual_sources = self.virtual_sources;
                self.latch(d, cc, &virtual_sources);
            }
            let sources = ControllerSources {
                physical: cc,
                virtual_sources: &self.virtual_sources,
                note_brightness: self.note_brightness.as_ref(),
            };
            let cc = &sources;
            let controls_changed =
                generation.is_none() || self.controller_cache.generation != generation;
            if controls_changed {
                self.controller_cache = Self::refresh_controller_cache(
                    d,
                    self.note,
                    self.vel,
                    self.pitch_velocity,
                    cc,
                    generation,
                );
            }

            let cached = &self.controller_cache;
            let mut env = [0.; 3];
            for (i, e) in d.envelopes.iter().enumerate() {
                if i == 0
                    && let Some(release) = &mut self.timed_release
                {
                    env[0] = release.next(self.rate);
                    self.env[0].value = env[0];
                    if env[0] == 0. {
                        self.env[0].stage = 6;
                    }
                    continue;
                }
                if d.envelope_active[i] {
                    env[i] = self.env[i].step(e, cc, self.vel, self.rate, controls_changed);
                }
            }
            for e in &d.multi {
                e.step(&mut self.multi[e.index], cc, self.rate);
            }
            for &i in &d.lfo_order {
                let l = &d.lfos[i];
                let t = self.time - cached.lfos[i].delay.max(0.) as f64;
                let fade = cached.lfos[i].fade.max(0.) as f64;
                let strength = if t < 0. {
                    0.
                } else if fade > 0. {
                    (t / fade).min(1.) as f32
                } else {
                    1.
                };
                let mut value = wave(l.wave, self.phases[i]);
                if let Some((w, ratio, scale, offset)) = l.secondary {
                    value += scale * wave(w, self.phases[i] * ratio as f64 + offset as f64);
                }
                self.lfo_values[i] = value * strength;
                if t >= 0. {
                    self.phases[i] += (cached.lfos[i].freq
                        + l.cross
                            .iter()
                            .enumerate()
                            .map(|(k, (src, _))| self.lfo_values[*src] * cached.lfos[i].cross[k])
                            .sum::<f32>())
                    .max(0.) as f64
                        / self.rate;
                }
            }
            let volume = cached.volume
                + if cached.volume_modulated {
                    d.lfo_active
                        .iter()
                        .map(|&j| self.lfo_values[j] * cached.lfos[j].volume)
                        .sum::<f32>()
                } else {
                    0.
                };
            if self.volume_cache.0.to_bits() != volume.to_bits() {
                self.volume_cache = (volume, db(volume));
            }
            let gain = self.volume_cache.1 * cached.amplitude / 100.
                * self.velocity_gain
                * env[0]
                * gain_expression
                * cached.implicit_gain[0]
                * cached.implicit_gain[1]
                * cached.fade;
            let mid = (input[0] + input[1]) * 0.5;
            let side = (input[0] - input[1]) * 0.5 * cached.width / 100.;
            input = [mid + side, mid - side];
            if d.position > 0. {
                input[1] += input[0] * d.position;
                input[0] *= 1. - d.position;
            } else if d.position < 0. {
                input[0] -= input[1] * d.position;
                input[1] *= 1. + d.position;
            }
            let pan = cached.pan / 100.;
            if self.pan_cache.0.to_bits() != pan.to_bits() {
                self.pan_cache = (
                    pan,
                    if self.legacy {
                        [(1. - pan.max(0.)), 1. + pan.min(0.)]
                    } else {
                        [(1. - pan).max(0.).sqrt(), (1. + pan).max(0.).sqrt()]
                    },
                );
            }
            input[0] *= self.pan_cache.1[0] * gain;
            input[1] *= self.pan_cache.1[1] * gain;
            for (i, f) in d.filters.iter().enumerate() {
                if let Some(f) = f {
                    // The existing coefficients remain exact between controller
                    // epochs when no running envelope/LFO changes this cutoff.
                    // Dirty epochs and dynamic cutoffs retain the complete path.
                    if f.kind < 6
                        && !controls_changed
                        && !(i == 0 && (cached.filter_env_depth != 0. || cached.filter_modulated))
                        && self.filters[i].coefficient_valid
                    {
                        let (b, a) = self.filters[i].coefficients;
                        input = self.filters[i].process(input, b, a);
                        continue;
                    }
                    let cents = (self.note as f32 - f.keycenter) * f.keytrack
                        + self.vel * f.veltrack
                        + if i == 0 {
                            env[2] * cached.filter_env_depth
                                + if cached.filter_modulated {
                                    d.lfo_active
                                        .iter()
                                        .map(|&j| self.lfo_values[j] * cached.lfos[j].cutoff)
                                        .sum::<f32>()
                                } else {
                                    0.
                                }
                        } else {
                            0.
                        };
                    // Cutoff CC amounts are cents, whereas the base cutoff is Hz.
                    let base = f.cutoff.base;
                    let route_cents = cached.filter_route[i];
                    let exponent = (cents + route_cents) / 1200.;
                    let key = exponent.to_bits();
                    let hz = match self.filter_hz_cache[i] {
                        Some((cached_key, hz)) if cached_key == key => hz,
                        _ => {
                            let hz = base * 2f32.powf(exponent);
                            self.filter_hz_cache[i] = Some((key, hz));
                            hz
                        }
                    };
                    let stages = match f.kind {
                        6 => 2,
                        7 => 3,
                        _ => 1,
                    };
                    for stage in 0..stages {
                        input = self.filters[i + stage * 2].filter(
                            input,
                            if f.kind >= 6 { 2 } else { f.kind },
                            hz,
                            cached.resonance[i],
                            self.rate as f32,
                        );
                    }
                }
            }
            for i in 0..d.eqs.len() {
                // An EQ bypass never advances its delay state in the original path.
                // Keep that state unchanged until a controller enables a gain route.
                if !cached.eq_active[i] {
                    continue;
                }
                input = self.eqs[i].eq(
                    input,
                    cached.eqs[i][0]
                        + d.lfo_active
                            .iter()
                            .map(|&j| self.lfo_values[j] * cached.lfos[j].eq_freq[i])
                            .sum::<f32>(),
                    cached.eqs[i][1],
                    cached.eqs[i][2]
                        + d.lfo_active
                            .iter()
                            .map(|&j| self.lfo_values[j] * cached.lfos[j].eq_gain[i])
                            .sum::<f32>(),
                    self.rate as f32,
                );
            }
            self.time += 1. / self.rate;
            input
        }
    }

    use crate::state::State;
    use muz_rt::{SnapshotError, SnapshotReader, SnapshotWriter};
    macro_rules! snapshot_scalar {
        ($t:ty,$wire:ty,$from:expr) => {
            impl State for $t {
                const SIZE: usize = <$wire>::SIZE;
                fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
                    (*self as $wire).encode(w)
                }
                fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
                    let mut n = <$wire>::default();
                    n.decode(r)?;
                    *self = ($from)(n).ok_or(SnapshotError::CorruptPayload)?;
                    Ok(())
                }
            }
        };
    }
    snapshot_scalar!(bool, u32, |n| match n {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    });
    snapshot_scalar!(u8, u32, |n| u8::try_from(n).ok());
    snapshot_scalar!(usize, u64, |n| usize::try_from(n).ok());
    impl<A: State, B: State> State for (A, B) {
        const SIZE: usize = A::SIZE + B::SIZE;
        fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
            self.0.encode(w)?;
            self.1.encode(w)
        }
        fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
            self.0.decode(r)?;
            self.1.decode(r)
        }
    }
    impl<T: State + Default + Copy> State for Option<T> {
        const SIZE: usize = bool::SIZE + T::SIZE;
        fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
            self.is_some().encode(w)?;
            self.unwrap_or_default().encode(w)
        }
        fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
            let mut present = false;
            present.decode(r)?;
            let mut v = T::default();
            v.decode(r)?;
            *self = present.then_some(v);
            Ok(())
        }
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
            black_box(&mut kernel.unit).event(black_box(e.kind), 0, 48000);
        }
        let ns = start.elapsed().as_nanos() / u128::from(COUNT);
        eprintln!("sfz_note_on_mean_ns={ns}");
        assert_eq!(kernel.unit.clock, u64::from(COUNT));
    }
}
