//! Pure functional evaluator for `.mz` expressions, qualified modules, first-class
//! `Pattern` / `Device` / `Curve` / `Ir` / `Modifier` values, and built-in libraries.

use crate::audio_inspect::{detect_audio_onsets, read_audio_info};
use crate::compiler::{VocalSynthOptions, apply_vocal_synth_kv};
use crate::perf_meta::{ExpressCurve, PerformModifier, ScoreGesture, articulation_effect};
use crate::PitchSpec;
use crate::binding::{BindIssue, value_kind};
use crate::score_lower::{
    ScoreFrame, ScoreIssueKind, drum_lane_midi, drum_steps_fit, is_articulation,
    unknown_annotation, unknown_drum_lane,
};
use muz_sema::{
    CompiledPatch, builtin_device_specs, expr_dotted_name, normalize_unit_value,
    resolve_builtin_type_id,
};
use muz_syntax::*;
use muz_types::{
    CANONICAL_PPQ, DeviceCategory, DeviceExtraSpec, DeviceInstanceSpec, DeviceSpec, Diagnostic,
    DiagnosticSeverity, FormSpine,
    KitSpec, KitVoiceSource, KitVoiceSpec, Meter, NodeId, ParamIdx, ProceduralIrSpec,
    RackBranchSpec, RackModSource, RackModSpec, RackModTarget, RackSpec, SampleZoneSpec,
    ScoreTick, Seconds, SendRoute, SfzProgramOptions, StrumDirection, VoiceMode, WarpMode,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const MAX_EVAL_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DimHint {
    #[default]
    None,
    Ticks,
    Seconds,
    Hz,
    Db,
    Ratio,
    Bpm,
    Semitones,
    Pitch,
}

impl DimHint {
    pub fn from_unit(u: UnitSuffix) -> Self {
        match u {
            UnitSuffix::None => Self::None,
            UnitSuffix::Hz | UnitSuffix::KHz => Self::Hz,
            UnitSuffix::Seconds | UnitSuffix::Millis => Self::Seconds,
            UnitSuffix::Db | UnitSuffix::DbTp | UnitSuffix::Lufs | UnitSuffix::Lu => Self::Db,
            UnitSuffix::Percent => Self::Ratio,
            UnitSuffix::Bpm => Self::Bpm,
            UnitSuffix::Semitones | UnitSuffix::Cents => Self::Semitones,
            UnitSuffix::Ticks | UnitSuffix::Beats => Self::Ticks,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CurveInterp {
    #[default]
    Linear,
    Smooth,
    Step,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CurveVal {
    pub points: Vec<(f64, f64)>,
    pub interp: CurveInterp,
    pub x_dim: DimHint,
}

impl CurveVal {
    pub fn sample(&self, x: f64) -> f64 {
        if self.points.is_empty() {
            return 0.0;
        }
        if x <= self.points[0].0 {
            return self.points[0].1;
        }
        for pair in self.points.windows(2) {
            let (x0, y0) = pair[0];
            let (x1, y1) = pair[1];
            if x <= x1 {
                if self.interp == CurveInterp::Step || (x1 - x0).abs() < 1e-12 {
                    return y0;
                }
                let t = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
                let s = if self.interp == CurveInterp::Smooth {
                    t * t * (3.0 - 2.0 * t)
                } else {
                    t
                };
                return y0 + (y1 - y0) * s;
            }
        }
        self.points.last().unwrap().1
    }

    pub fn integral(&self, a: f64, b: f64) -> f64 {
        if self.points.is_empty() || (b - a).abs() < 1e-12 {
            return 0.0;
        }
        let (lo, hi, sign) = if a <= b { (a, b, 1.0) } else { (b, a, -1.0) };
        let steps = 256usize;
        let dx = (hi - lo) / steps as f64;
        let mut sum = 0.5 * (self.sample(lo) + self.sample(hi));
        for i in 1..steps {
            sum += self.sample(lo + i as f64 * dx);
        }
        sign * sum * dx
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PatternNote {
    pub at_ticks: i64,
    pub dur_ticks: i64,
    pub pitch: PitchSpec,
    pub velocity: f32,
    pub gate: f32,
    pub tag: String,
    pub tags: Vec<String>,
    pub articulation: String,
    pub glide_s: f64,
    pub slur: bool,
    pub tie: bool,
    pub strum: Option<(StrumDirection, Seconds)>,
    pub express: BTreeMap<String, ExpressCurve>,
    pub cc: Vec<(u8, f32)>,
    pub bend: Option<f32>,
    pub ks: Option<u8>,
    pub voicing_group: u64,
}

impl PatternNote {
    pub fn midi_or_default(&self) -> f64 {
        match self.pitch {
            PitchSpec::Midi(m) => m,
            PitchSpec::ChordDegree { degree, octave } => {
                ((octave as i32 + 1) * 12 + (degree as i32) * 2) as f64
            }
            // Before placement a degree has no chord; read it in C major.
            PitchSpec::Degree {
                degree,
                accidental,
                octave,
            } => muz_types::KeySignature {
                root: muz_types::PitchClass::C,
                mode: muz_types::KeyMode::Major,
            }
            .degree_to_midi(degree as i16 - 1, accidental, octave),
        }
    }

    pub fn end_ticks(&self) -> i64 {
        self.at_ticks + ((self.dur_ticks as f64) * (self.gate as f64)).round() as i64
    }

    pub fn to_record(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert(
            "at".into(),
            Value::Num {
                value: self.at_ticks as f64,
                dim: DimHint::Ticks,
            },
        );
        m.insert(
            "dur".into(),
            Value::Num {
                value: self.dur_ticks as f64,
                dim: DimHint::Ticks,
            },
        );
        m.insert(
            "pitch".into(),
            Value::Num {
                value: self.midi_or_default(),
                dim: DimHint::Pitch,
            },
        );
        m.insert(
            "velocity".into(),
            Value::Num {
                value: self.velocity as f64,
                dim: DimHint::Ratio,
            },
        );
        m.insert(
            "gate".into(),
            Value::Num {
                value: self.gate as f64,
                dim: DimHint::Ratio,
            },
        );
        m.insert("tag".into(), Value::Str(self.tag.clone()));
        m.insert(
            "tags".into(),
            Value::list(self.tags.iter().cloned().map(Value::Str).collect()),
        );
        m.insert("articulation".into(), Value::Str(self.articulation.clone()));
        m.insert(
            "glide_s".into(),
            Value::Num {
                value: self.glide_s,
                dim: DimHint::Seconds,
            },
        );
        m.insert("slur".into(), Value::Bool(self.slur));
        m.insert("tie".into(), Value::Bool(self.tie));
        let mut expr_rec = BTreeMap::new();
        for (k, v) in &self.express {
            let val = match v {
                ExpressCurve::Scalar(s) => Value::Num {
                    value: *s as f64,
                    dim: DimHint::None,
                },
                ExpressCurve::Piecewise(pts) => Value::list(
                    pts.iter()
                        .map(|(t, y)| {
                            Value::list(vec![
                                Value::num(*t as f64),
                                Value::num(*y as f64),
                            ])
                        })
                        .collect(),
                ),
            };
            expr_rec.insert(k.clone(), val);
        }
        m.insert("express".into(), Value::record(expr_rec));
        m.insert(
            "cc".into(),
            Value::list(
                self.cc
                    .iter()
                    .map(|(c, v)| Value::list(vec![Value::num(*c as f64), Value::num(*v as f64)]))
                    .collect(),
            ),
        );
        m.insert(
            "bend".into(),
            match self.bend {
                Some(b) => Value::Num {
                    value: b as f64,
                    dim: DimHint::Semitones,
                },
                None => Value::num(0.0),
            },
        );
        m.insert(
            "ks".into(),
            match self.ks {
                Some(k) => Value::num(k as f64),
                None => Value::Null,
            },
        );
        Value::record(m)
    }

    pub fn from_record(rec: &BTreeMap<String, Value>, fallback: Option<&Self>) -> Self {
        let mut out = fallback.cloned().unwrap_or(Self {
            at_ticks: 0,
            dur_ticks: CANONICAL_PPQ,
            pitch: PitchSpec::Midi(60.0),
            velocity: 0.8,
            gate: 0.92,
            tag: String::new(),
            tags: Vec::new(),
            articulation: String::new(),
            glide_s: 0.0,
            slur: false,
            tie: false,
            strum: None,
            express: BTreeMap::new(),
            cc: Vec::new(),
            bend: None,
            ks: None,
            voicing_group: 0,
        });
        if let Some(v) = rec.get("at") {
            if let Some(t) = v.as_ticks() {
                out.at_ticks = t;
            }
        }
        if let Some(v) = rec.get("dur") {
            if let Some(d) = v.as_ticks() {
                out.dur_ticks = d.max(1);
            }
        }
        if let Some(v) = rec.get("pitch") {
            if let Some(p) = v.as_pitch_midi() {
                out.pitch = PitchSpec::Midi(p);
            }
        }
        if let Some(v) = rec.get("velocity").or_else(|| rec.get("vel")) {
            if let Some(f) = v.as_f64() {
                out.velocity = (f as f32).clamp(0.0, 1.0);
            }
        }
        if let Some(v) = rec.get("gate") {
            if let Some(f) = v.as_f64() {
                out.gate = (f as f32).clamp(0.01, 2.0);
            }
        }
        if let Some(Value::List(xs)) = rec.get("tags") {
            out.tags = xs
                .iter()
                .filter_map(|x| match x {
                    Value::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
        }
        if let Some(Value::Str(s)) = rec.get("tag") {
            out.tag = s.clone();
            if !s.is_empty() && !out.tags.contains(s) {
                out.tags.insert(0, s.clone());
            }
        }
        if let Some(Value::Str(s)) = rec.get("articulation") {
            out.articulation = s.clone();
        }
        if let Some(v) = rec.get("glide_s").or_else(|| rec.get("glide")) {
            if let Some(f) = v.as_f64() {
                out.glide_s = f.max(0.0);
            }
        }
        if let Some(Value::Bool(b)) = rec.get("slur") {
            out.slur = *b;
        }
        if let Some(Value::Bool(b)) = rec.get("tie") {
            out.tie = *b;
        }
        if let Some(Value::Record(em)) = rec.get("express") {
            out.express = parse_express_record(em);
        }
        if let Some(Value::List(ccs)) = rec.get("cc") {
            let mut parsed_cc = Vec::new();
            for item in ccs.iter() {
                if let Value::List(pair) = item {
                    if pair.len() >= 2 {
                        if let (Some(c), Some(val)) = (pair[0].as_f64(), pair[1].as_f64()) {
                            parsed_cc.push((c.clamp(0.0, 127.0) as u8, val as f32));
                        }
                    }
                }
            }
            out.cc = parsed_cc;
        }
        if let Some(v) = rec.get("bend") {
            if let Some(f) = v.as_f64() {
                out.bend = if f.abs() > 1e-6 { Some(f as f32) } else { None };
            }
        }
        if let Some(v) = rec.get("ks") {
            out.ks = v.as_pitch_midi().map(|k| k.round().clamp(0.0, 127.0) as u8);
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatternVal {
    pub notes: Vec<PatternNote>,
    pub span_ticks: i64,
    pub gestures: Vec<ScoreGesture>,
    pub modifiers: Vec<PerformModifier>,
}

impl PatternVal {
    pub fn recompute_span(&mut self) {
        let max_end = self
            .notes
            .iter()
            .map(|n| n.at_ticks + n.dur_ticks)
            .max()
            .unwrap_or(0);
        if max_end > self.span_ticks {
            self.span_ticks = max_end;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct KitPadVal {
    pub name: String,
    pub midi_note: u8,
    pub source: KitPadSourceVal,
    pub gain_db: f32,
    pub pan: f32,
    pub choke_group: Option<u8>,
    pub fx: Vec<DeviceVal>,
    pub sends: Vec<SendRoute>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum KitPadSourceVal {
    Device(Box<DeviceVal>),
    Sample(Box<SampleZoneSpec>),
}

impl KitPadVal {
    /// Returns true if this pad can run inside the fast single-`KitKernel` path
    /// without per-pad graph desugaring.
    pub fn supports_fast_kit_kernel(&self) -> bool {
        if !self.fx.is_empty() || !self.sends.is_empty() {
            return false;
        }
        match &self.source {
            KitPadSourceVal::Sample(_) => true,
            KitPadSourceVal::Device(d) => {
                d.patch.is_some()
                    && d.sidechain.is_none()
                    && d.extra.is_none()
                    && d.asset_path.is_none()
                    && d.plugin_bundle_id.is_none()
            }
        }
    }

    pub fn to_kit_voice_spec(&self) -> Option<KitVoiceSpec> {
        let source = match &self.source {
            KitPadSourceVal::Sample(z) => KitVoiceSource::Sample(z.clone()),
            KitPadSourceVal::Device(d) if d.patch.is_some() => {
                KitVoiceSource::Patch(Box::new(d.patch.clone().unwrap()))
            }
            KitPadSourceVal::Device(d) if d.asset_path.is_some() && d.spec.type_id != "sampler.sfz" => {
                KitVoiceSource::Sample(Box::new(SampleZoneSpec {
                    path: d.asset_path.clone().unwrap(),
                    root_midi: self.midi_note as f64,
                    ..SampleZoneSpec::default()
                }))
            }
            _ => return None,
        };
        Some(KitVoiceSpec {
            name: self.name.clone(),
            midi_note: self.midi_note,
            source,
            gain_db: self.gain_db,
            pan_bias: self.pan,
            choke_group: self.choke_group,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceVal {
    pub short_name: String,
    pub spec: DeviceSpec,
    pub param_values: Vec<(ParamIdx, f32)>,
    pub voice_mode: Option<VoiceMode>,
    pub patch: Option<muz_types::PatchProgram>,
    pub asset_path: Option<String>,
    pub plugin_bundle_id: Option<String>,
    pub extra: Option<Box<DeviceExtraSpec>>,
    pub sidechain: Option<(String, f32)>,
    pub kit_pads: Option<Vec<KitPadVal>>,
    pub vocal_opts: Option<VocalSynthOptions>,
}

impl DeviceVal {
    pub fn from_compiled_patch(name: String, compiled: CompiledPatch) -> Self {
        let param_values = compiled
            .device_spec
            .params
            .iter()
            .map(|p| (p.index, p.default_value))
            .collect();
        Self {
            short_name: name,
            spec: compiled.device_spec,
            param_values,
            voice_mode: None,
            patch: Some(compiled.program),
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
            sidechain: None,
            kit_pads: None,
            vocal_opts: None,
        }
    }

    pub fn into_instance(self, node_id: NodeId, path: String) -> (DeviceInstanceSpec, Option<(String, f32)>) {
        let vm = self.voice_mode.unwrap_or(VoiceMode::Poly);
        (
            DeviceInstanceSpec {
                node_id,
                path,
                spec: self.spec,
                param_values: self.param_values,
                voice_mode: vm,
                patch: self.patch,
                asset_path: self.asset_path,
                plugin_bundle_id: self.plugin_bundle_id,
                extra: self.extra,
            },
            self.sidechain,
        )
    }
}

#[derive(Clone, Debug)]
pub enum ClosureBody {
    Expr(Expr),
    Block {
        stmts: Vec<Stmt>,
        tail: Option<Box<Expr>>,
    },
}

#[derive(Clone, Debug)]
pub struct ClosureVal {
    pub params: Vec<ParamDecl>,
    pub body: ClosureBody,
    pub captured: BTreeMap<String, Value>,
    pub module_key: String,
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Num { value: f64, dim: DimHint },
    Str(String),
    List(Rc<Vec<Value>>),
    Record(Rc<BTreeMap<String, Value>>),
    Range { start: f64, end: f64, dim: DimHint },
    SendAt { target: String, gain_db: f32 },
    Closure(Rc<ClosureVal>),
    Module(Rc<BTreeMap<String, Value>>),
    Pattern(Rc<PatternVal>),
    Device(Rc<DeviceVal>),
    Curve(Rc<CurveVal>),
    Ir(ProceduralIrSpec),
    Modifier(PerformModifier),
    PatchRef {
        name: String,
        compiled: Rc<CompiledPatch>,
    },
}

impl Value {
    pub fn list(v: Vec<Value>) -> Self {
        Self::List(Rc::new(v))
    }

    pub fn record(m: BTreeMap<String, Value>) -> Self {
        Self::Record(Rc::new(m))
    }

    pub fn module(m: BTreeMap<String, Value>) -> Self {
        Self::Module(Rc::new(m))
    }

    pub fn closure(
        params: Vec<ParamDecl>,
        body: ClosureBody,
        captured: BTreeMap<String, Value>,
        module_key: String,
    ) -> Self {
        Self::Closure(Rc::new(ClosureVal {
            params,
            body,
            captured,
            module_key,
        }))
    }

    pub fn pattern(p: PatternVal) -> Self {
        Self::Pattern(Rc::new(p))
    }

    pub fn device(d: DeviceVal) -> Self {
        Self::Device(Rc::new(d))
    }

    pub fn curve(c: CurveVal) -> Self {
        Self::Curve(Rc::new(c))
    }

    pub fn num(value: f64) -> Self {
        Self::Num {
            value,
            dim: DimHint::None,
        }
    }

    pub fn ticks(t: i64) -> Self {
        Self::Num {
            value: t as f64,
            dim: DimHint::Ticks,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Num { value, .. } => Some(*value),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    pub fn as_ticks(&self) -> Option<i64> {
        match self {
            Self::Num {
                value,
                dim: DimHint::Ticks,
            } => Some(value.round() as i64),
            Self::Num { value, .. } => Some((value * CANONICAL_PPQ as f64).round() as i64),
            _ => None,
        }
    }

    pub fn as_pitch_midi(&self) -> Option<f64> {
        match self {
            Self::Num { value, .. } => Some(*value),
            Self::Str(s) => parse_scientific_pitch(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Null => false,
            Self::Num { value, .. } => *value != 0.0,
            Self::Str(s) => !s.is_empty(),
            Self::List(xs) => !xs.is_empty(),
            Self::Record(m) => !m.is_empty(),
            _ => true,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn eq_val(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Num { value: a, .. }, Self::Num { value: b, .. }) => (a - b).abs() < 1e-6,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::List(a), Self::List(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.eq_val(y))
            }
            (Self::Record(a), Self::Record(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|((k1, v1), (k2, v2))| k1 == k2 && v1.eq_val(v2))
            }
            _ => false,
        }
    }

    /// Converts a value for a specific `ParamSpec` (auto-converting Seconds -> ms for `*_ms` params).
    pub fn to_device_param_f32(&self, param_id: &str) -> Option<f32> {
        match self {
            Self::Num { value, dim } => {
                if param_id.ends_with("_ms") && *dim == DimHint::Seconds {
                    Some((*value * 1000.0) as f32)
                } else {
                    Some(*value as f32)
                }
            }
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Self::Str(s) => {
                if param_id == "preset" {
                    return match s.to_ascii_lowercase().as_str() {
                        "svf" => Some(6.),
                        "neuro_talk" => Some(0.),
                        "dual_notch" => Some(1.),
                        "vowel_morph" => Some(2.),
                        "liquid_sweep" => Some(3.),
                        "acid_comb" => Some(4.),
                        "band_sculpt" => Some(5.),
                        _ => None,
                    };
                }
                // Handle named enum modes on `fx.eq`, `fx.drive`, `fx.envelope_filter`, `fx.dynamic_eq`
                match s.to_ascii_lowercase().as_str() {
                    "bell" | "peak" | "lp" | "lowpass" | "tanh" | "soft" => Some(0.0),
                    "low_shelf" | "ls" | "hp" | "highpass" | "hard" | "clip" => Some(1.0),
                    "high_shelf" | "hs" | "bp" | "bandpass" | "tube" | "asym" => Some(2.0),
                    "notch" | "fold" | "fuzz" => Some(3.0),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

pub struct Evaluator {
    pub root_dir: PathBuf,
    pub builtins: BTreeMap<String, DeviceSpec>,
    pub modules: BTreeMap<String, BTreeMap<String, Value>>,
    pub current_module: String,
    pub spine: Option<FormSpine>,
    pub default_meter: Meter,
    /// Bar lengths of every meter the piece declares anywhere, in ticks.
    pub declared_bar_ticks: BTreeSet<i64>,
    /// Non-fatal diagnostics collected while evaluating and lowering.
    pub warnings: Vec<Diagnostic>,
    pub next_group_id: u64,
    part_patterns_by_name: BTreeMap<String, Rc<PatternVal>>,
    depth: usize,
}

impl Evaluator {
    pub fn new(root_dir: PathBuf) -> Self {
        let builtins = builtin_device_specs()
            .into_iter()
            .map(|s| (s.type_id.clone(), s))
            .collect();
        Self {
            root_dir,
            builtins,
            modules: BTreeMap::new(),
            current_module: String::new(),
            spine: None,
            default_meter: Meter { beats: 4, unit: 4 },
            declared_bar_ticks: BTreeSet::new(),
            warnings: Vec::new(),
            next_group_id: 1,
            part_patterns_by_name: BTreeMap::new(),
            depth: 0,
        }
    }

    /// Warns when a `score` bar does not fill exactly one bar of `meter`, which
    /// pads it with silence or pushes everything after it late. `literal` is the
    /// written length of a bar without `#{...}` splices. A spliced bar, or a
    /// single event held across barlines, may last any whole number of bars.
    /// Reported once per source bar. `expected` is the length of the bar of
    /// the form the bar lands on, which a pickup makes shorter than `meter`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_score_bar(
        &mut self,
        file: &str,
        bar: &ScoreBar,
        number: usize,
        meter: Meter,
        expected: i64,
        literal: Option<i64>,
        measured: i64,
    ) {
        // Rounding of uneven tuplets is not a wrong bar.
        const TOLERANCE: i64 = 64;
        let expected = expected.max(1);
        let length = literal.unwrap_or(measured);
        let rest = length % expected;
        let whole_bars =
            length >= expected - TOLERANCE && rest.min(expected - rest) <= TOLERANCE;
        let fits = if literal.is_some() {
            (length - expected).abs() <= TOLERANCE || (bar.items.len() == 1 && whole_bars)
        } else {
            // A splice may span bars of other meters, which cannot be counted here.
            length == 0 || whole_bars || self.declared_bar_ticks.iter().any(|&t| t != expected)
        };
        if fits
            || self
                .warnings
                .iter()
                .any(|d| d.code == "W0301" && d.file == file && d.span == bar.span)
        {
            return;
        }
        let beats = |ticks: i64| {
            let text = format!("{:.3}", ticks as f64 / CANONICAL_PPQ as f64);
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        };
        let effect = if length > expected {
            "everything after it in this block starts late"
        } else {
            "the missing time is padded with silence"
        };
        self.warnings.push(Diagnostic {
            code: "W0301".to_owned(),
            severity: DiagnosticSeverity::Warning,
            file: file.to_owned(),
            span: bar.span,
            message: if expected == meter.bar_ticks().0 {
                format!(
                    "`score` bar {number} lasts {} quarter-note beats but a {}/{} bar holds {}; {effect}",
                    beats(length),
                    meter.beats,
                    meter.unit,
                    beats(expected),
                )
            } else {
                format!(
                    "`score` bar {number} lasts {} quarter-note beats but the short bar it lands on (a pickup, or one the section cuts off) holds {}; {effect}",
                    beats(length),
                    beats(expected),
                )
            },
        });
    }

    pub fn register_part_pattern(&mut self, name: &str, pat: &Rc<PatternVal>) {
        self.part_patterns_by_name
            .insert(name.to_owned(), pat.clone());
    }

    pub fn part_pattern_name(&self, pat: &Rc<PatternVal>) -> Option<&str> {
        self.part_patterns_by_name
            .iter()
            .find(|(_, rc)| Rc::ptr_eq(rc, pat))
            .map(|(name, _)| name.as_str())
    }

    pub fn alloc_group(&mut self) -> u64 {
        let id = self.next_group_id;
        self.next_group_id += 1;
        id
    }

    pub fn module_env_mut(&mut self, key: &str) -> &mut BTreeMap<String, Value> {
        self.modules.entry(key.to_owned()).or_default()
    }

    pub fn get_binding(&self, module_key: &str, name: &str) -> Option<&Value> {
        self.modules.get(module_key).and_then(|m| m.get(name))
    }

    pub fn eval_in_module(
        &mut self,
        module_key: &str,
        expr: &Expr,
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let prev = std::mem::replace(&mut self.current_module, module_key.to_owned());
        let res = self.eval_expr(expr, locals);
        self.current_module = prev;
        res
    }

    pub fn eval_expr(
        &mut self,
        expr: &Expr,
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        if self.depth >= MAX_EVAL_DEPTH {
            return Err("maximum recursion depth exceeded in `.mz` evaluator".to_owned());
        }
        self.depth += 1;
        let result = self.eval_expr_inner(expr, locals);
        self.depth -= 1;
        result
    }

    fn tempo_start_bpm(t: &muz_types::TempoCurve) -> f64 {
        match t {
            muz_types::TempoCurve::ConstantBpm(b) => *b,
            muz_types::TempoCurve::LinearRamp { start_bpm, .. } => *start_bpm,
            muz_types::TempoCurve::PiecewisePoints(pts) => {
                pts.first().map_or(120.0, |(_, b, _)| *b)
            }
        }
    }

    pub fn current_bpm(&self) -> f64 {
        self.spine
            .as_ref()
            .and_then(|s| s.sections.first())
            .map(|sec| Self::tempo_start_bpm(&sec.tempo))
            .filter(|&b| b.is_finite() && b > 0.0)
            .unwrap_or(120.0)
    }

    fn section_display_name(spine: &FormSpine, sec_id: &str) -> String {
        let base = sec_id.split('#').next().unwrap_or(sec_id);
        let count = spine
            .sections
            .iter()
            .filter(|s| s.id.split('#').next() == Some(base))
            .count();
        if count <= 1 {
            base.to_owned()
        } else {
            sec_id.to_owned()
        }
    }

    fn resolve_section<'a>(
        &'a self,
        name: &str,
    ) -> Result<(&'a FormSpine, &'a muz_types::SectionSpine, u32), String> {
        let spine = self
            .spine
            .as_ref()
            .ok_or_else(|| format!("cannot query section `{name}`: no FormSpine is loaded"))?;
        let entries: Vec<(&muz_types::SectionSpine, u32)> = spine
            .sections
            .iter()
            .zip(spine.section_start_bars())
            .collect();
        // 1. Exact ID match (`verse#2`, `drop#1`)
        if let Some(&(sec, start_bar)) = entries.iter().find(|(s, _)| s.id == name) {
            return Ok((spine, sec, start_bar));
        }
        // 2. Base name match (`drop` -> `drop#1`, `verse` -> `verse#1`)
        if let Some(&(sec, start_bar)) = entries
            .iter()
            .find(|(s, _)| s.id.split('#').next() == Some(name))
        {
            return Ok((spine, sec, start_bar));
        }
        let valid: Vec<String> = spine
            .sections
            .iter()
            .map(|s| Self::section_display_name(spine, &s.id))
            .collect();
        Err(format!(
            "unknown section `{name}`; valid sections: [{}]",
            valid.join(", ")
        ))
    }

    fn section_to_record(
        spine: &FormSpine,
        sec: &muz_types::SectionSpine,
        start_bar: u32,
    ) -> Value {
        let span_ticks = (sec.span.end.0 - sec.span.start.0).max(0);
        let bt = sec.meter.bar_ticks().0.max(1);
        let bars = sec.bars().len() as u32;
        let mut m = BTreeMap::new();
        m.insert(
            "name".into(),
            Value::Str(Self::section_display_name(spine, &sec.id)),
        );
        m.insert("id".into(), Value::Str(sec.id.clone()));
        m.insert("start".into(), Value::ticks(sec.span.start.0));
        m.insert("end".into(), Value::ticks(sec.span.end.0));
        m.insert("span".into(), Value::ticks(span_ticks));
        m.insert("bars".into(), Value::num(bars as f64));
        m.insert("start_bar".into(), Value::num(start_bar as f64));
        m.insert("end_bar".into(), Value::num((start_bar + bars) as f64));
        m.insert("beats_per_bar".into(), Value::ticks(bt));
        m.insert(
            "bpm".into(),
            Value::Num {
                value: Self::tempo_start_bpm(&sec.tempo),
                dim: DimHint::Bpm,
            },
        );
        Value::record(m)
    }

    fn lookup_var(&self, name: &str, locals: &BTreeMap<String, Value>) -> Option<Value> {
        if let Some(v) = locals.get(name) {
            return Some(v.clone());
        }
        if let Some(v) = self
            .modules
            .get(&self.current_module)
            .and_then(|m| m.get(name))
        {
            return Some(v.clone());
        }
        match name {
            "pi" | "PI" => Some(Value::num(std::f64::consts::PI)),
            "tau" | "TAU" => Some(Value::num(std::f64::consts::TAU)),
            "null" | "none" => Some(Value::Null),
            "Poly" | "Mono" | "MonoLegato" | "PolyLegato" | "down" | "up" => {
                Some(Value::Str(name.to_owned()))
            }
            _ => None,
        }
    }

    fn eval_expr_inner(
        &mut self,
        expr: &Expr,
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => Ok(Value::Num {
                value: normalize_unit_value(*value, *unit),
                dim: DimHint::from_unit(*unit),
            }),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            ExprKind::StringLit(s) => Ok(Value::Str(s.clone())),
            ExprKind::PitchLit { midi, .. } => Ok(Value::Num {
                value: *midi,
                dim: DimHint::Pitch,
            }),
            ExprKind::Ident(name) => {
                if let Some(v) = self.lookup_var(name, locals) {
                    Ok(v)
                } else if let Some(midi) = parse_scientific_pitch(name) {
                    Ok(Value::Num {
                        value: midi,
                        dim: DimHint::Pitch,
                    })
                } else {
                    // Allow bare identifier as symbolic string (e.g. voice_mode = PolyLegato, sidechain = vocal)
                    Ok(Value::Str(name.clone()))
                }
            }
            ExprKind::Field { base, field } => {
                // Check dotted builtin/namespace device ref first only if base is unbound
                let base_val = self.eval_expr(base, locals)?;
                match base_val {
                    Value::Module(m) => m.get(&field.name).cloned().ok_or_else(|| {
                        format!("symbol `{}` not found in imported module", field.name)
                    }),
                    Value::Record(r) => Ok(r.get(&field.name).cloned().unwrap_or(Value::Null)),
                    Value::Pattern(p) => match field.name.as_str() {
                        "span" => Ok(Value::ticks(p.span_ticks)),
                        "notes" => Ok(Value::list(
                            p.notes.iter().map(PatternNote::to_record).collect(),
                        )),
                        _ => {
                            // Allow dotted routing references like `sidechain: drums.kick` even
                            // when a `part drums` is bound in the same module scope!
                            if let Some(prefix) = self
                                .part_pattern_name(&p)
                                .map(str::to_owned)
                                .or_else(|| expr_dotted_name(base))
                            {
                                Ok(Value::Str(format!("{prefix}.{}", field.name)))
                            } else {
                                Ok(Value::Null)
                            }
                        }
                    },
                    Value::Curve(c) => match field.name.as_str() {
                        "points" => Ok(Value::list(
                            c.points
                                .iter()
                                .map(|(x, y)| {
                                    Value::list(vec![
                                        Value::Num {
                                            value: *x,
                                            dim: c.x_dim,
                                        },
                                        Value::num(*y),
                                    ])
                                })
                                .collect(),
                        )),
                        _ => Ok(Value::Null),
                    },
                    Value::Str(prefix) => Ok(Value::Str(format!("{prefix}.{}", field.name))),
                    _ => Ok(Value::Null),
                }
            }
            ExprKind::Index { base, index } => {
                let b = self.eval_expr(base, locals)?;
                let idx = self.eval_expr(index, locals)?;
                match (b, idx) {
                    (Value::List(xs), Value::Range { start, end, .. }) => {
                        let len = xs.len() as isize;
                        let s = (start.round() as isize).clamp(0, len) as usize;
                        let e = (end.round() as isize).clamp(s as isize, len) as usize;
                        Ok(Value::list(xs[s..e].to_vec()))
                    }
                    (Value::List(xs), Value::Num { value, .. }) => {
                        let i = value.round() as isize;
                        let resolved = if i < 0 { xs.len() as isize + i } else { i };
                        if resolved >= 0 && (resolved as usize) < xs.len() {
                            Ok(xs[resolved as usize].clone())
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    (Value::Record(r), Value::Str(k)) => {
                        Ok(r.get(&k).cloned().unwrap_or(Value::Null))
                    }
                    (Value::Str(s), Value::Num { value, .. }) => {
                        let i = value.round() as isize;
                        let chars: Vec<char> = s.chars().collect();
                        let resolved = if i < 0 { chars.len() as isize + i } else { i };
                        if resolved >= 0 && (resolved as usize) < chars.len() {
                            Ok(Value::Str(chars[resolved as usize].to_string()))
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    _ => Ok(Value::Null),
                }
            }
            ExprKind::Unary { op, expr } => {
                let v = self.eval_expr(expr, locals)?;
                match op {
                    UnaryOp::Pos => Ok(v),
                    UnaryOp::Neg => match v {
                        Value::Num { value, dim } => Ok(Value::Num {
                            value: -value,
                            dim,
                        }),
                        other => Ok(Value::num(-other.as_f64().unwrap_or(0.0))),
                    },
                    UnaryOp::Not => Ok(Value::Bool(!v.as_bool())),
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                // Short-circuit && and ||
                if *op == BinaryOp::And {
                    let lv = self.eval_expr(lhs, locals)?;
                    if !lv.as_bool() {
                        return Ok(Value::Bool(false));
                    }
                    return Ok(Value::Bool(self.eval_expr(rhs, locals)?.as_bool()));
                }
                if *op == BinaryOp::Or {
                    let lv = self.eval_expr(lhs, locals)?;
                    if lv.as_bool() {
                        return Ok(Value::Bool(true));
                    }
                    return Ok(Value::Bool(self.eval_expr(rhs, locals)?.as_bool()));
                }
                if *op == BinaryOp::SendAt {
                    let lv = self.eval_expr(lhs, locals)?;
                    let rv = self.eval_expr(rhs, locals)?;
                    let target = match &lv {
                        Value::Str(s) => s.clone(),
                        Value::Pattern(p) => self
                            .part_pattern_name(p)
                            .map(str::to_owned)
                            .or_else(|| expr_dotted_name(lhs))
                            .unwrap_or_default(),
                        _ => expr_dotted_name(lhs).unwrap_or_default(),
                    };
                    let gain_db = rv.as_f64().unwrap_or(0.0) as f32;
                    return Ok(Value::SendAt { target, gain_db });
                }
                let lv = self.eval_expr(lhs, locals)?;
                let rv = self.eval_expr(rhs, locals)?;
                self.eval_binary(*op, lv, rv)
            }
            ExprKind::PrefixCmp { rhs, .. } => self.eval_expr(rhs, locals),
            ExprKind::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    if let ExprKind::Spread(inner) = &it.kind {
                        if let Value::List(xs) = self.eval_expr(inner, locals)? {
                            out.extend(xs.iter().cloned());
                        }
                    } else {
                        out.push(self.eval_expr(it, locals)?);
                    }
                }
                Ok(Value::list(out))
            }
            ExprKind::Spread(inner) => self.eval_expr(inner, locals),
            ExprKind::Record(entries) => {
                let mut map = BTreeMap::new();
                for entry in entries {
                    match entry {
                        RecordEntry::Field { key, value, .. } => {
                            let val = self.eval_expr(value, locals)?;
                            map.insert(key.clone(), val);
                        }
                        RecordEntry::Spread { expr, .. } => {
                            if let Value::Record(src) = self.eval_expr(expr, locals)? {
                                for (k, v) in src.iter() {
                                    map.insert(k.clone(), v.clone());
                                }
                            }
                        }
                    }
                }
                Ok(Value::record(map))
            }
            ExprKind::Lambda { params, body } => Ok(Value::closure(
                params.clone(),
                ClosureBody::Expr((**body).clone()),
                locals.clone(),
                self.current_module.clone(),
            )),
            ExprKind::Score(sb) => self.eval_score_block(sb, locals),
            ExprKind::Drums(db) => self.eval_drums_block(db).map(Value::pattern),
            ExprKind::Block { stmts, tail } => self.eval_block(stmts, tail.as_deref(), locals),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if self.eval_expr(cond, locals)?.as_bool() {
                    self.eval_expr(then_branch, locals)
                } else if let Some(eb) = else_branch {
                    self.eval_expr(eb, locals)
                } else {
                    Ok(Value::Null)
                }
            }
            ExprKind::Call { callee, args } => self.eval_call(callee, args, locals),
        }
    }

    fn eval_binary(&self, op: BinaryOp, lv: Value, rv: Value) -> Result<Value, String> {
        match op {
            BinaryOp::Add => match (lv, rv) {
                (Value::Str(a), Value::Str(b)) => Ok(Value::Str(format!("{a}{b}"))),
                (Value::Str(a), Value::Num { value, .. }) => Ok(Value::Str(format!("{a}{value}"))),
                (Value::List(mut a), Value::List(b)) => {
                    Rc::make_mut(&mut a).extend(b.iter().cloned());
                    Ok(Value::List(a))
                }
                (Value::Num { value: a, dim: da }, Value::Num { value: b, dim: db }) => {
                    let dim = if da != DimHint::None { da } else { db };
                    Ok(Value::Num {
                        value: a + b,
                        dim,
                    })
                }
                (a, b) => Ok(Value::num(
                    a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0),
                )),
            },
            BinaryOp::Sub => match (lv, rv) {
                (Value::Num { value: a, dim: da }, Value::Num { value: b, dim: db }) => {
                    let dim = if da != DimHint::None { da } else { db };
                    Ok(Value::Num {
                        value: a - b,
                        dim,
                    })
                }
                (a, b) => Ok(Value::num(
                    a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0),
                )),
            },
            BinaryOp::Mul => match (lv, rv) {
                (Value::Num { value: a, dim: da }, Value::Num { value: b, dim: db }) => {
                    let dim = if da != DimHint::None { da } else { db };
                    Ok(Value::Num {
                        value: a * b,
                        dim,
                    })
                }
                (Value::Pattern(p), Value::Num { value: n, .. }) => {
                    Ok(Value::pattern(repeat_pattern(&p, n.round().max(0.0) as usize)))
                }
                (a, b) => Ok(Value::num(
                    a.as_f64().unwrap_or(0.0) * b.as_f64().unwrap_or(0.0),
                )),
            },
            BinaryOp::Div => match (lv, rv) {
                (Value::Num { value: a, dim: da }, Value::Num { value: b, dim: db }) => {
                    let dim = if da == db {
                        DimHint::None
                    } else if da != DimHint::None {
                        da
                    } else {
                        db
                    };
                    Ok(Value::Num {
                        value: if b.abs() > 1e-15 { a / b } else { 0.0 },
                        dim,
                    })
                }
                (a, b) => {
                    let bv = b.as_f64().unwrap_or(1.0);
                    Ok(Value::num(if bv.abs() > 1e-15 {
                        a.as_f64().unwrap_or(0.0) / bv
                    } else {
                        0.0
                    }))
                }
            },
            BinaryOp::Mod => {
                let a = lv.as_f64().unwrap_or(0.0);
                let b = rv.as_f64().unwrap_or(1.0);
                Ok(Value::num(if b.abs() > 1e-15 {
                    a.rem_euclid(b)
                } else {
                    0.0
                }))
            }
            BinaryOp::Eq => Ok(Value::Bool(lv.eq_val(&rv))),
            BinaryOp::NotEq => Ok(Value::Bool(!lv.eq_val(&rv))),
            BinaryOp::Lt => Ok(Value::Bool(
                lv.as_f64().unwrap_or(0.0) < rv.as_f64().unwrap_or(0.0),
            )),
            BinaryOp::LtEq => Ok(Value::Bool(
                lv.as_f64().unwrap_or(0.0) <= rv.as_f64().unwrap_or(0.0),
            )),
            BinaryOp::Gt => Ok(Value::Bool(
                lv.as_f64().unwrap_or(0.0) > rv.as_f64().unwrap_or(0.0),
            )),
            BinaryOp::GtEq => Ok(Value::Bool(
                lv.as_f64().unwrap_or(0.0) >= rv.as_f64().unwrap_or(0.0),
            )),
            BinaryOp::Range | BinaryOp::Arrow => {
                let dim = match &lv {
                    Value::Num { dim, .. } => *dim,
                    _ => DimHint::None,
                };
                Ok(Value::Range {
                    start: lv.as_f64().unwrap_or(0.0),
                    end: rv.as_f64().unwrap_or(0.0),
                    dim,
                })
            }
            BinaryOp::And | BinaryOp::Or | BinaryOp::SendAt => unreachable!(),
        }
    }

    fn eval_block(
        &mut self,
        stmts: &[Stmt],
        tail: Option<&Expr>,
        outer: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        if stmts.is_empty() {
            return if let Some(t) = tail {
                self.eval_expr(t, outer)
            } else {
                Ok(Value::Null)
            };
        }
        let mut scope = outer.clone();
        let mut last = Value::Null;
        for stmt in stmts {
            match stmt {
                Stmt::Let(ld) => {
                    let v = self.eval_expr(&ld.value, &scope)?;
                    scope.insert(ld.name.name.clone(), v);
                }
                Stmt::Return(Some(e), _) => {
                    return self.eval_expr(e, &scope);
                }
                Stmt::Return(None, _) => return Ok(Value::Null),
                Stmt::Expr(e) | Stmt::Out(e, _) => {
                    last = self.eval_expr(e, &scope)?;
                }
                Stmt::Node(ns) => {
                    let v = self.eval_expr(&ns.value, &scope)?;
                    scope.insert(ns.name.name.clone(), v);
                }
            }
        }
        if let Some(t) = tail {
            self.eval_expr(t, &scope)
        } else {
            Ok(last)
        }
    }

    fn eval_args(
        &mut self,
        args: &[CallArg],
        locals: &BTreeMap<String, Value>,
    ) -> Result<(Vec<Value>, BTreeMap<String, Value>), String> {
        let mut pos = Vec::new();
        let mut named = BTreeMap::new();
        for a in args {
            let v = self.eval_expr(&a.value, locals)?;
            if let Some(n) = &a.name {
                named.insert(n.name.clone(), v);
            } else {
                pos.push(v);
            }
        }
        Ok((pos, named))
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        // 1. Check dotted builtin/device constructor names (`sampler.sfz`, `sampler.zones`, `fx.limiter`, `amp.crunch`, etc.)
        if let Some(dotted) = expr_dotted_name(callee) {
            // Check if base is an imported module (`alias.func(...)`)
            if let ExprKind::Field { base, field } = &callee.kind {
                if let ExprKind::Ident(root) = &base.kind {
                    if let Some(Value::Module(m)) = self.lookup_var(root, locals) {
                        let target = m.get(&field.name).cloned().ok_or_else(|| {
                            format!("symbol `{}` not found in module `{root}`", field.name)
                        })?;
                        let (pos, named) = self.eval_args(args, locals)?;
                        return self.invoke_value(target, pos, named);
                    }
                }
                // Check if this is a method call on an evaluated receiver (`pat.transpose(...)`, `xs.map(...)`, `c.value(...)`)
                let is_builtin_ns = matches!(
                    dotted.as_str(),
                    "sampler.sfz"
                        | "sampler.zones"
                        | "sampler.dir"
                        | "sampler.clean_strat"
                        | "synth.studio"
                        | "synth.drums"
                        | "synth.kit"
                        | "synth.waveguide"
                        | "synth.bowed_string"
                        | "vocal.synth"
                        | "amp.crunch"
                        | "bus.stereo"
                ) || dotted.starts_with("fx.")
                    || dotted.starts_with("filter.");
                if !is_builtin_ns {
                    // Evaluate base and check if it's a method receiver or callable field
                    let base_val = self.eval_expr(base, locals)?;
                    match &base_val {
                        Value::Pattern(_)
                        | Value::List(_)
                        | Value::Curve(_)
                        | Value::Str(_)
                        | Value::Device(_) => {
                            let (pos, named) = self.eval_args(args, locals)?;
                            return self.eval_method(base_val, &field.name, pos, named);
                        }
                        Value::Record(r) => {
                            let (pos, named) = self.eval_args(args, locals)?;
                            if let Some(f @ Value::Closure(_)) = r.get(&field.name) {
                                return self.invoke_value(f.clone(), pos, named);
                            }
                            return self.eval_method(base_val, &field.name, pos, named);
                        }
                        Value::Module(m) => {
                            let target = m.get(&field.name).cloned().ok_or_else(|| {
                                format!("symbol `{}` not found in module", field.name)
                            })?;
                            let (pos, named) = self.eval_args(args, locals)?;
                            return self.invoke_value(target, pos, named);
                        }
                        _ => {}
                    }
                }
            }

            // Check user-defined binding / patch in scope first!
            if !dotted.contains('.') {
                if let Some(val) = self.lookup_var(&dotted, locals) {
                    match val {
                        Value::Closure(_) | Value::PatchRef { .. } => {
                            let (pos, named) = self.eval_args(args, locals)?;
                            return self.invoke_value(val, pos, named);
                        }
                        _ => {}
                    }
                }
            }

            let (pos, named) = self.eval_args(args, locals)?;
            return self.eval_builtin(&dotted, pos, named);
        }

        // General expression callee (e.g. `(fn(x) => x + 1)(5)` or `arr[0](x)` or `pat.gate(0.8).transpose(2)`)
        if let ExprKind::Field { base, field } = &callee.kind {
            let base_val = self.eval_expr(base, locals)?;
            let (pos, named) = self.eval_args(args, locals)?;
            if let Value::Module(m) = base_val {
                let target = m
                    .get(&field.name)
                    .cloned()
                    .ok_or_else(|| format!("symbol `{}` not found in module", field.name))?;
                return self.invoke_value(target, pos, named);
            }
            return self.eval_method(base_val, &field.name, pos, named);
        }

        let target = self.eval_expr(callee, locals)?;
        let (pos, named) = self.eval_args(args, locals)?;
        self.invoke_value(target, pos, named)
    }

    pub fn invoke_value(
        &mut self,
        callee: Value,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        match callee {
            Value::Closure(cl) => {
                if self.depth >= MAX_EVAL_DEPTH {
                    return Err("maximum recursion depth exceeded".to_owned());
                }
                self.depth += 1;
                let prev_mod = std::mem::replace(&mut self.current_module, cl.module_key.clone());
                let mut call_locals = cl.captured.clone();
                for (idx, p) in cl.params.iter().enumerate() {
                    let val = if let Some(v) = named.get(&p.name.name) {
                        v.clone()
                    } else if let Some(v) = pos.get(idx) {
                        v.clone()
                    } else if let Some(def) = &p.default {
                        self.eval_expr(def, &call_locals)?
                    } else {
                        Value::Null
                    };
                    call_locals.insert(p.name.name.clone(), val);
                }
                let res = match &cl.body {
                    ClosureBody::Expr(e) => self.eval_expr(e, &call_locals),
                    ClosureBody::Block { stmts, tail } => {
                        self.eval_block(stmts, tail.as_deref(), &call_locals)
                    }
                };
                self.current_module = prev_mod;
                self.depth -= 1;
                res
            }
            Value::PatchRef { name, compiled } => {
                let mut param_values: Vec<(ParamIdx, f32)> = compiled
                    .device_spec
                    .params
                    .iter()
                    .map(|p| (p.index, p.default_value))
                    .collect();
                let mut vm = None;
                for (idx, v) in pos.iter().enumerate() {
                    if let Some(ps) = compiled.device_spec.params.get(idx) {
                        if let Some(f) = v.to_device_param_f32(&ps.id) {
                            set_param(&mut param_values, ps.index, f);
                        }
                    }
                }
                for (k, v) in &named {
                    if k == "voice_mode" {
                        vm = parse_voice_mode(v);
                    } else if let Some(pidx) = resolve_param_idx(&compiled.device_spec, k) {
                        let pid = compiled
                            .device_spec
                            .params
                            .iter()
                            .find(|p| p.index == pidx)
                            .map(|p| p.id.as_str())
                            .unwrap_or(k.as_str());
                        if let Some(f) = v.to_device_param_f32(pid) {
                            set_param(&mut param_values, pidx, f);
                        }
                    }
                }
                Ok(Value::Device(Rc::new(DeviceVal {
                    short_name: name,
                    spec: compiled.device_spec.clone(),
                    param_values,
                    voice_mode: vm,
                    patch: Some(compiled.program.clone()),
                    asset_path: None,
                    plugin_bundle_id: None,
                    extra: None,
                    sidechain: None,
                    kit_pads: None,
                    vocal_opts: None,
                })))
            }
            other => Err(format!("attempted to call non-callable value `{other:?}`")),
        }
    }

    fn eval_method(
        &mut self,
        receiver: Value,
        method: &str,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        match receiver {
            Value::Pattern(mut p_rc) => match method {
                "gate" => {
                    let ratio = pos
                        .first()
                        .or_else(|| named.get("ratio"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.92) as f32;
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.gate = ratio.clamp(0.01, 2.0);
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "express" => {
                    let p = Rc::make_mut(&mut p_rc);
                    if let Some(Value::Record(em)) = pos.first() {
                        let parsed = parse_express_record(em);
                        for n in &mut p.notes {
                            for (k, v) in &parsed {
                                n.express.insert(k.clone(), v.clone());
                            }
                        }
                    } else if !named.is_empty() {
                        let parsed = parse_express_record(&named);
                        for n in &mut p.notes {
                            for (k, v) in &parsed {
                                n.express.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "tag" => {
                    let p = Rc::make_mut(&mut p_rc);
                    if let Some(t) = pos.first().and_then(Value::as_str) {
                        for n in &mut p.notes {
                            n.tag = t.to_owned();
                            if !n.tags.iter().any(|x| x == t) {
                                n.tags.push(t.to_owned());
                            }
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "transpose" => {
                    let st = pos
                        .first()
                        .or_else(|| named.get("semitones"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        if let PitchSpec::Midi(m) = &mut n.pitch {
                            *m += st;
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "repeat" => {
                    let count = pos
                        .first()
                        .or_else(|| named.get("n"))
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0)
                        .round()
                        .max(0.0) as usize;
                    Ok(Value::pattern(repeat_pattern(&p_rc, count)))
                }
                "slice" => {
                    let start = pos
                        .first()
                        .or_else(|| named.get("start"))
                        .and_then(Value::as_ticks)
                        .unwrap_or(0);
                    let end = pos
                        .get(1)
                        .or_else(|| named.get("end"))
                        .and_then(Value::as_ticks)
                        .unwrap_or(p_rc.span_ticks);
                    let len = (end - start).max(0);
                    let mut notes = Vec::new();
                    for mut n in p_rc.notes.iter().cloned() {
                        if n.at_ticks >= start && n.at_ticks < end {
                            n.at_ticks -= start;
                            n.dur_ticks = n.dur_ticks.min(len - n.at_ticks).max(1);
                            notes.push(n);
                        }
                    }
                    let gestures = p_rc
                        .gestures
                        .iter()
                        .cloned()
                        .filter_map(|g| shift_gesture_in_slice(g, start, end))
                        .collect();
                    Ok(Value::pattern(PatternVal {
                        notes,
                        span_ticks: len,
                        gestures,
                        modifiers: p_rc.modifiers.clone(),
                    }))
                }
                "shift" | "at" => {
                    let delta = pos.first().and_then(Value::as_ticks).unwrap_or(0);
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.at_ticks = (n.at_ticks + delta).max(0);
                    }
                    for g in &mut p.gestures {
                        shift_gesture_mut(g, delta);
                    }
                    p.span_ticks = (p.span_ticks + delta).max(0);
                    Ok(Value::Pattern(p_rc))
                }
                "scale_vel" => {
                    let f = pos.first().and_then(Value::as_f64).unwrap_or(1.0) as f32;
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.velocity = (n.velocity * f).clamp(0.0, 1.0);
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "vel" | "velocity" => {
                    let v = pos.first().and_then(Value::as_f64).unwrap_or(0.8) as f32;
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.velocity = v.clamp(0.0, 1.0);
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "map_notes" => {
                    let func = pos
                        .into_iter()
                        .next()
                        .ok_or_else(|| "`map_notes` requires a function argument".to_owned())?;
                    let orig_span = p_rc.span_ticks;
                    let mut mapped = Vec::with_capacity(p_rc.notes.len());
                    for n in &p_rc.notes {
                        let res = self.invoke_value(func.clone(), vec![n.to_record()], BTreeMap::new())?;
                        match res {
                            Value::Record(rec) => mapped.push(PatternNote::from_record(&rec, Some(n))),
                            Value::Null => {}
                            _ => mapped.push(n.clone()),
                        }
                    }
                    let p = Rc::make_mut(&mut p_rc);
                    p.notes = mapped;
                    p.span_ticks = orig_span;
                    p.recompute_span();
                    Ok(Value::Pattern(p_rc))
                }
                "flat_map_notes" => {
                    let func = pos
                        .into_iter()
                        .next()
                        .ok_or_else(|| "`flat_map_notes` requires a function argument".to_owned())?;
                    let orig_span = p_rc.span_ticks;
                    let mut out = Vec::new();
                    for n in &p_rc.notes {
                        let res = self.invoke_value(func.clone(), vec![n.to_record()], BTreeMap::new())?;
                        match res {
                            Value::List(items) => {
                                for it in items.iter() {
                                    if let Value::Record(rec) = it {
                                        out.push(PatternNote::from_record(rec, Some(n)));
                                    }
                                }
                            }
                            Value::Pattern(sub) => out.extend(sub.notes.iter().cloned()),
                            Value::Record(rec) => out.push(PatternNote::from_record(&rec, Some(n))),
                            _ => {}
                        }
                    }
                    let p = Rc::make_mut(&mut p_rc);
                    p.notes = out;
                    p.span_ticks = orig_span;
                    p.recompute_span();
                    Ok(Value::Pattern(p_rc))
                }
                "filter_notes" => {
                    let func = pos
                        .into_iter()
                        .next()
                        .ok_or_else(|| "`filter_notes` requires a predicate function".to_owned())?;
                    let orig_span = p_rc.span_ticks;
                    let mut out = Vec::new();
                    for n in &p_rc.notes {
                        let keep = self
                            .invoke_value(func.clone(), vec![n.to_record()], BTreeMap::new())?
                            .as_bool();
                        if keep {
                            out.push(n.clone());
                        }
                    }
                    let p = Rc::make_mut(&mut p_rc);
                    p.notes = out;
                    p.span_ticks = orig_span;
                    p.recompute_span();
                    Ok(Value::Pattern(p_rc))
                }
                "with" => {
                    let p = Rc::make_mut(&mut p_rc);
                    for v in pos {
                        apply_modifier_to_pattern(p, v);
                    }
                    for (_, v) in named {
                        apply_modifier_to_pattern(p, v);
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "span" => Ok(Value::ticks(p_rc.span_ticks)),
                "notes" => Ok(Value::list(
                    p_rc.notes.iter().map(PatternNote::to_record).collect(),
                )),
                other => Err(format!("unknown Pattern method `{other}`")),
            },
            Value::Curve(c) => match method {
                "value" | "at" => {
                    let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                    Ok(Value::num(c.sample(x)))
                }
                "integral" => {
                    let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                    let b = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                    Ok(Value::num(c.integral(a, b)))
                }
                "map" => {
                    let f = pos
                        .into_iter()
                        .next()
                        .ok_or_else(|| "`curve.map` requires a function".to_owned())?;
                    let mut pts = Vec::with_capacity(c.points.len());
                    for &(x, y) in &c.points {
                        let ny = self
                            .invoke_value(f.clone(), vec![Value::num(y), Value::num(x)], BTreeMap::new())?
                            .as_f64()
                            .unwrap_or(y);
                        pts.push((x, ny));
                    }
                    Ok(Value::curve(CurveVal {
                        points: pts,
                        interp: c.interp,
                        x_dim: c.x_dim,
                    }))
                }
                other => Err(format!("unknown Curve method `{other}`")),
            },
            Value::List(xs) => {
                let mut all = vec![Value::List(xs)];
                all.extend(pos);
                self.eval_builtin(method, all, named)
            }
            Value::Record(r) => {
                let mut all = vec![Value::Record(r)];
                all.extend(pos);
                self.eval_builtin(method, all, named)
            }
            Value::Str(s) => match method {
                "len" => Ok(Value::num(s.chars().count() as f64)),
                "contains" => Ok(Value::Bool(
                    pos.first()
                        .and_then(Value::as_str)
                        .is_some_and(|sub| s.contains(sub)),
                )),
                "starts_with" => Ok(Value::Bool(
                    pos.first()
                        .and_then(Value::as_str)
                        .is_some_and(|sub| s.starts_with(sub)),
                )),
                "ends_with" => Ok(Value::Bool(
                    pos.first()
                        .and_then(Value::as_str)
                        .is_some_and(|sub| s.ends_with(sub)),
                )),
                "split" => {
                    let sep = pos.first().and_then(Value::as_str).unwrap_or(" ");
                    Ok(Value::list(
                        s.split(sep).map(|p| Value::Str(p.to_owned())).collect(),
                    ))
                }
                "replace" => {
                    let from = pos.first().and_then(Value::as_str).unwrap_or("");
                    let to = pos.get(1).and_then(Value::as_str).unwrap_or("");
                    Ok(Value::Str(s.replace(from, to)))
                }
                "trim" => Ok(Value::Str(s.trim().to_owned())),
                "to_lower" => Ok(Value::Str(s.to_ascii_lowercase())),
                "to_upper" => Ok(Value::Str(s.to_ascii_uppercase())),
                other => Err(format!("unknown String method `{other}`")),
            },
            Value::Device(mut d_rc) => match method {
                "id" => {
                    if let Some(s) = pos
                        .first()
                        .or_else(|| named.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        Rc::make_mut(&mut d_rc).short_name = s.to_owned();
                    }
                    Ok(Value::Device(d_rc))
                }
                "with" => {
                    let d = Rc::make_mut(&mut d_rc);
                    let mut custom_id = None;
                    for (k, v) in named {
                        self.apply_device_kv(
                            &d.spec,
                            &k,
                            &v,
                            &mut d.param_values,
                            &mut d.voice_mode,
                            &mut d.asset_path,
                            &mut d.extra,
                            &mut d.sidechain,
                            &mut custom_id,
                            &mut d.vocal_opts,
                        )?;
                    }
                    if let Some(id) = custom_id {
                        d.short_name = id;
                    }
                    Ok(Value::Device(d_rc))
                }
                other => Err(format!("unknown Device method `{other}`")),
            },
            other => Err(format!("cannot call method `{method}` on `{other:?}`")),
        }
    }

    fn eval_builtin(
        &mut self,
        name: &str,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        // 1. Collection & higher-order builtins
        match name {
            "len" => {
                return Ok(Value::num(match pos.first() {
                    Some(Value::List(xs)) => xs.len() as f64,
                    Some(Value::Record(m)) => m.len() as f64,
                    Some(Value::Str(s)) => s.chars().count() as f64,
                    Some(Value::Pattern(p)) => p.notes.len() as f64,
                    _ => 0.0,
                }));
            }
            "range" => {
                let (start, end, step) = match pos.len() {
                    1 => match &pos[0] {
                        Value::Range { start, end, .. } => (*start as i64, *end as i64, 1i64),
                        v => (0, v.as_f64().unwrap_or(0.0).round() as i64, 1),
                    },
                    2 => (
                        pos[0].as_f64().unwrap_or(0.0).round() as i64,
                        pos[1].as_f64().unwrap_or(0.0).round() as i64,
                        1,
                    ),
                    _ if pos.len() >= 3 => (
                        pos[0].as_f64().unwrap_or(0.0).round() as i64,
                        pos[1].as_f64().unwrap_or(0.0).round() as i64,
                        pos[2].as_f64().unwrap_or(1.0).round() as i64,
                    ),
                    _ => (0, 0, 1),
                };
                if step == 0 {
                    return Ok(Value::list(Vec::new()));
                }
                let mut out = Vec::new();
                let mut cur = start;
                let limit = 65_536;
                while ((step > 0 && cur < end) || (step < 0 && cur > end)) && out.len() < limit {
                    out.push(Value::num(cur as f64));
                    cur += step;
                }
                return Ok(Value::list(out));
            }
            "map" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => {
                        (xs.clone(), f.clone())
                    }
                    _ => return Ok(Value::list(Vec::new())),
                };
                let mut out = Vec::with_capacity(xs.len());
                for (idx, item) in xs.iter().enumerate() {
                    out.push(self.invoke_value(
                        func.clone(),
                        vec![item.clone(), Value::num(idx as f64)],
                        BTreeMap::new(),
                    )?);
                }
                return Ok(Value::list(out));
            }
            "flat_map" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => {
                        (xs.clone(), f.clone())
                    }
                    _ => return Ok(Value::list(Vec::new())),
                };
                let mut out = Vec::new();
                for item in xs.iter() {
                    match self.invoke_value(func.clone(), vec![item.clone()], BTreeMap::new())? {
                        Value::List(sub) => out.extend(sub.iter().cloned()),
                        other => out.push(other),
                    }
                }
                return Ok(Value::list(out));
            }
            "filter" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => {
                        (xs.clone(), f.clone())
                    }
                    _ => return Ok(Value::list(Vec::new())),
                };
                let mut out = Vec::new();
                for item in xs.iter() {
                    if self
                        .invoke_value(func.clone(), vec![item.clone()], BTreeMap::new())?
                        .as_bool()
                    {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            "fold" | "reduce" => {
                if pos.len() < 3 {
                    return Ok(pos.get(1).cloned().unwrap_or(Value::Null));
                }
                let xs = match &pos[0] {
                    Value::List(v) => v.clone(),
                    _ => return Ok(pos[1].clone()),
                };
                let mut acc = pos[1].clone();
                let func = pos[2].clone();
                for item in xs.iter() {
                    acc = self.invoke_value(func.clone(), vec![acc, item.clone()], BTreeMap::new())?;
                }
                return Ok(acc);
            }
            "sort_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => return Ok(pos.into_iter().next().unwrap_or_else(|| Value::list(Vec::new()))),
                };
                let mut keyed: Vec<(f64, Value)> = Vec::with_capacity(xs.len());
                for item in xs.iter() {
                    let k = self
                        .invoke_value(func.clone(), vec![item.clone()], BTreeMap::new())?
                        .as_f64()
                        .unwrap_or(0.0);
                    keyed.push((k, item.clone()));
                }
                keyed.sort_by(|a, b| a.0.total_cmp(&b.0));
                return Ok(Value::list(keyed.into_iter().map(|(_, v)| v).collect()));
            }
            "group_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => return Ok(Value::record(BTreeMap::new())),
                };
                let mut groups: BTreeMap<String, Vec<Value>> = BTreeMap::new();
                for item in xs.iter() {
                    let kv = self.invoke_value(func.clone(), vec![item.clone()], BTreeMap::new())?;
                    let key = value_to_key(&kv);
                    groups.entry(key).or_default().push(item.clone());
                }
                return Ok(Value::record(
                    groups.into_iter().map(|(k, v)| (k, Value::list(v))).collect(),
                ));
            }
            "index_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => return Ok(Value::record(BTreeMap::new())),
                };
                let mut out = BTreeMap::new();
                for item in xs.iter() {
                    let kv = self.invoke_value(func.clone(), vec![item.clone()], BTreeMap::new())?;
                    out.insert(value_to_key(&kv), item.clone());
                }
                return Ok(Value::record(out));
            }
            "flatten" => {
                let mut out = Vec::new();
                if let Some(Value::List(xs)) = pos.first() {
                    for x in xs.iter() {
                        match x {
                            Value::List(sub) => out.extend(sub.iter().cloned()),
                            other => out.push(other.clone()),
                        }
                    }
                }
                return Ok(Value::list(out));
            }
            "concat" => {
                let mut out = Vec::new();
                for arg in pos {
                    match arg {
                        Value::List(xs) => out.extend(xs.iter().cloned()),
                        other => out.push(other),
                    }
                }
                return Ok(Value::list(out));
            }
            "zip" => {
                if let (Some(Value::List(a)), Some(Value::List(b))) = (pos.first(), pos.get(1)) {
                    let out = a
                        .iter()
                        .zip(b.iter())
                        .map(|(x, y)| Value::list(vec![x.clone(), y.clone()]))
                        .collect();
                    return Ok(Value::list(out));
                }
                return Ok(Value::list(Vec::new()));
            }
            "enumerate" => {
                if let Some(Value::List(xs)) = pos.first() {
                    let out = xs
                        .iter()
                        .enumerate()
                        .map(|(i, x)| Value::list(vec![Value::num(i as f64), x.clone()]))
                        .collect();
                    return Ok(Value::list(out));
                }
                return Ok(Value::list(Vec::new()));
            }
            "reverse" => {
                if let Some(Value::List(mut xs)) = pos.into_iter().next() {
                    Rc::make_mut(&mut xs).reverse();
                    return Ok(Value::List(xs));
                }
                return Ok(Value::list(Vec::new()));
            }
            "take" => {
                if let Some(Value::List(xs)) = pos.first() {
                    let n = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as usize;
                    return Ok(Value::list(xs.iter().take(n).cloned().collect()));
                }
                return Ok(Value::list(Vec::new()));
            }
            "drop" => {
                if let Some(Value::List(xs)) = pos.first() {
                    let n = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as usize;
                    return Ok(Value::list(xs.iter().skip(n).cloned().collect()));
                }
                return Ok(Value::list(Vec::new()));
            }
            "slice" => {
                if let Some(Value::Pattern(p)) = pos.first().cloned() {
                    return self.eval_method(
                        Value::Pattern(p),
                        "slice",
                        pos.into_iter().skip(1).collect(),
                        named,
                    );
                }
                if let Some(Value::List(xs)) = pos.first() {
                    let s = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0).max(0.0) as usize;
                    let e = pos
                        .get(2)
                        .and_then(Value::as_f64)
                        .map(|v| v.max(0.0) as usize)
                        .unwrap_or(xs.len());
                    let s = s.min(xs.len());
                    let e = e.clamp(s, xs.len());
                    return Ok(Value::list(xs[s..e].to_vec()));
                }
                return Ok(Value::list(Vec::new()));
            }
            "any" => {
                if let (Some(Value::List(xs)), Some(f)) = (pos.first(), pos.get(1)) {
                    for x in xs.iter() {
                        if self
                            .invoke_value(f.clone(), vec![x.clone()], BTreeMap::new())?
                            .as_bool()
                        {
                            return Ok(Value::Bool(true));
                        }
                    }
                }
                return Ok(Value::Bool(false));
            }
            "all" => {
                if let (Some(Value::List(xs)), Some(f)) = (pos.first(), pos.get(1)) {
                    for x in xs.iter() {
                        if !self
                            .invoke_value(f.clone(), vec![x.clone()], BTreeMap::new())?
                            .as_bool()
                        {
                            return Ok(Value::Bool(false));
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                return Ok(Value::Bool(true));
            }
            "sum" => {
                let s: f64 = match pos.first() {
                    Some(Value::List(xs)) => xs.iter().filter_map(Value::as_f64).sum(),
                    _ => 0.0,
                };
                return Ok(Value::num(s));
            }
            "find" => {
                if let (Some(Value::List(xs)), Some(f)) = (pos.first(), pos.get(1)) {
                    for x in xs.iter() {
                        if self
                            .invoke_value(f.clone(), vec![x.clone()], BTreeMap::new())?
                            .as_bool()
                        {
                            return Ok(x.clone());
                        }
                    }
                }
                return Ok(Value::Null);
            }
            "memo" => {
                return Ok(pos.into_iter().next().unwrap_or(Value::Null));
            }
            "merge" => {
                let mut out = BTreeMap::new();
                for arg in pos {
                    if let Value::Record(m) = arg {
                        for (k, v) in m.iter() {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                }
                return Ok(Value::record(out));
            }
            "keys" => {
                let ks = match pos.first() {
                    Some(Value::Record(m)) => m.keys().cloned().map(Value::Str).collect(),
                    _ => Vec::new(),
                };
                return Ok(Value::list(ks));
            }
            "values" => {
                let vs = match pos.first() {
                    Some(Value::Record(m)) => m.values().cloned().collect(),
                    _ => Vec::new(),
                };
                return Ok(Value::list(vs));
            }
            "has" => {
                let ok = match (pos.first(), pos.get(1)) {
                    (Some(Value::Record(m)), Some(Value::Str(k))) => m.contains_key(k),
                    _ => false,
                };
                return Ok(Value::Bool(ok));
            }
            "get" => {
                let def = pos.get(2).cloned().unwrap_or(Value::Null);
                let val = match (pos.first(), pos.get(1)) {
                    (Some(Value::Record(m)), Some(Value::Str(k))) => {
                        m.get(k).cloned().unwrap_or(def)
                    }
                    _ => def,
                };
                return Ok(val);
            }
            "str" => {
                let s = pos.first().map(value_to_key).unwrap_or_default();
                return Ok(Value::Str(s));
            }
            "int" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).trunc(),
                ));
            }
            "float" | "num" => {
                return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0)));
            }
            _ => {}
        }

        // 2. Math & musical builtins
        let val_dim = |v: Option<&Value>| match v {
            Some(Value::Num { dim, .. }) => *dim,
            _ => DimHint::None,
        };
        let merge_dim = |a: DimHint, b: DimHint| if a != DimHint::None { a } else { b };
        match name {
            "min" => {
                let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let b = pos.get(1).and_then(Value::as_f64).unwrap_or(a);
                let dim = merge_dim(val_dim(pos.first()), val_dim(pos.get(1)));
                return Ok(Value::Num {
                    value: a.min(b),
                    dim,
                });
            }
            "max" => {
                let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let b = pos.get(1).and_then(Value::as_f64).unwrap_or(a);
                let dim = merge_dim(val_dim(pos.first()), val_dim(pos.get(1)));
                return Ok(Value::Num {
                    value: a.max(b),
                    dim,
                });
            }
            "abs" => {
                let dim = val_dim(pos.first());
                return Ok(Value::Num {
                    value: pos.first().and_then(Value::as_f64).unwrap_or(0.0).abs(),
                    dim,
                });
            }
            "clamp" => {
                let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let lo = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                let hi = pos.get(2).and_then(Value::as_f64).unwrap_or(1.0);
                let dim = merge_dim(
                    val_dim(pos.first()),
                    merge_dim(val_dim(pos.get(1)), val_dim(pos.get(2))),
                );
                return Ok(Value::Num {
                    value: x.clamp(lo, hi),
                    dim,
                });
            }
            "sin" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).sin())),
            "cos" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).cos())),
            "tan" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).tan())),
            "atan" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).atan())),
            "atan2" => {
                let y = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let x = pos.get(1).and_then(Value::as_f64).unwrap_or(1.0);
                return Ok(Value::num(y.atan2(x)));
            }
            "tanh" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).tanh())),
            "exp" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).exp())),
            "exp2" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).exp2())),
            "log" | "ln" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(1.0).max(1e-30).ln(),
                ));
            }
            "log2" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(1.0).max(1e-30).log2(),
                ));
            }
            "sqrt" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).max(0.0).sqrt(),
                ));
            }
            "pow" => {
                let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let b = pos.get(1).and_then(Value::as_f64).unwrap_or(1.0);
                return Ok(Value::num(a.powf(b)));
            }
            "floor" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).floor())),
            "ceil" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).ceil())),
            "round" => return Ok(Value::num(pos.first().and_then(Value::as_f64).unwrap_or(0.0).round())),
            "mod" => {
                let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let b = pos.get(1).and_then(Value::as_f64).unwrap_or(1.0);
                return Ok(Value::num(if b.abs() > 1e-15 { a.rem_euclid(b) } else { 0.0 }));
            }
            "midi_to_hz" => {
                let m = pos.first().and_then(Value::as_pitch_midi).unwrap_or(69.0);
                return Ok(Value::Num {
                    value: 440.0 * 2.0_f64.powf((m - 69.0) / 12.0),
                    dim: DimHint::Hz,
                });
            }
            "hz_to_midi" => {
                let hz = pos.first().and_then(Value::as_f64).unwrap_or(440.0).max(1e-6);
                return Ok(Value::Num {
                    value: 69.0 + 12.0 * (hz / 440.0).log2(),
                    dim: DimHint::Pitch,
                });
            }
            "db_to_lin" | "gain_of" => {
                let db = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                return Ok(Value::num(10.0_f64.powf(db / 20.0)));
            }
            "lin_to_db" | "db_of" => {
                let lin = pos.first().and_then(Value::as_f64).unwrap_or(1.0).max(1e-12);
                return Ok(Value::Num {
                    value: 20.0 * lin.log10(),
                    dim: DimHint::Db,
                });
            }
            "detune" => {
                let val = pos.first().cloned().unwrap_or(Value::num(0.0));
                let semitones = match val {
                    Value::Num {
                        value,
                        dim: DimHint::Semitones,
                    } => value,
                    Value::Num { value, .. } => value * 0.01, // raw cents -> semitones
                    _ => 0.0,
                };
                return Ok(Value::num(2.0_f64.powf(semitones / 12.0)));
            }
            "pitch_to_midi" => {
                let m = pos.first().and_then(Value::as_pitch_midi).unwrap_or(60.0);
                return Ok(Value::Num {
                    value: m,
                    dim: DimHint::Pitch,
                });
            }
            "midi_to_pitch" => {
                let m = pos.first().and_then(Value::as_f64).unwrap_or(60.0).round() as i32;
                const NAMES: [&str; 12] = [
                    "C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B",
                ];
                let pc = m.rem_euclid(12) as usize;
                let oct = m.div_euclid(12) - 1;
                return Ok(Value::Str(format!("{}{oct}", NAMES[pc])));
            }
            _ => {}
        }

        // 3. Curves
        match name {
            "curve" => {
                let mut pts = Vec::new();
                let mut x_dim = DimHint::None;
                if let Some(Value::List(items)) = pos.first() {
                    for it in items.iter() {
                        if let Value::List(pair) = it {
                            if pair.len() >= 2 {
                                if let Value::Num { dim, .. } = &pair[0] {
                                    if x_dim == DimHint::None && *dim != DimHint::None {
                                        x_dim = *dim;
                                    }
                                }
                                let x = pair[0].as_f64().unwrap_or(0.0);
                                let y = pair[1].as_f64().unwrap_or(0.0);
                                pts.push((x, y));
                            }
                        }
                    }
                }
                let interp_str = pos
                    .get(1)
                    .or_else(|| named.get("interp"))
                    .and_then(Value::as_str)
                    .unwrap_or("linear");
                let interp = match interp_str.to_ascii_lowercase().as_str() {
                    "smooth" => CurveInterp::Smooth,
                    "step" => CurveInterp::Step,
                    _ => CurveInterp::Linear,
                };
                return Ok(Value::curve(CurveVal {
                    points: pts,
                    interp,
                    x_dim,
                }));
            }
            "curve_value" => {
                if let Some(Value::Curve(c)) = pos.first() {
                    let x = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                    return Ok(Value::num(c.sample(x)));
                }
                return Ok(Value::num(0.0));
            }
            "curve_integral" => {
                if let Some(Value::Curve(c)) = pos.first() {
                    let a = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                    let b = pos.get(2).and_then(Value::as_f64).unwrap_or(0.0);
                    return Ok(Value::num(c.integral(a, b)));
                }
                return Ok(Value::num(0.0));
            }
            "curve_map" => {
                if let (Some(Value::Curve(c)), Some(f)) = (pos.first().cloned(), pos.get(1).cloned()) {
                    return self.eval_method(Value::Curve(c), "map", vec![f], BTreeMap::new());
                }
                return Ok(Value::Null);
            }
            "curve_add" | "curve_mul" => {
                if let (Some(Value::Curve(a)), Some(b)) = (pos.first(), pos.get(1)) {
                    let is_add = name == "curve_add";
                    let mut xs: Vec<f64> = a.points.iter().map(|p| p.0).collect();
                    if let Value::Curve(bc) = b {
                        xs.extend(bc.points.iter().map(|p| p.0));
                    }
                    xs.sort_by(f64::total_cmp);
                    xs.dedup_by(|u, v| (*u - *v).abs() < 1e-9);
                    let pts = xs
                        .into_iter()
                        .map(|x| {
                            let ya = a.sample(x);
                            let yb = match b {
                                Value::Curve(bc) => bc.sample(x),
                                other => other.as_f64().unwrap_or(if is_add { 0.0 } else { 1.0 }),
                            };
                            (x, if is_add { ya + yb } else { ya * yb })
                        })
                        .collect();
                    return Ok(Value::curve(CurveVal {
                        points: pts,
                        interp: a.interp,
                        x_dim: a.x_dim,
                    }));
                }
                return Ok(Value::Null);
            }
            _ => {}
        }

        // 4. Procedural IR & Audio Inspection builtins
        match name {
            "plate_body_ir" => {
                let rec: &BTreeMap<String, Value> = match pos.first() {
                    Some(Value::Record(r)) => r,
                    _ => &named,
                };
                let low_modes = extract_vec_f32_4(rec.get("low_modes"));
                let f_lo = rec
                    .get("f_lo")
                    .and_then(Value::as_f64)
                    .unwrap_or(90.0) as f32;
                let f_hi = rec
                    .get("f_hi")
                    .and_then(Value::as_f64)
                    .unwrap_or(6500.0) as f32;
                let density = rec
                    .get("density")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.05) as f32;
                let eta_curve = extract_vec_f32_2(rec.get("eta_curve"));
                let direct_ratio = extract_vec_f32_2(rec.get("direct_ratio"));
                let taps = rec
                    .get("taps")
                    .and_then(Value::as_f64)
                    .unwrap_or(4096.0)
                    .max(64.0) as usize;
                let seed = rec
                    .get("seed")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0) as u64;
                return Ok(Value::Ir(ProceduralIrSpec::PlateBody {
                    low_modes,
                    f_lo,
                    f_hi,
                    density,
                    eta_curve,
                    direct_ratio,
                    taps,
                    seed,
                }));
            }
            "modal_ir" => {
                let (modes, taps, direct) = if let Some(Value::Record(r)) = pos.first() {
                    let modes = extract_vec_f32_4(r.get("modes"));
                    let taps = r
                        .get("taps")
                        .or_else(|| r.get("length"))
                        .and_then(Value::as_f64)
                        .unwrap_or(48000.0) as usize;
                    let direct = r.get("direct").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                    (modes, taps, direct)
                } else {
                    let modes = extract_vec_f32_4(pos.first().or_else(|| named.get("modes")));
                    let taps = pos
                        .get(1)
                        .or_else(|| named.get("taps"))
                        .or_else(|| named.get("length"))
                        .and_then(Value::as_f64)
                        .unwrap_or(48000.0) as usize;
                    let direct = pos
                        .get(2)
                        .or_else(|| named.get("direct"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0) as f32;
                    (modes, taps, direct)
                };
                return Ok(Value::Ir(ProceduralIrSpec::ModalBank {
                    modes,
                    taps: taps.max(64),
                    direct,
                }));
            }
            "minphase_ir" => {
                let (pts, taps) = if let Some(Value::Record(r)) = pos.first() {
                    let pts = extract_vec_f32_2(r.get("points").or_else(|| r.get("points_hz_db")));
                    let taps = r.get("taps").and_then(Value::as_f64).unwrap_or(512.0) as usize;
                    (pts, taps)
                } else {
                    let pts = extract_vec_f32_2(
                        pos.first()
                            .or_else(|| named.get("points"))
                            .or_else(|| named.get("points_hz_db")),
                    );
                    let taps = pos
                        .get(1)
                        .or_else(|| named.get("taps"))
                        .and_then(Value::as_f64)
                        .unwrap_or(512.0) as usize;
                    (pts, taps)
                };
                return Ok(Value::Ir(ProceduralIrSpec::MinPhase {
                    points_hz_db: pts,
                    taps: taps.max(16),
                }));
            }
            "audio_info" => {
                let raw = pos
                    .first()
                    .or_else(|| named.get("path"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`audio_info` expects a file path string".to_owned())?;
                let resolved = self.resolve_asset_fs_path(raw);
                let info = read_audio_info(&resolved)?;
                let mut rec = BTreeMap::new();
                rec.insert(
                    "duration_s".into(),
                    Value::Num {
                        value: info.duration_s,
                        dim: DimHint::Seconds,
                    },
                );
                rec.insert("sample_rate".into(), Value::num(info.sample_rate as f64));
                rec.insert("channels".into(), Value::num(info.channels as f64));
                rec.insert("frames".into(), Value::num(info.frames as f64));
                return Ok(Value::record(rec));
            }
            "audio_onsets" => {
                let raw = pos
                    .first()
                    .or_else(|| named.get("path"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`audio_onsets` expects a file path string".to_owned())?;
                let threshold = pos
                    .get(1)
                    .or_else(|| named.get("threshold"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.3);
                let min_gap_s = pos
                    .get(2)
                    .or_else(|| named.get("min_gap_s"))
                    .or_else(|| named.get("min_gap"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.05);
                let max_slices = pos
                    .get(3)
                    .or_else(|| named.get("max_slices"))
                    .and_then(Value::as_f64)
                    .unwrap_or(64.0)
                    .max(1.0) as usize;
                let resolved = self.resolve_asset_fs_path(raw);
                let onsets = detect_audio_onsets(&resolved, threshold, min_gap_s, max_slices)?;
                return Ok(Value::list(
                    onsets
                        .into_iter()
                        .map(|t| Value::Num {
                            value: t,
                            dim: DimHint::Seconds,
                        })
                        .collect(),
                ));
            }
            _ => {}
        }

        // 5. Pattern builders & predicates
        match name {
            "note" => {
                let pitch_midi = pos
                    .first()
                    .or_else(|| named.get("pitch"))
                    .and_then(Value::as_pitch_midi)
                    .unwrap_or(60.0);
                let dur_ticks = pos
                    .get(1)
                    .or_else(|| named.get("dur"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(CANONICAL_PPQ)
                    .max(1);
                let vel = pos
                    .get(2)
                    .or_else(|| named.get("velocity"))
                    .or_else(|| named.get("vel"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.8) as f32;
                let gate = named
                    .get("gate")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.92) as f32;
                let tag = named
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let articulation = named
                    .get("articulation")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let express = named
                    .get("express")
                    .and_then(|v| match v {
                        Value::Record(r) => Some(parse_express_record(r)),
                        _ => None,
                    })
                    .unwrap_or_default();
                let tags = if tag.is_empty() {
                    Vec::new()
                } else {
                    vec![tag.clone()]
                };
                let vg = self.alloc_group();
                return Ok(Value::pattern(PatternVal {
                    notes: vec![PatternNote {
                        at_ticks: 0,
                        dur_ticks,
                        pitch: PitchSpec::Midi(pitch_midi),
                        velocity: vel.clamp(0.0, 1.0),
                        gate: gate.clamp(0.01, 2.0),
                        tag,
                        tags,
                        articulation,
                        glide_s: 0.0,
                        slur: false,
                        tie: false,
                        strum: None,
                        express,
                        cc: Vec::new(),
                        bend: None,
                        ks: None,
                        voicing_group: vg,
                    }],
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                }));
            }
            "rest" => {
                let dur_ticks = pos
                    .first()
                    .or_else(|| named.get("dur"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(CANONICAL_PPQ)
                    .max(0);
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                }));
            }
            "chord" => {
                let pitches: Vec<f64> = match pos.first().or_else(|| named.get("pitches")) {
                    Some(Value::List(xs)) => xs.iter().filter_map(Value::as_pitch_midi).collect(),
                    _ => Vec::new(),
                };
                let dur_ticks = pos
                    .get(1)
                    .or_else(|| named.get("dur"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(CANONICAL_PPQ)
                    .max(1);
                let vel = pos
                    .get(2)
                    .or_else(|| named.get("velocity"))
                    .or_else(|| named.get("vel"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.8) as f32;
                let gate = named
                    .get("gate")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.92) as f32;
                let vg = self.alloc_group();
                let notes = pitches
                    .into_iter()
                    .map(|p| PatternNote {
                        at_ticks: 0,
                        dur_ticks,
                        pitch: PitchSpec::Midi(p),
                        velocity: vel.clamp(0.0, 1.0),
                        gate: gate.clamp(0.01, 2.0),
                        tag: String::new(),
                        tags: Vec::new(),
                        articulation: String::new(),
                        glide_s: 0.0,
                        slur: false,
                        tie: false,
                        strum: None,
                        express: BTreeMap::new(),
                        cc: Vec::new(),
                        bend: None,
                        ks: None,
                        voicing_group: vg,
                    })
                    .collect();
                return Ok(Value::pattern(PatternVal {
                    notes,
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                }));
            }
            "seq" => {
                let items: &[Value] = match pos.first() {
                    Some(Value::List(xs)) => xs.as_slice(),
                    _ => pos.as_slice(),
                };
                let mut cursor: i64 = 0;
                let mut notes = Vec::new();
                let mut gestures = Vec::new();
                let mut modifiers = Vec::new();
                for item in items {
                    if let Value::Pattern(p) = item {
                        let base_group = self.alloc_group();
                        for mut n in p.notes.iter().cloned() {
                            n.at_ticks += cursor;
                            n.voicing_group = base_group.wrapping_add(n.voicing_group);
                            notes.push(n);
                        }
                        for mut g in p.gestures.iter().cloned() {
                            shift_gesture_mut(&mut g, cursor);
                            gestures.push(g);
                        }
                        modifiers.extend(p.modifiers.iter().cloned());
                        cursor += p.span_ticks;
                    }
                }
                return Ok(Value::pattern(PatternVal {
                    notes,
                    span_ticks: cursor,
                    gestures,
                    modifiers,
                }));
            }
            "stack" => {
                let items: &[Value] = match pos.first() {
                    Some(Value::List(xs)) => xs.as_slice(),
                    _ => pos.as_slice(),
                };
                let mut max_span: i64 = 0;
                let mut notes = Vec::new();
                let mut gestures = Vec::new();
                let mut modifiers = Vec::new();
                for item in items {
                    if let Value::Pattern(p) = item {
                        max_span = max_span.max(p.span_ticks);
                        notes.extend(p.notes.iter().cloned());
                        gestures.extend(p.gestures.iter().cloned());
                        modifiers.extend(p.modifiers.iter().cloned());
                    }
                }
                notes.sort_by_key(|n| n.at_ticks);
                return Ok(Value::pattern(PatternVal {
                    notes,
                    span_ticks: max_span,
                    gestures,
                    modifiers,
                }));
            }
            "drums" => {
                let span_ticks = named
                    .get("span")
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_ticks)
                    .unwrap_or_else(|| self.default_meter.bar_ticks().0);
                let voices: BTreeMap<String, f64> = named
                    .get("voices")
                    .or_else(|| pos.get(2))
                    .and_then(|v| match v {
                        Value::Record(r) => Some(
                            r.iter()
                                .filter_map(|(k, val)| val.as_pitch_midi().map(|m| (k.clone(), m)))
                                .collect(),
                        ),
                        _ => None,
                    })
                    .unwrap_or_default();
                let mut notes = Vec::new();
                if let Some(Value::Record(lanes)) = pos.first().or_else(|| named.get("lanes")) {
                    for (lane_name, lane_val) in lanes.iter() {
                        let base_midi = voices
                            .get(lane_name)
                            .copied()
                            .unwrap_or_else(|| default_drum_midi(lane_name));
                        let steps: Vec<char> = match lane_val {
                            Value::Str(s) => s.chars().filter(|c| !c.is_whitespace() && *c != '|').collect(),
                            Value::List(xs) => xs
                                .iter()
                                .filter_map(|x| x.as_str().and_then(|s| s.chars().next()))
                                .collect(),
                            _ => Vec::new(),
                        };
                        if steps.is_empty() {
                            continue;
                        }
                        let step_ticks = (span_ticks / steps.len() as i64).max(1);
                        for (i, ch) in steps.into_iter().enumerate() {
                            let (midi, vel) = match ch {
                                'x' => (base_midi, 0.80_f32),
                                'X' => (base_midi, 0.96_f32),
                                'o' | 'O' => (
                                    if !voices.contains_key(lane_name) && lane_name.contains("hat")
                                    {
                                        46.0
                                    } else {
                                        base_midi
                                    },
                                    0.78_f32,
                                ),
                                'g' | 'G' => (base_midi, 0.35_f32),
                                _ => continue,
                            };
                            let vg = self.alloc_group();
                            notes.push(PatternNote {
                                at_ticks: i as i64 * step_ticks,
                                dur_ticks: step_ticks,
                                pitch: PitchSpec::Midi(midi),
                                velocity: vel,
                                gate: 0.9,
                                tag: lane_name.clone(),
                                tags: vec![lane_name.clone()],
                                articulation: String::new(),
                                glide_s: 0.0,
                                slur: false,
                                tie: false,
                                strum: None,
                                express: BTreeMap::new(),
                                cc: Vec::new(),
                                bend: None,
                                ks: None,
                                voicing_group: vg,
                            });
                        }
                    }
                }
                notes.sort_by_key(|n| n.at_ticks);
                return Ok(Value::pattern(PatternVal {
                    notes,
                    span_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                }));
            }
            "cc_event" => {
                let cc = pos
                    .first()
                    .or_else(|| named.get("cc"))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0)
                    .clamp(0.0, 127.0) as u8;
                let value = pos
                    .get(1)
                    .or_else(|| named.get("value"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let at = pos
                    .get(2)
                    .or_else(|| named.get("at"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(0);
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks: 0,
                    gestures: vec![ScoreGesture::ControlChange {
                        at: ScoreTick(at),
                        cc,
                        value,
                    }],
                    modifiers: Vec::new(),
                }));
            }
            "cc_pattern" => {
                let mut gestures = Vec::new();
                if let Some(Value::List(xs)) = pos.first().or_else(|| named.get("events")) {
                    for item in xs.iter() {
                        match item {
                            Value::Record(r) => {
                                let at = r.get("at").and_then(Value::as_ticks).unwrap_or(0);
                                let cc = r
                                    .get("cc")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(64.0)
                                    .clamp(0.0, 127.0) as u8;
                                let value = r
                                    .get("value")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(0.0) as f32;
                                gestures.push(ScoreGesture::ControlChange {
                                    at: ScoreTick(at),
                                    cc,
                                    value,
                                });
                            }
                            Value::Pattern(p) => {
                                gestures.extend(p.gestures.iter().cloned());
                            }
                            _ => {}
                        }
                    }
                }
                let span_ticks = pos
                    .get(1)
                    .or_else(|| named.get("span"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(0);
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks,
                    gestures,
                    modifiers: Vec::new(),
                }));
            }
            "bend_event" => {
                let semitones = pos
                    .first()
                    .or_else(|| named.get("semitones"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0) as f32;
                let at = pos
                    .get(1)
                    .or_else(|| named.get("at"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(0);
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks: 0,
                    gestures: vec![ScoreGesture::PitchBend {
                        at: ScoreTick(at),
                        semitones,
                    }],
                    modifiers: Vec::new(),
                }));
            }
            "ks_event" => {
                let key = pos
                    .first()
                    .or_else(|| named.get("key"))
                    .and_then(Value::as_pitch_midi)
                    .unwrap_or(24.0)
                    .round()
                    .clamp(0.0, 127.0) as u8;
                let at = pos
                    .get(1)
                    .or_else(|| named.get("at"))
                    .and_then(Value::as_ticks)
                    .unwrap_or(0);
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks: 0,
                    gestures: vec![ScoreGesture::Keyswitch {
                        at: ScoreTick(at),
                        key,
                    }],
                    modifiers: Vec::new(),
                }));
            }
            "section" => {
                let name = pos
                    .first()
                    .or_else(|| named.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`section(name)` requires a section name string".to_owned())?;
                let (spine, sec, start_bar) = self.resolve_section(name)?;
                return Ok(Self::section_to_record(spine, sec, start_bar));
            }
            "sections" => {
                let Some(spine) = self.spine.as_ref() else {
                    return Ok(Value::list(Vec::new()));
                };
                let mut out = Vec::with_capacity(spine.sections.len());
                for (sec, start_bar) in spine.sections.iter().zip(spine.section_start_bars()) {
                    out.push(Self::section_to_record(spine, sec, start_bar));
                }
                return Ok(Value::list(out));
            }
            "at" => {
                let sec_arg = pos
                    .first()
                    .or_else(|| named.get("section"))
                    .or_else(|| named.get("name"))
                    .ok_or_else(|| {
                        "`at(section_name, bar = 1, beat = 1)` requires a section name".to_owned()
                    })?;
                let sec_name = match sec_arg {
                    Value::Str(s) => s.as_str(),
                    Value::Record(r) => r
                        .get("id")
                        .or_else(|| r.get("name"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| "`at(...)` section record is missing `id`/`name`".to_owned())?,
                    _ => {
                        return Err(
                            "`at(section_name, bar = 1, beat = 1)` expects a section name string"
                                .to_owned(),
                        );
                    }
                };
                let (_, sec, _) = self.resolve_section(sec_name)?;
                let bar = named
                    .get("bar")
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                let beat = named
                    .get("beat")
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                // Whole bars come from the section's bar table, so they follow
                // its meter changes; a fraction is of the bar it lands in.
                let bars = sec.bars();
                let whole = (bar - 1.0).floor();
                let (bar_start, bar_len) = match bars.get(whole.max(0.0) as usize) {
                    _ if whole < 0.0 => {
                        let bt = sec.meter.bar_ticks().0;
                        (sec.span.start.0 + whole as i64 * bt, bt)
                    }
                    Some(b) => (b.start.0, b.ticks()),
                    None => {
                        let bt = bars.last().map_or(sec.meter, |b| b.meter).bar_ticks().0;
                        (sec.span.end.0 + (whole as i64 - bars.len() as i64) * bt, bt)
                    }
                };
                let tick = bar_start
                    + ((bar - 1.0 - whole) * bar_len as f64).round() as i64
                    + ((beat - 1.0) * CANONICAL_PPQ as f64).round() as i64;
                return Ok(Value::ticks(tick));
            }
            "harmony" => {
                let sec_arg = pos
                    .first()
                    .or_else(|| named.get("section"))
                    .or_else(|| named.get("name"))
                    .ok_or_else(|| "`harmony(section_name)` requires a section name".to_owned())?;
                let sec_name = match sec_arg {
                    Value::Str(s) => s.as_str(),
                    Value::Record(r) => r
                        .get("id")
                        .or_else(|| r.get("name"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            "`harmony(...)` section record is missing `id`/`name`".to_owned()
                        })?,
                    _ => {
                        return Err(
                            "`harmony(section_name)` expects a section name string".to_owned(),
                        );
                    }
                };
                let (_, sec, _) = self.resolve_section(sec_name)?;
                let octave = named
                    .get("octave")
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(4.0)
                    .round() as i32;
                let base_oct = (octave + 1) * 12;
                let mut out = Vec::with_capacity(sec.harmony.len());
                for (idx, (tick, chord)) in sec.harmony.iter().enumerate() {
                    let next_tick = sec
                        .harmony
                        .get(idx + 1)
                        .map(|(t, _)| *t)
                        .unwrap_or(sec.span.end);
                    let dur_ticks = (next_tick.0 - tick.0).max(0);
                    let root_midi = (base_oct + chord.root.semitone() as i32) as f64;
                    let bass_midi = (base_oct + chord.bass.semitone() as i32) as f64;
                    let tones: Vec<Value> = chord
                        .intervals_semitones
                        .iter()
                        .map(|&iv| Value::Num {
                            value: root_midi + iv as f64,
                            dim: DimHint::Pitch,
                        })
                        .collect();
                    let mut rec = BTreeMap::new();
                    rec.insert("at".into(), Value::ticks(tick.0));
                    rec.insert("local_at".into(), Value::ticks(tick.0 - sec.span.start.0));
                    rec.insert("dur".into(), Value::ticks(dur_ticks));
                    rec.insert("symbol".into(), Value::Str(chord.symbol.clone()));
                    rec.insert(
                        "root".into(),
                        Value::Num {
                            value: root_midi,
                            dim: DimHint::Pitch,
                        },
                    );
                    rec.insert(
                        "bass".into(),
                        Value::Num {
                            value: bass_midi,
                            dim: DimHint::Pitch,
                        },
                    );
                    rec.insert("tones".into(), Value::list(tones));
                    out.push(Value::record(rec));
                }
                return Ok(Value::list(out));
            }
            "window" => {
                let start = pos
                    .first()
                    .or_else(|| named.get("start"))
                    .and_then(Value::as_ticks)
                    .ok_or_else(|| {
                        "`window(start, end, ramp = 0.08beats, floor_db = -76dB)` requires `start`"
                            .to_owned()
                    })?;
                let end = pos
                    .get(1)
                    .or_else(|| named.get("end"))
                    .and_then(Value::as_ticks)
                    .ok_or_else(|| {
                        "`window(start, end, ramp = 0.08beats, floor_db = -76dB)` requires `end`"
                            .to_owned()
                    })?;
                let ramp = named
                    .get("ramp")
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_ticks)
                    .unwrap_or((0.08 * CANONICAL_PPQ as f64).round() as i64);
                let floor_db = named
                    .get("floor_db")
                    .or_else(|| named.get("floor"))
                    .or_else(|| pos.get(3))
                    .and_then(Value::as_f64)
                    .unwrap_or(-76.0);
                let mut rec = BTreeMap::new();
                rec.insert("start".into(), Value::ticks(start));
                rec.insert("end".into(), Value::ticks(end));
                rec.insert("ramp".into(), Value::ticks(ramp.max(0)));
                rec.insert(
                    "floor_db".into(),
                    Value::Num {
                        value: floor_db,
                        dim: DimHint::Db,
                    },
                );
                return Ok(Value::record(rec));
            }
            "json_encode" => {
                let target = pos
                    .first()
                    .or_else(|| named.get("value"))
                    .ok_or_else(|| "`json_encode(value)` requires one argument".to_owned())?;
                let json = value_to_json(target)?;
                let encoded = serde_json::to_string(&json)
                    .map_err(|e| format!("`json_encode` failed: {e}"))?;
                return Ok(Value::Str(encoded));
            }
            "part_lyrics" => {
                let target = pos
                    .first()
                    .or_else(|| named.get("part"))
                    .or_else(|| named.get("pattern"))
                    .ok_or_else(|| {
                        "`part_lyrics(part)` requires a part or pattern argument".to_owned()
                    })?;
                match target {
                    Value::Pattern(p) => return Ok(Value::Str(extract_part_lyrics(p))),
                    Value::Str(name) => {
                        if let Some(Value::Pattern(p)) = self.lookup_var(name, &BTreeMap::new()) {
                            return Ok(Value::Str(extract_part_lyrics(&p)));
                        }
                        return Err(format!("`part_lyrics`: unknown part `{name}`"));
                    }
                    _ => {
                        return Err(
                            "`part_lyrics(part)` expects a part or pattern value".to_owned(),
                        );
                    }
                }
            }
            "span" => {
                let ticks = match pos.first() {
                    Some(Value::Pattern(p)) => p.span_ticks,
                    _ => 0,
                };
                return Ok(Value::ticks(ticks));
            }
            "notes" => {
                if let Some(Value::Pattern(p)) = pos.first() {
                    return Ok(Value::list(
                        p.notes.iter().map(PatternNote::to_record).collect(),
                    ));
                }
                return Ok(Value::list(Vec::new()));
            }
            "from_notes" => {
                let mut notes = Vec::new();
                if let Some(Value::List(xs)) = pos.first() {
                    for x in xs.iter() {
                        if let Value::Record(rec) = x {
                            let mut n = PatternNote::from_record(rec, None);
                            n.voicing_group = self.alloc_group();
                            notes.push(n);
                        }
                    }
                }
                notes.sort_by_key(|n| n.at_ticks);
                let mut p = PatternVal {
                    notes,
                    span_ticks: pos
                        .get(1)
                        .or_else(|| named.get("span"))
                        .and_then(Value::as_ticks)
                        .unwrap_or(0),
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                };
                p.recompute_span();
                return Ok(Value::pattern(p));
            }
            "disjoint" => {
                if let (Some(Value::Pattern(a)), Some(Value::Pattern(b))) = (pos.first(), pos.get(1))
                {
                    for na in &a.notes {
                        let sa = na.at_ticks;
                        let ea = na.end_ticks().max(sa + 1);
                        for nb in &b.notes {
                            let sb = nb.at_ticks;
                            let eb = nb.end_ticks().max(sb + 1);
                            if sa < eb && sb < ea {
                                return Ok(Value::Bool(false));
                            }
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                return Ok(Value::Bool(true));
            }
            "no_notes_in" => {
                if let Some(Value::Pattern(p)) = pos.first() {
                    let start = pos
                        .get(1)
                        .or_else(|| named.get("start"))
                        .and_then(Value::as_ticks)
                        .unwrap_or(0);
                    let end = pos
                        .get(2)
                        .or_else(|| named.get("end"))
                        .and_then(Value::as_ticks)
                        .unwrap_or(start);
                    for n in &p.notes {
                        let ns = n.at_ticks;
                        let ne = n.end_ticks().max(ns + 1);
                        if ns < end && ne > start {
                            return Ok(Value::Bool(false));
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                return Ok(Value::Bool(true));
            }
            "transpose" | "repeat" | "express" | "tag" | "map_notes" | "flat_map_notes"
            | "filter_notes" => {
                if let Some(pat @ Value::Pattern(_)) = pos.first().cloned() {
                    return self.eval_method(
                        pat,
                        name,
                        pos.into_iter().skip(1).collect(),
                        named,
                    );
                }
            }
            _ => {}
        }

        // 6. Performance modifiers (used in `with ...` and `.with(...)`)
        match name {
            "gate" => {
                if let Some(pat @ Value::Pattern(_)) = pos.first().cloned() {
                    return self.eval_method(
                        pat,
                        "gate",
                        pos.into_iter().skip(1).collect(),
                        named,
                    );
                }
                let ratio = pos
                    .first()
                    .or_else(|| named.get("ratio"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.92);
                return Ok(Value::Modifier(PerformModifier::Gate { ratio }));
            }
            "strum" => {
                let mut dir = StrumDirection::Down;
                let mut step_s = 0.004;
                for v in &pos {
                    match v {
                        Value::Str(s) if s == "up" => dir = StrumDirection::Up,
                        Value::Str(s) if s == "down" => dir = StrumDirection::Down,
                        Value::Num { value, .. } => step_s = *value,
                        _ => {}
                    }
                }
                if let Some(Value::Str(s)) = named.get("direction").or_else(|| named.get("dir")) {
                    if s == "up" {
                        dir = StrumDirection::Up;
                    }
                }
                if let Some(v) = named.get("step").or_else(|| named.get("time")).and_then(Value::as_f64) {
                    step_s = v;
                }
                return Ok(Value::Modifier(PerformModifier::Strum {
                    direction: dir,
                    step_s,
                }));
            }
            "humanize" => {
                let timing_s = named
                    .get("timing")
                    .or_else(|| named.get("time"))
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.008);
                let velocity = named
                    .get("velocity")
                    .or_else(|| named.get("vel"))
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.06) as f32;
                let seed = named
                    .get("seed")
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0) as u64;
                return Ok(Value::Modifier(PerformModifier::Humanize {
                    timing_s,
                    velocity,
                    seed,
                }));
            }
            "swing" => {
                let ratio = named
                    .get("ratio")
                    .or_else(|| named.get("amount"))
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.6);
                let grid_beats = named
                    .get("grid")
                    .or_else(|| pos.get(1))
                    .map(|v| match v {
                        Value::Num {
                            value,
                            dim: DimHint::Ticks,
                        } => value / CANONICAL_PPQ as f64,
                        other => other.as_f64().unwrap_or(0.5),
                    })
                    .unwrap_or(0.5);
                return Ok(Value::Modifier(PerformModifier::Swing {
                    ratio: ratio.clamp(0.0, 1.0),
                    grid_beats: grid_beats.max(0.0625),
                }));
            }
            "groove" => {
                let timing_offsets_s = extract_f64_list(
                    named
                        .get("timing")
                        .or_else(|| named.get("offsets"))
                        .or_else(|| pos.first()),
                );
                let velocity_scales = extract_f64_list(
                    named
                        .get("velocities")
                        .or_else(|| named.get("vel"))
                        .or_else(|| pos.get(1)),
                )
                .into_iter()
                .map(|v| v as f32)
                .collect();
                let grid_beats = named
                    .get("grid")
                    .or_else(|| pos.get(2))
                    .map(|v| match v {
                        Value::Num {
                            value,
                            dim: DimHint::Ticks,
                        } => value / CANONICAL_PPQ as f64,
                        other => other.as_f64().unwrap_or(0.25),
                    })
                    .unwrap_or(0.25);
                return Ok(Value::Modifier(PerformModifier::Groove {
                    timing_offsets_s,
                    velocity_scales,
                    grid_beats: grid_beats.max(0.0625),
                }));
            }
            "displace" | "pocket" => {
                let offset_s = named
                    .get("offset")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                return Ok(Value::Modifier(PerformModifier::Displace { offset_s }));
            }
            "rubato" => {
                let amount_s = named
                    .get("amount")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.025);
                let period_beats = named
                    .get("period")
                    .or_else(|| pos.get(1))
                    .map(|v| match v {
                        Value::Num {
                            value,
                            dim: DimHint::Ticks,
                        } => value / CANONICAL_PPQ as f64,
                        other => other.as_f64().unwrap_or(8.0),
                    })
                    .unwrap_or(8.0);
                return Ok(Value::Modifier(PerformModifier::Rubato {
                    amount_s,
                    period_beats: period_beats.max(0.25),
                }));
            }
            "flam" => {
                let grace_offset_s = named
                    .get("offset")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.025);
                let velocity_scale = named
                    .get("velocity")
                    .or_else(|| named.get("vel"))
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.55) as f32;
                return Ok(Value::Modifier(PerformModifier::Flam {
                    grace_offset_s,
                    velocity_scale,
                }));
            }
            "roll" => {
                let subdivisions = named
                    .get("subdivisions")
                    .or_else(|| named.get("count"))
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(4.0)
                    .round()
                    .max(2.0) as u32;
                let start_vel_scale = named
                    .get("start")
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.5) as f32;
                let end_vel_scale = named
                    .get("end")
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0) as f32;
                return Ok(Value::Modifier(PerformModifier::Roll {
                    subdivisions,
                    start_vel_scale,
                    end_vel_scale,
                }));
            }
            "dynamics" => {
                let (start_scale, end_scale) = if let Some(Value::Range { start, end, .. }) = pos.first() {
                    (*start as f32, *end as f32)
                } else {
                    (
                        named
                            .get("start")
                            .or_else(|| named.get("from"))
                            .or_else(|| pos.first())
                            .and_then(Value::as_f64)
                            .unwrap_or(0.7) as f32,
                        named
                            .get("end")
                            .or_else(|| named.get("to"))
                            .or_else(|| pos.get(1))
                            .and_then(Value::as_f64)
                            .unwrap_or(1.0) as f32,
                    )
                };
                return Ok(Value::Modifier(PerformModifier::Dynamics {
                    start_scale,
                    end_scale,
                }));
            }
            "pedal" => {
                let cc = named
                    .get("cc")
                    .and_then(Value::as_f64)
                    .unwrap_or(64.0)
                    .clamp(0.0, 127.0) as u8;
                let re_pedal_gap_s = named
                    .get("gap")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.04);
                let half_pedal = named
                    .get("level")
                    .or_else(|| named.get("depth"))
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0) as f32;
                return Ok(Value::Modifier(PerformModifier::Pedal {
                    cc,
                    re_pedal_gap_s,
                    half_pedal: half_pedal.clamp(0.0, 1.0),
                }));
            }
            "releases" => {
                let release_pitch_offset = named
                    .get("offset")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let velocity_scale = named
                    .get("velocity")
                    .or_else(|| named.get("vel"))
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.45) as f32;
                let duration_s = named
                    .get("dur")
                    .or_else(|| named.get("duration"))
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.08);
                return Ok(Value::Modifier(PerformModifier::Releases {
                    release_pitch_offset,
                    velocity_scale,
                    duration_s,
                }));
            }
            "vibrato" => {
                let rate_hz = named
                    .get("rate")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(5.5);
                let depth_cents = named
                    .get("depth")
                    .or_else(|| pos.get(1))
                    .map(|v| match v {
                        Value::Num {
                            value,
                            dim: DimHint::Semitones,
                        } => value * 100.0,
                        other => other.as_f64().unwrap_or(25.0),
                    })
                    .unwrap_or(25.0);
                let delay_s = named
                    .get("delay")
                    .or_else(|| pos.get(2))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.18);
                return Ok(Value::Modifier(PerformModifier::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                }));
            }
            "slur" => {
                let glide_s = named
                    .get("glide")
                    .or_else(|| pos.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.035);
                return Ok(Value::Modifier(PerformModifier::Slur { glide_s }));
            }
            "accent_bar_start" => {
                let boost = pos
                    .first()
                    .or_else(|| named.get("boost"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.12) as f32;
                return Ok(Value::Modifier(PerformModifier::AccentBarStart { boost }));
            }
            _ => {}
        }

        // 7. First-class Device constructors (`fx`, `rack`, `kit`, `sampler.sfz`, `sampler.zones`, `plugin`, + all 40 builtins)
        match name {
            "fx" => {
                let raw_id = pos
                    .first()
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`fx(type_id, params)` expects a device type_id string".to_owned())?;
                let type_id = resolve_builtin_type_id(raw_id).unwrap_or(raw_id);
                let mut merged = named;
                if let Some(Value::Record(r)) = pos.get(1) {
                    for (k, v) in r.iter() {
                        merged.insert(k.clone(), v.clone());
                    }
                }
                return Ok(Value::Device(Rc::new(self.build_builtin_device(
                    type_id,
                    Vec::new(),
                    merged,
                )?)));
            }
            "rack" | "fx.rack" => {
                return Ok(Value::Device(Rc::new(self.build_rack_device(pos, named)?)));
            }
            "kit" | "synth.kit" => {
                return Ok(Value::Device(Rc::new(self.build_kit_device(pos, named)?)));
            }
            "sampler.sfz" => {
                return Ok(Value::Device(Rc::new(self.build_sfz_device(pos, named)?)));
            }
            "sampler.zones" => {
                return Ok(Value::Device(Rc::new(self.build_zones_device(pos, named)?)));
            }
            "plugin" | "clap" | "vst3" => {
                return Ok(Value::Device(Rc::new(self.build_plugin_device(pos, named))));
            }
            _ => {}
        }

        if let Some(type_id) = resolve_builtin_type_id(name) {
            return Ok(Value::Device(Rc::new(
                self.build_builtin_device(type_id, pos, named)?,
            )));
        }

        // Fallback: treat unknown device call as custom DeviceVal (keeps backwards compatibility)
        Ok(Value::Device(Rc::new(self.build_builtin_device(
            name, pos, named,
        )?)))
    }

    fn build_builtin_device(
        &self,
        type_id: &str,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let spec = self.builtins.get(type_id).cloned().unwrap_or_else(|| DeviceSpec {
            type_id: type_id.to_owned(),
            category: DeviceCategory::Instrument,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: Vec::new(),
            supports_exact_checkpoint: true,
        });
        let mut param_values: Vec<(ParamIdx, f32)> = spec
            .params
            .iter()
            .map(|p| (p.index, p.default_value))
            .collect();
        let mut voice_mode = None;
        let mut asset_path = None;
        let mut extra: Option<Box<DeviceExtraSpec>> = None;
        let mut sidechain = None;
        let mut custom_id: Option<String> = None;
        let mut vocal_opts: Option<VocalSynthOptions> = None;

        let mut param_pos = 0usize;
        for v in pos {
            match v {
                Value::Ir(ir) => {
                    extra
                        .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
                        .procedural_ir = Some(ir);
                }
                Value::Str(s) if type_id == "vocal.synth" => {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        let opts = vocal_opts.get_or_insert_with(VocalSynthOptions::default);
                        if trimmed.ends_with(".wav")
                            || trimmed.ends_with(".flac")
                            || trimmed.contains('/')
                        {
                            opts.prompt_wav = Some(trimmed.to_owned());
                        } else {
                            opts.voice = Some(trimmed.to_owned());
                        }
                    }
                }
                Value::Str(s) if type_id.starts_with("sampler.") || type_id == "fx.convolution" => {
                    asset_path = Some(s);
                }
                Value::Record(rec) if type_id == "vocal.synth" => {
                    let mut opts = vocal_opts.take().unwrap_or_default();
                    for (rk, rv) in rec.iter() {
                        if !apply_vocal_synth_kv(&mut opts, rk, rv)
                            && let Some(pidx) = resolve_param_idx(&spec, rk)
                        {
                            let pid = spec
                                .params
                                .iter()
                                .find(|p| p.index == pidx)
                                .map(|p| p.id.as_str())
                                .unwrap_or(rk.as_str());
                            if let Some(f) = rv.to_device_param_f32(pid) {
                                set_param(&mut param_values, pidx, f);
                            }
                        }
                    }
                    if !opts.is_empty() {
                        vocal_opts = Some(opts);
                    }
                }
                Value::Record(rec) => {
                    for (k, rv) in rec.iter() {
                        self.apply_device_kv(
                            &spec,
                            k,
                            rv,
                            &mut param_values,
                            &mut voice_mode,
                            &mut asset_path,
                            &mut extra,
                            &mut sidechain,
                            &mut custom_id,
                            &mut vocal_opts,
                        )?;
                    }
                }
                other => {
                    if param_pos == 0
                        && matches!(spec.type_id.as_str(), "synth.studio" | "sampler.clean_strat")
                        && spec.params.len() > 1
                    {
                        if let Some(f) = other.as_f64() {
                            let idx = if f > 24.0 {
                                ParamIdx(1)
                            } else {
                                spec.params[0].index
                            };
                            set_param(&mut param_values, idx, f as f32);
                        }
                    } else if let Some(p) = spec.params.get(param_pos) {
                        if let Some(f) = other.to_device_param_f32(&p.id) {
                            set_param(&mut param_values, p.index, f);
                        }
                    }
                    param_pos += 1;
                }
            }
        }
        for (k, v) in named {
            self.apply_device_kv(
                &spec,
                &k,
                &v,
                &mut param_values,
                &mut voice_mode,
                &mut asset_path,
                &mut extra,
                &mut sidechain,
                &mut custom_id,
                &mut vocal_opts,
            )?;
        }

        let short_name = custom_id.unwrap_or_else(|| {
            type_id
                .strip_prefix("fx.")
                .or_else(|| type_id.strip_prefix("synth."))
                .or_else(|| type_id.strip_prefix("sampler."))
                .unwrap_or(type_id)
                .to_owned()
        });

        Ok(DeviceVal {
            short_name,
            spec,
            param_values,
            voice_mode,
            patch: None,
            asset_path,
            plugin_bundle_id: None,
            extra,
            sidechain,
            kit_pads: None,
            vocal_opts: vocal_opts.filter(|o| !o.is_empty()),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_device_kv(
        &self,
        spec: &DeviceSpec,
        k: &str,
        v: &Value,
        param_values: &mut Vec<(ParamIdx, f32)>,
        voice_mode: &mut Option<VoiceMode>,
        asset_path: &mut Option<String>,
        extra: &mut Option<Box<DeviceExtraSpec>>,
        sidechain: &mut Option<(String, f32)>,
        custom_id: &mut Option<String>,
        vocal_opts: &mut Option<VocalSynthOptions>,
    ) -> Result<(), String> {
        if spec.type_id == "vocal.synth" {
            if matches!(k, "opts" | "synth_opts")
                && let Value::Record(rec) = v
            {
                let mut opts = vocal_opts.take().unwrap_or_default();
                for (rk, rv) in rec.iter() {
                    if !apply_vocal_synth_kv(&mut opts, rk, rv)
                        && let Some(pidx) = resolve_param_idx(spec, rk)
                    {
                        let pid = spec
                            .params
                            .iter()
                            .find(|p| p.index == pidx)
                            .map(|p| p.id.as_str())
                            .unwrap_or(rk.as_str());
                        if let Some(f) = rv.to_device_param_f32(pid) {
                            set_param(param_values, pidx, f);
                        }
                    }
                }
                if !opts.is_empty() {
                    *vocal_opts = Some(opts);
                }
                return Ok(());
            }
            let mut opts = vocal_opts.take().unwrap_or_default();
            let matched = apply_vocal_synth_kv(&mut opts, k, v);
            if !opts.is_empty() {
                *vocal_opts = Some(opts);
            }
            if matched {
                return Ok(());
            }
        }
        match k {
            "id" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    *custom_id = Some(s.to_owned());
                }
            }
            "voice_mode" => {
                *voice_mode = parse_voice_mode(v);
            }
            "sidechain" => {
                if spec.sidechain_in_channels == 0 {
                    return Err(format!(
                        "device `{}` does not accept a `sidechain` input",
                        spec.type_id
                    ));
                }
                match v {
                    Value::SendAt { target, gain_db } => {
                        *sidechain = Some((target.clone(), *gain_db));
                    }
                    Value::Str(s) if !s.is_empty() => {
                        *sidechain = Some((s.clone(), 0.0));
                    }
                    Value::Pattern(p) => {
                        if let Some(name) = self.part_pattern_name(p)
                            && !name.is_empty()
                        {
                            *sidechain = Some((name.to_owned(), 0.0));
                        }
                    }
                    _ => {}
                }
            }
            "decay" | "decay_s" if spec.type_id == "fx.reverb" => {
                if let Some(seconds) = v.as_f64() {
                    let feedback = (-6.9078 * 1423. / (seconds.max(0.01) * 48000.)).exp();
                    set_param(param_values, ParamIdx(0), feedback as f32);
                }
            }
            "damping_hz" if spec.type_id == "fx.reverb" => {
                if let Some(hz) = v.as_f64() {
                    let pole = (-std::f64::consts::TAU * hz.max(0.) / 48000.).exp();
                    set_param(param_values, ParamIdx(1), pole as f32);
                }
            }
            "drive_db" if spec.type_id == "fx.drive" => {
                if let Some(db) = v.as_f64() {
                    set_param(param_values, ParamIdx(0), 10_f64.powf(db / 20.) as f32);
                }
            }
            "up_ratio" if spec.type_id == "fx.comp" => {
                if let Some(ratio) = v.as_f64() {
                    set_param(param_values, ParamIdx(7), ratio as f32);
                    // An explicit ratio enables v1-style upward compression.
                    if param_values
                        .iter()
                        .find(|(idx, _)| *idx == ParamIdx(5))
                        .is_some_and(|(_, x)| *x == 0.)
                    {
                        set_param(param_values, ParamIdx(5), f32::from(ratio > 1.));
                    }
                }
            }
            "time" | "time_s" if spec.type_id == "fx.delay" => {
                if let Value::Num { value, dim } = v {
                    let seconds = if *dim == DimHint::Ticks {
                        (*value / CANONICAL_PPQ as f64) * 60.0 / self.current_bpm()
                    } else {
                        *value
                    };
                    set_param(param_values, ParamIdx(0), seconds as f32);
                }
            }
            "slice" | "slice_s" if spec.type_id == "fx.stutter" => {
                if let Value::Num { value, dim } = v {
                    let seconds = if *dim == DimHint::Ticks {
                        (*value / CANONICAL_PPQ as f64) * 60.0 / self.current_bpm()
                    } else {
                        *value
                    };
                    set_param(param_values, ParamIdx(1), seconds as f32);
                }
            }
            "release_ms" if spec.type_id == "sampler.zones" => {
                if let Some(ms) = v.to_device_param_f32("release_ms") {
                    set_param(param_values, ParamIdx(2), ms * 0.001);
                }
            }
            "asset" | "sfz" | "path" => {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    *asset_path = Some(s.to_owned());
                    if spec.type_id == "vocal.synth" {
                        let opts = vocal_opts.get_or_insert_with(VocalSynthOptions::default);
                        if opts.prompt_wav.is_none() {
                            opts.prompt_wav = Some(s.to_owned());
                        }
                    }
                }
            }
            "ir" => match v {
                Value::Ir(ir) => {
                    extra
                        .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
                        .procedural_ir = Some(ir.clone());
                }
                Value::Str(s) => *asset_path = Some(s.clone()),
                _ => {}
            },
            other => {
                if let Some(pidx) = resolve_param_idx(spec, other) {
                    let pid = spec
                        .params
                        .iter()
                        .find(|p| p.index == pidx)
                        .map(|p| p.id.as_str())
                        .unwrap_or(other);
                    if let Some(f) = v.to_device_param_f32(pid) {
                        set_param(param_values, pidx, f);
                    }
                } else if spec.type_id == "vocal.synth" {
                    let valid_params: Vec<&str> =
                        spec.params.iter().map(|p| p.id.as_str()).collect();
                    return Err(format!(
                        "unknown parameter `{other}` for device `vocal.synth` (valid parameters: prompt_wav, prompt_text, control_mode, cfg, steps, seed, phrase_gap_s, scoop_cents, fall_cents, voice, opts, {})",
                        valid_params.join(", ")
                    ));
                } else if self.builtins.contains_key(&spec.type_id) {
                    let valid_params: Vec<&str> =
                        spec.params.iter().map(|p| p.id.as_str()).collect();
                    return Err(format!(
                        "unknown parameter `{other}` for device `{}` (valid parameters: {})",
                        spec.type_id,
                        valid_params.join(", ")
                    ));
                }
            }
        }
        Ok(())
    }

    fn build_rack_device(
        &self,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let mut dev_named = named.clone();
        dev_named.remove("branches");
        dev_named.remove("mods");
        dev_named.remove("modulations");
        let mut base = self.build_builtin_device("fx.rack", Vec::new(), dev_named)?;
        let branches_val = pos
            .first()
            .or_else(|| named.get("branches"))
            .cloned()
            .unwrap_or_else(|| Value::list(Vec::new()));
        let mods_val = named
            .get("mods")
            .or_else(|| named.get("modulations"))
            .or_else(|| pos.get(1))
            .cloned()
            .unwrap_or_else(|| Value::list(Vec::new()));

        let mut branches = Vec::new();
        let mut sub_node_id = 1u32;
        if let Value::List(bs) = branches_val {
            for (bi, b) in bs.iter().enumerate() {
                match b {
                    Value::Device(d) => {
                        let nid = NodeId(sub_node_id);
                        sub_node_id += 1;
                        let (inst, _) = (**d).clone().into_instance(nid, format!("rack.b{bi}.d0"));
                        branches.push(RackBranchSpec {
                            devices: vec![inst],
                            gain_db: 0.0,
                            pan: 0.0,
                        });
                    }
                    Value::List(chain) => {
                        let devs = flatten_device_values(chain, bi, &mut sub_node_id);
                        branches.push(RackBranchSpec {
                            devices: devs,
                            gain_db: 0.0,
                            pan: 0.0,
                        });
                    }
                    Value::Record(r) => {
                        let gain_db = r
                            .get("gain_db")
                            .or_else(|| r.get("gain"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0) as f32;
                        let pan = r.get("pan").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                        let chain = match r.get("devices").or_else(|| r.get("chain")) {
                            Some(Value::List(xs)) => xs.as_slice().to_vec(),
                            Some(d @ Value::Device(_)) => vec![d.clone()],
                            _ => Vec::new(),
                        };
                        let devs = flatten_device_values(&chain, bi, &mut sub_node_id);
                        branches.push(RackBranchSpec {
                            devices: devs,
                            gain_db,
                            pan,
                        });
                    }
                    _ => {}
                }
            }
        }

        let mut modulations = Vec::new();
        if let Value::List(ms) = mods_val {
            for m in ms.iter() {
                if let Value::Record(r) = m {
                    let source = match r
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("lfo_sine")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "lfo_triangle" | "triangle" | "tri" => RackModSource::LfoTriangle,
                        "lfo_saw" | "saw" => RackModSource::LfoSaw,
                        "lfo_square" | "square" => RackModSource::LfoSquare,
                        "envelope_follower" | "env" | "follower" => RackModSource::EnvelopeFollower,
                        _ => RackModSource::LfoSine,
                    };
                    let (branch_index, device_index, param_id) = match r.get("target") {
                        Some(Value::Str(s)) => {
                            let parts: Vec<&str> = s.split('.').collect();
                            if parts.len() >= 3 {
                                (
                                    parts[0].parse::<u16>().unwrap_or(0),
                                    parts[1].parse::<u16>().unwrap_or(0),
                                    parts[2..].join("."),
                                )
                            } else {
                                (0, 0, s.clone())
                            }
                        }
                        Some(Value::Record(tr)) => (
                            tr.get("branch").and_then(Value::as_f64).unwrap_or(0.0) as u16,
                            tr.get("device").and_then(Value::as_f64).unwrap_or(0.0) as u16,
                            tr.get("param")
                                .and_then(Value::as_str)
                                .unwrap_or("gain_db")
                                .to_owned(),
                        ),
                        _ => (0, 0, String::new()),
                    };
                    let param = branches
                        .get(branch_index as usize)
                        .and_then(|br| br.devices.get(device_index as usize))
                        .and_then(|dev| resolve_param_idx(&dev.spec, &param_id))
                        .unwrap_or(ParamIdx(0));
                    let base_value = r
                        .get("base")
                        .or_else(|| r.get("base_value"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0) as f32;
                    let rate_hz = r
                        .get("rate_hz")
                        .or_else(|| r.get("rate"))
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0) as f32;
                    let depth = r.get("depth").and_then(Value::as_f64).unwrap_or(0.5) as f32;
                    let phase = r.get("phase").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                    let attack_ms = r
                        .get("attack_ms")
                        .or_else(|| r.get("attack"))
                        .and_then(|v| v.to_device_param_f32("attack_ms"))
                        .unwrap_or(10.0);
                    let release_ms = r
                        .get("release_ms")
                        .or_else(|| r.get("release"))
                        .and_then(|v| v.to_device_param_f32("release_ms"))
                        .unwrap_or(80.0);
                    modulations.push(RackModSpec {
                        source,
                        target: RackModTarget {
                            branch_index,
                            device_index,
                            param,
                            param_id,
                        },
                        base_value,
                        rate_hz,
                        depth,
                        phase,
                        attack_ms,
                        release_ms,
                    });
                }
            }
        }

        base.extra
            .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
            .rack = Some(RackSpec {
            branches,
            modulations,
        });
        Ok(base)
    }

    fn build_kit_device(
        &self,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let mut dev_named = named.clone();
        dev_named.remove("voices");
        let mut base = self.build_builtin_device("synth.kit", Vec::new(), dev_named)?;
        let mut pads = Vec::new();
        let src = pos
            .first()
            .or_else(|| named.get("voices"))
            .cloned()
            .unwrap_or(Value::Null);

        match src {
            Value::Record(map) => {
                for (name, val) in map.iter() {
                    pads.push(parse_kit_pad(name, val)?);
                }
            }
            Value::List(xs) => {
                for (i, val) in xs.iter().enumerate() {
                    if let Value::Record(r) = val {
                        let vname = r
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("voice{i}"));
                        pads.push(parse_kit_pad(&vname, val)?);
                    } else {
                        return Err(format!(
                            "kit list entry {i} must be a pad record (got `{val:?}`)"
                        ));
                    }
                }
            }
            Value::Null => {}
            other => {
                return Err(format!(
                    "`kit(...)` expects a record or list of pad definitions (got `{other:?}`)"
                ));
            }
        }

        let voices: Vec<KitVoiceSpec> = pads
            .iter()
            .filter_map(KitPadVal::to_kit_voice_spec)
            .collect();
        base.extra
            .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
            .kit = Some(KitSpec { voices });
        base.kit_pads = Some(pads);
        Ok(base)
    }

    fn build_sfz_device(
        &self,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let mut merged = named;
        let mut opts_rec = BTreeMap::new();
        let mut path_str = None;
        for v in pos {
            match v {
                Value::Str(s) if path_str.is_none() => path_str = Some(s),
                Value::Record(r) => {
                    for (k, rv) in r.iter() {
                        opts_rec.insert(k.clone(), rv.clone());
                    }
                }
                _ => {}
            }
        }
        for (k, v) in opts_rec {
            merged.entry(k).or_insert(v);
        }
        let mut dev_named = merged.clone();
        for meta_key in [
            "defines",
            "source_overlays",
            "overlays",
            "articulations",
            "default_articulation",
            "max_voices",
        ] {
            dev_named.remove(meta_key);
        }
        let mut base = self.build_builtin_device("sampler.sfz", Vec::new(), dev_named)?;
        if let Some(p) = path_str {
            base.asset_path = Some(p);
        }

        let mut sfz_opts = SfzProgramOptions::default();
        let mut has_opts = false;
        if let Some(Value::Record(defs)) = merged.get("defines") {
            has_opts = true;
            for (k, v) in defs.iter() {
                sfz_opts.defines.insert(k.clone(), value_to_key(v));
            }
        }
        if let Some(Value::Record(ovs)) = merged
            .get("source_overlays")
            .or_else(|| merged.get("overlays"))
        {
            has_opts = true;
            for (k, v) in ovs.iter() {
                sfz_opts.source_overlays.insert(k.clone(), value_to_key(v));
            }
        }
        if let Some(Value::Record(arts)) = merged.get("articulations") {
            has_opts = true;
            for (k, v) in arts.iter() {
                match v {
                    Value::Num { value, .. } => {
                        sfz_opts
                            .articulations
                            .insert(k.clone(), (Some(value.round().clamp(0.0, 127.0) as u8), Vec::new()));
                    }
                    Value::Record(ar) => {
                        let key = ar
                            .get("key")
                            .and_then(Value::as_pitch_midi)
                            .map(|m| m.round().clamp(0.0, 127.0) as u8);
                        let mut ccs = Vec::new();
                        if let Some(Value::List(xs)) = ar.get("cc") {
                            for x in xs.iter() {
                                if let Value::List(pair) = x {
                                    if pair.len() >= 2 {
                                        if let (Some(c), Some(val)) =
                                            (pair[0].as_f64(), pair[1].as_f64())
                                        {
                                            ccs.push((
                                                c.clamp(0.0, 127.0) as u8,
                                                val.clamp(0.0, 127.0) as u8,
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                        sfz_opts.articulations.insert(k.clone(), (key, ccs));
                    }
                    _ => {}
                }
            }
        }
        if let Some(s) = merged.get("default_articulation").and_then(Value::as_str) {
            has_opts = true;
            sfz_opts.default_articulation = Some(s.to_owned());
        }
        if let Some(mv) = merged.get("max_voices").and_then(Value::as_f64) {
            has_opts = true;
            sfz_opts.max_voices = mv.round().clamp(1.0, 1024.0) as u16;
        }
        if has_opts {
            base.extra
                .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
                .sfz_options = Some(sfz_opts);
        }
        Ok(base)
    }

    fn build_zones_device(
        &self,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let mut merged = named;
        let zones_val = pos
            .first()
            .or_else(|| merged.get("zones"))
            .cloned()
            .unwrap_or_else(|| Value::list(Vec::new()));
        if let Some(Value::Record(r)) = pos.get(1) {
            for (k, v) in r.iter() {
                merged.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        merged.remove("zones");
        merged.remove("max_voices");
        let mut base = self.build_builtin_device("sampler.zones", Vec::new(), merged)?;
        let mut zones = Vec::new();
        if let Value::List(xs) = zones_val {
            for x in xs.iter() {
                if let Value::Record(r) = x {
                    zones.push(record_to_sample_zone(r));
                }
            }
        }
        base.extra
            .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
            .zones = zones;
        Ok(base)
    }

    fn build_plugin_device(&self, pos: Vec<Value>, named: BTreeMap<String, Value>) -> DeviceVal {
        let mut merged = named;
        let mut bundle_id = None;
        for v in pos {
            match v {
                Value::Str(s) if bundle_id.is_none() => bundle_id = Some(s),
                Value::Record(r) => {
                    for (k, rv) in r.iter() {
                        merged.entry(k.clone()).or_insert_with(|| rv.clone());
                    }
                }
                _ => {}
            }
        }
        let has_positional_bundle = bundle_id.is_some();
        let id = bundle_id
            .or_else(|| merged.get("id").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "plugin".to_owned());
        let short_name = if has_positional_bundle {
            merged
                .get("id")
                .or_else(|| merged.get("alias"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| id.clone())
        } else {
            merged
                .get("alias")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| id.clone())
        };

        let mut extra = DeviceExtraSpec::default();
        if let Some(s) = merged.get("state").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            extra.plugin_state_path = Some(s.to_owned());
        }
        if let Some(s) = merged
            .get("state_nih_json")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extra.plugin_state_nih_json = Some(s.to_owned());
        }
        if let Some(b) = merged.get("offline") {
            extra.offline_render = b.as_bool();
        }
        if let Some(b) = merged.get("legato_notes") {
            extra.plugin_legato_notes = b.as_bool();
        } else if let Some(mode) = merged.get("glide_mode").and_then(Value::as_str) {
            extra.plugin_legato_notes = matches!(
                mode.to_ascii_lowercase().as_str(),
                "legato" | "note" | "note_on" | "retrigger"
            );
        }
        if let Some(br) = merged.get("bend_range") {
            match br {
                Value::Num { value, .. } if value.is_finite() => {
                    let s = *value as f32;
                    extra.plugin_bend_range = Some((s, s));
                }
                Value::Record(r) => {
                    let up = r.get("up").and_then(Value::as_f64).unwrap_or(2.0) as f32;
                    let down = r.get("down").and_then(Value::as_f64).unwrap_or(up as f64) as f32;
                    extra.plugin_bend_range = Some((up, down));
                }
                _ => {}
            }
        }
        if let Some(ks) = merged
            .get("keyswitch_mode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extra.plugin_keyswitch_mode = Some(ks.to_ascii_lowercase());
        }
        let param_value_f64 = |v: &Value| -> Option<f64> {
            match v {
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => v.as_f64(),
            }
        };
        if let Some(Value::Record(params)) = merged.get("params") {
            for (k, v) in params.iter() {
                if let Some(f) = param_value_f64(v) {
                    if let Some(pid) = k.strip_prefix('p').and_then(|s| s.parse::<u32>().ok()) {
                        extra.clap_param_values.push((pid, f));
                    } else {
                        extra.plugin_named_params.push((k.clone(), f));
                    }
                }
            }
        }
        // Also accept direct `p<u32>` named keys in top-level record
        for (k, v) in &merged {
            if let Some(pid) = k.strip_prefix('p').and_then(|s| s.parse::<u32>().ok())
                && let Some(f) = param_value_f64(v)
            {
                extra.clap_param_values.push((pid, f));
            }
        }
        let voice_mode = merged.get("voice_mode").and_then(parse_voice_mode);
        let sidechain = merged.get("sidechain").and_then(|v| match v {
            Value::SendAt { target, gain_db } => Some((target.clone(), *gain_db)),
            Value::Str(s) if !s.is_empty() => Some((s.clone(), 0.0)),
            _ => None,
        });

        let spec = DeviceSpec {
            type_id: format!("plugin.{id}"),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: if sidechain.is_some() { 2 } else { 0 },
            params: Vec::new(),
            supports_exact_checkpoint: false,
        };
        DeviceVal {
            short_name,
            spec,
            param_values: Vec::new(),
            voice_mode,
            patch: None,
            asset_path: None,
            plugin_bundle_id: Some(id),
            extra: Some(Box::new(extra)),
            sidechain,
            kit_pads: None,
            vocal_opts: None,
        }
    }

    /// Evaluates a first-class `score { ... }` expression into a `Value::Pattern`.
    pub fn eval_score_block(
        &mut self,
        score: &ScoreBlock,
        locals: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let mut frame = ScoreFrame::value();
        self.eval_score_block_framed(score, locals, &mut frame)
            .map(Value::pattern)
    }

    /// Reads `score { ... }` notation into a pattern. This is the one lowering
    /// of score notation, shared by part blocks and pattern values; `frame`
    /// says which (see [`crate::score_lower`]).
    pub fn eval_score_block_framed(
        &mut self,
        score: &ScoreBlock,
        locals: &BTreeMap<String, Value>,
        frame: &mut ScoreFrame,
    ) -> Result<PatternVal, String> {
        let mut cursor: i64 = 0;
        let mut current_dur: i64 = CANONICAL_PPQ;
        let mut current_vel: f32 = 0.80;
        let mut notes: Vec<PatternNote> = Vec::new();
        let mut gestures: Vec<ScoreGesture> = Vec::new();
        let mut in_slur = false;

        let mut bar_number = 0usize;
        for seg in &score.segments {
            for _ in 0..seg.repeat.max(1) {
                for bar in &seg.bars {
                    bar_number += 1;
                    let bar_start = cursor;
                    let (meter, bar_ticks) = frame.grid.bar_at(bar_start, self.default_meter);
                    let literal = literal_bar_ticks(bar, current_dur);
                    for item in &bar.items {
                        match item {
                            ScoreItem::Rest { duration, .. } => {
                                if let Some(d) = duration {
                                    current_dur = duration_spec_to_ticks(*d);
                                }
                                cursor += current_dur;
                                in_slur = false;
                            }
                            ScoreItem::Note {
                                pitch,
                                duration,
                                annotations,
                                slur_start,
                                slur_end,
                                ..
                            } => {
                                if let Some(d) = duration {
                                    current_dur = duration_spec_to_ticks(*d);
                                }
                                let ann = self.eval_note_annotations(
                                    annotations,
                                    current_vel,
                                    locals,
                                    frame,
                                )?;
                                current_vel = ann.vel;
                                self.push_gliding_pattern_notes(
                                    std::slice::from_ref(pitch),
                                    cursor,
                                    current_dur,
                                    &ann,
                                    in_slur,
                                    frame,
                                    &mut notes,
                                );
                                if *slur_start {
                                    in_slur = true;
                                }
                                if *slur_end {
                                    in_slur = false;
                                }
                                cursor += current_dur;
                            }
                            ScoreItem::Chord {
                                pitches,
                                duration,
                                annotations,
                                slur_start,
                                slur_end,
                                ..
                            } => {
                                if let Some(d) = duration {
                                    current_dur = duration_spec_to_ticks(*d);
                                }
                                let ann = self.eval_note_annotations(
                                    annotations,
                                    current_vel,
                                    locals,
                                    frame,
                                )?;
                                current_vel = ann.vel;
                                self.push_gliding_pattern_notes(
                                    pitches,
                                    cursor,
                                    current_dur,
                                    &ann,
                                    in_slur,
                                    frame,
                                    &mut notes,
                                );
                                if *slur_start {
                                    in_slur = true;
                                }
                                if *slur_end {
                                    in_slur = false;
                                }
                                cursor += current_dur;
                            }
                            ScoreItem::Interpolation { expr, .. } => {
                                let val = match self.eval_expr(expr, locals) {
                                    Ok(val) => val,
                                    Err(msg) => {
                                        frame.issue(expr.span, ScoreIssueKind::Eval(msg))?;
                                        continue;
                                    }
                                };
                                let pitches: Option<Vec<f64>> = match &val {
                                    Value::Num { value, .. } => Some(vec![*value]),
                                    Value::List(xs) => {
                                        xs.iter().map(Value::as_pitch_midi).collect()
                                    }
                                    _ => None,
                                };
                                if let Value::Pattern(p) = val {
                                    let base_vg = self.alloc_group();
                                    for mut n in p.notes.iter().cloned() {
                                        n.at_ticks += cursor;
                                        n.voicing_group = base_vg.wrapping_add(n.voicing_group);
                                        notes.push(n);
                                    }
                                    for mut g in p.gestures.iter().cloned() {
                                        shift_gesture_mut(&mut g, cursor);
                                        gestures.push(g);
                                    }
                                    cursor += p.span_ticks;
                                } else if let Some(pitches) = pitches {
                                    let vg = self.alloc_group();
                                    for m in pitches {
                                        notes.push(PatternNote {
                                            at_ticks: cursor,
                                            dur_ticks: current_dur,
                                            pitch: PitchSpec::Midi(m),
                                            velocity: current_vel,
                                            gate: frame.default_gate,
                                            tag: String::new(),
                                            tags: Vec::new(),
                                            articulation: String::new(),
                                            glide_s: 0.0,
                                            slur: in_slur,
                                            tie: false,
                                            strum: frame.strum,
                                            express: BTreeMap::new(),
                                            cc: Vec::new(),
                                            bend: None,
                                            ks: None,
                                            voicing_group: vg,
                                        });
                                    }
                                    cursor += current_dur;
                                } else {
                                    let issue = BindIssue::SpliceType {
                                        found: value_kind(&val),
                                    };
                                    frame.bind(expr.span, issue)?;
                                }
                            }
                        }
                    }
                    // A bar of a value that fills a bar of another declared
                    // meter, longer or shorter, is meant for a section in that
                    // meter: it is neither reported nor padded, so the value
                    // gives the same music there as a part block.
                    let length = literal.unwrap_or(cursor - bar_start);
                    let other_meter = !frame.grid.is_placed()
                        && length != bar_ticks
                        && self.declared_bar_ticks.contains(&length);
                    if !other_meter {
                        let file = self.current_module.clone();
                        self.check_score_bar(
                            &file,
                            bar,
                            bar_number,
                            meter,
                            bar_ticks,
                            literal,
                            cursor - bar_start,
                        );
                    }
                    let expected_end = bar_start + bar_ticks;
                    if cursor < expected_end && !other_meter {
                        cursor = expected_end;
                    }
                }
            }
        }

        Ok(PatternVal {
            notes,
            span_ticks: cursor,
            gestures,
            modifiers: Vec::new(),
        })
    }

    /// Evaluates a first-class `drums { ... }` expression into a pattern.
    pub fn eval_drums_block(&mut self, drums: &DrumsBlock) -> Result<PatternVal, String> {
        let mut frame = ScoreFrame::value();
        self.eval_drums_block_framed(drums, &mut frame)
    }

    /// Reads `drums { ... }` notation into a pattern; the drum counterpart of
    /// [`Self::eval_score_block_framed`]. Each lane divides its bar into its
    /// steps; hits of one bar that land together form one voicing, and every
    /// hit is tagged with its lane name.
    pub fn eval_drums_block_framed(
        &mut self,
        drums: &DrumsBlock,
        frame: &mut ScoreFrame,
    ) -> Result<PatternVal, String> {
        let mut cursor: i64 = 0;
        let mut notes = Vec::new();
        for group in &drums.groups {
            // Two rows for one lane share a bar. That is usually a second bar
            // written without closing the first group.
            for (i, lane) in group.lanes.iter().enumerate() {
                if group.lanes[..i]
                    .iter()
                    .any(|l| l.name.name == lane.name.name)
                {
                    let issue = BindIssue::DuplicateDrumLane {
                        lane: lane.name.name.clone(),
                    };
                    self.score_warning(issue, lane.span);
                }
            }
            for _ in 0..group.repeat.max(1) {
                let (meter, bar_ticks) = frame.grid.bar_at(cursor, self.default_meter);
                let mut voicings: BTreeMap<i64, u64> = BTreeMap::new();
                for lane in &group.lanes {
                    let name = &lane.name.name;
                    let Some(base_midi) = drum_lane_midi(name) else {
                        if !frame.issues.iter().any(|i| i.span == lane.name.span) {
                            frame.bind(lane.name.span, unknown_drum_lane(name))?;
                        }
                        continue;
                    };
                    let n_steps = lane.steps.len().max(1);
                    if !drum_steps_fit(n_steps, meter) {
                        let issue = BindIssue::UnevenDrumSteps {
                            lane: name.clone(),
                            steps: n_steps as u32,
                            meter,
                        };
                        self.score_warning(issue, lane.span);
                    }
                    let step_ticks = (bar_ticks / n_steps as i64).max(1);
                    for (idx, &(step_kind, _)) in lane.steps.iter().enumerate() {
                        let (midi, vel) = match step_kind {
                            DrumStepKind::Rest => continue,
                            DrumStepKind::Hit => (base_midi, 0.80_f32),
                            DrumStepKind::Accent => (base_midi, 0.96_f32),
                            DrumStepKind::Open => {
                                let open = if name.contains("hat") {
                                    46.0
                                } else {
                                    base_midi
                                };
                                (open, 0.78_f32)
                            }
                            DrumStepKind::Ghost => (base_midi, 0.35_f32),
                        };
                        let at = cursor + idx as i64 * step_ticks;
                        let vg = match voicings.get(&at) {
                            Some(vg) => *vg,
                            None => {
                                let vg = self.alloc_group();
                                voicings.insert(at, vg);
                                vg
                            }
                        };
                        notes.push(PatternNote {
                            at_ticks: at,
                            dur_ticks: step_ticks,
                            pitch: PitchSpec::Midi(midi),
                            velocity: vel,
                            gate: 0.9,
                            tag: name.clone(),
                            tags: vec![name.clone()],
                            articulation: String::new(),
                            glide_s: 0.0,
                            slur: false,
                            tie: false,
                            strum: None,
                            express: BTreeMap::new(),
                            cc: Vec::new(),
                            bend: None,
                            ks: None,
                            voicing_group: vg,
                        });
                    }
                }
                cursor += bar_ticks;
            }
        }
        notes.sort_by_key(|n| n.at_ticks);
        Ok(PatternVal {
            notes,
            span_ticks: cursor,
            gestures: Vec::new(),
            modifiers: Vec::new(),
        })
    }

    /// Adds a score-notation warning once per source span.
    fn score_warning(&mut self, issue: BindIssue, span: muz_types::ByteSpan) {
        let file = self.current_module.clone();
        let diag = issue.diagnostic(&file, span);
        if !self.warnings.contains(&diag) {
            self.warnings.push(diag);
        }
    }

    fn eval_note_annotations(
        &mut self,
        anns: &[NoteAnnotation],
        default_vel: f32,
        locals: &BTreeMap<String, Value>,
        frame: &mut ScoreFrame,
    ) -> Result<EvalNoteAnn, String> {
        let mut out = EvalNoteAnn {
            vel: default_vel,
            glide_s: 0.0,
            gate_scale: 1.0,
            articulations: Vec::new(),
            slur: false,
            cc: Vec::new(),
            bend: None,
            ks: None,
        };
        let wrong = |annotation: &'static str, expected: &'static str, found: &'static str| {
            BindIssue::AnnotationType {
                annotation,
                expected,
                found,
            }
        };
        for ann in anns {
            match ann {
                NoteAnnotation::Dynamic { velocity, .. } => out.vel = *velocity,
                NoteAnnotation::Velocity { expr, .. } => {
                    let Some(v) = self.annotation_arg(expr, locals, frame)? else {
                        continue;
                    };
                    match v.as_f64() {
                        Some(f) if (0.0..=1.0).contains(&f) => out.vel = f as f32,
                        Some(found) => {
                            frame.bind(expr.span, BindIssue::VelocityOutOfRange { found })?
                        }
                        None => frame.bind(expr.span, wrong("vel", "a number", value_kind(&v)))?,
                    }
                }
                NoteAnnotation::Glide { expr, .. } => {
                    let Some(v) = self.annotation_arg(expr, locals, frame)? else {
                        continue;
                    };
                    match v.as_f64() {
                        Some(f) => out.glide_s = f.max(0.0),
                        None => frame.bind(expr.span, wrong("glide", "a time", value_kind(&v)))?,
                    }
                }
                NoteAnnotation::Articulation { name, args, span } => match name.as_str() {
                    "ks" | "keyswitch" => match args.first() {
                        Some(a) => {
                            let Some(v) = self.annotation_arg(&a.value, locals, frame)? else {
                                continue;
                            };
                            match v.as_pitch_midi() {
                                Some(m) => out.ks = Some(m.round().clamp(0.0, 127.0) as u8),
                                None => frame
                                    .bind(a.value.span, wrong("ks", "a pitch", value_kind(&v)))?,
                            }
                        }
                        None => frame.bind(*span, wrong("ks", "a pitch", "no argument"))?,
                    },
                    "cc" => {
                        let expected = "a controller number and a value";
                        if args.len() < 2 {
                            frame.bind(*span, wrong("cc", expected, "too few arguments"))?;
                            continue;
                        }
                        let c = self.annotation_arg(&args[0].value, locals, frame)?;
                        let val = self.annotation_arg(&args[1].value, locals, frame)?;
                        let (Some(c), Some(val)) = (c, val) else {
                            continue;
                        };
                        match (c.as_f64(), val.as_f64()) {
                            (Some(cn), Some(v)) => {
                                out.cc.push((cn.clamp(0.0, 127.0) as u8, v as f32))
                            }
                            (None, _) => frame
                                .bind(args[0].value.span, wrong("cc", expected, value_kind(&c)))?,
                            (_, None) => frame.bind(
                                args[1].value.span,
                                wrong("cc", expected, value_kind(&val)),
                            )?,
                        }
                    }
                    "bend" => match args.first() {
                        Some(a) => {
                            let Some(v) = self.annotation_arg(&a.value, locals, frame)? else {
                                continue;
                            };
                            match v.as_f64() {
                                Some(st) => out.bend = Some(st as f32),
                                None => frame.bind(
                                    a.value.span,
                                    wrong("bend", "an interval", value_kind(&v)),
                                )?,
                            }
                        }
                        None => frame.bind(*span, wrong("bend", "an interval", "no argument"))?,
                    },
                    other if is_articulation(other) => {
                        let (gscale, vscale, _) = articulation_effect(other);
                        out.gate_scale *= gscale;
                        out.vel = (out.vel * vscale).clamp(0.0, 1.0);
                        if matches!(other.to_ascii_lowercase().as_str(), "slur" | "legato") {
                            out.slur = true;
                        }
                        if !out.articulations.iter().any(|a| a == other) {
                            out.articulations.push(other.to_owned());
                        }
                    }
                    other => frame.bind(*span, unknown_annotation(other))?,
                },
            }
        }
        Ok(out)
    }

    /// Evaluates a note annotation argument; `None` when the failure was collected.
    fn annotation_arg(
        &mut self,
        expr: &Expr,
        locals: &BTreeMap<String, Value>,
        frame: &mut ScoreFrame,
    ) -> Result<Option<Value>, String> {
        match self.eval_expr(expr, locals) {
            Ok(v) => Ok(Some(v)),
            Err(msg) => {
                frame.issue(expr.span, ScoreIssueKind::Eval(msg))?;
                Ok(None)
            }
        }
    }

    /// Adds the notes of one note or chord. A pitch written `a~>b` glides: the
    /// first half holds `a` and the second half slurs to `b`.
    #[allow(clippy::too_many_arguments)]
    fn push_gliding_pattern_notes(
        &mut self,
        pitches: &[GlidingPitch],
        at: i64,
        dur: i64,
        ann: &EvalNoteAnn,
        in_slur: bool,
        frame: &ScoreFrame,
        out: &mut Vec<PatternNote>,
    ) {
        let spec = |atom: &PitchAtom| match atom {
            PitchAtom::Scientific { midi, .. } => PitchSpec::Midi(*midi),
            PitchAtom::Mute(_) => PitchSpec::Midi(40.0),
            PitchAtom::ChordDegree {
                degree,
                accidental,
                octave,
                ..
            } => PitchSpec::Degree {
                degree: *degree,
                accidental: *accidental,
                octave: *octave,
            },
        };
        let articulation = ann.articulations.join("+");
        let gate = (frame.default_gate * ann.gate_scale).clamp(0.05, 1.0);
        let note = |pitch: PitchSpec, at: i64, dur: i64, vg: u64| PatternNote {
            at_ticks: at,
            dur_ticks: dur,
            pitch,
            velocity: ann.vel,
            gate,
            tag: String::new(),
            tags: Vec::new(),
            articulation: articulation.clone(),
            glide_s: ann.glide_s,
            slur: in_slur || ann.slur,
            tie: false,
            strum: frame.strum,
            express: BTreeMap::new(),
            cc: ann.cc.clone(),
            bend: ann.bend,
            ks: ann.ks,
            voicing_group: vg,
        };
        if pitches.iter().any(|p| p.to.is_some()) {
            let half = (dur / 2).max(1);
            let first_vg = self.alloc_group();
            let second_vg = self.alloc_group();
            let glide = if ann.glide_s > 0.0 {
                ann.glide_s
            } else {
                0.035
            };
            for gp in pitches {
                out.push(PatternNote {
                    gate: 1.0,
                    tie: true,
                    ..note(spec(&gp.from), at, half, first_vg)
                });
            }
            for gp in pitches {
                let target = gp.to.as_ref().unwrap_or(&gp.from);
                out.push(PatternNote {
                    glide_s: glide,
                    slur: true,
                    tie: gp.tie_next,
                    cc: Vec::new(),
                    bend: None,
                    ks: None,
                    ..note(spec(target), at + half, (dur - half).max(1), second_vg)
                });
            }
            return;
        }
        let vg = self.alloc_group();
        let is_mute = pitches.len() == 1 && matches!(pitches[0].from, PitchAtom::Mute(_));
        for gp in pitches {
            let mut n = note(spec(&gp.from), at, dur, vg);
            n.tie = gp.tie_next;
            if is_mute {
                n.velocity *= 0.3;
                n.gate = 0.15;
                n.strum = None;
            }
            out.push(n);
        }
    }

    fn resolve_asset_fs_path(&self, raw: &str) -> PathBuf {
        let p = Path::new(raw);
        if p.is_absolute() && p.is_file() {
            return p.to_path_buf();
        }
        let joined = self.root_dir.join(raw);
        if joined.is_file() {
            return joined;
        }
        if let Ok(mut cur) = std::fs::canonicalize(&self.root_dir) {
            for _ in 0..8 {
                let probe = cur.join(raw);
                if probe.is_file() {
                    return probe;
                }
                if !cur.pop() {
                    break;
                }
            }
        }
        joined
    }
}

struct EvalNoteAnn {
    vel: f32,
    glide_s: f64,
    gate_scale: f32,
    /// Every articulation written on the note, in order.
    articulations: Vec<String>,
    slur: bool,
    cc: Vec<(u8, f32)>,
    bend: Option<f32>,
    ks: Option<u8>,
}

/// Written length of a bar in ticks, given the duration carried into it; `None`
/// when a `#{...}` splice makes it depend on evaluation.
pub(crate) fn literal_bar_ticks(bar: &ScoreBar, mut current: i64) -> Option<i64> {
    let mut total = 0;
    for item in &bar.items {
        match item {
            ScoreItem::Rest { duration, .. }
            | ScoreItem::Note { duration, .. }
            | ScoreItem::Chord { duration, .. } => {
                if let Some(d) = duration {
                    current = duration_spec_to_ticks(*d);
                }
                total += current;
            }
            ScoreItem::Interpolation { .. } => return None,
        }
    }
    Some(total)
}

fn duration_spec_to_ticks(d: DurationSpec) -> i64 {
    ScoreTick::from_beats_exact(d.beats_numer, d.beats_denom)
        .map(|t| t.0)
        .unwrap_or_else(|_| {
            ((d.beats_numer as f64 / d.beats_denom.max(1) as f64) * CANONICAL_PPQ as f64)
                .round()
                .max(1.0) as i64
        })
}

fn apply_modifier_to_pattern(p: &mut PatternVal, v: Value) {
    match v {
        Value::Modifier(m) => {
            if let PerformModifier::Gate { ratio } = m {
                for n in &mut p.notes {
                    n.gate = (ratio as f32).clamp(0.01, 2.0);
                }
            } else if let PerformModifier::Strum { direction, step_s } = m {
                for n in &mut p.notes {
                    n.strum = Some((direction, Seconds(step_s)));
                }
            }
            p.modifiers.push(m);
        }
        Value::List(xs) => {
            for x in xs.iter() {
                apply_modifier_to_pattern(p, x.clone());
            }
        }
        _ => {}
    }
}

fn repeat_pattern(p: &PatternVal, n: usize) -> PatternVal {
    if n == 0 {
        return PatternVal::default();
    }
    let mut notes = Vec::with_capacity(p.notes.len() * n);
    let mut gestures = Vec::with_capacity(p.gestures.len() * n);
    for i in 0..n {
        let off = i as i64 * p.span_ticks;
        let vg_off = (i as u64) * 1_000_003;
        for mut note in p.notes.clone() {
            note.at_ticks += off;
            note.voicing_group = note.voicing_group.wrapping_add(vg_off);
            notes.push(note);
        }
        for mut g in p.gestures.clone() {
            shift_gesture_mut(&mut g, off);
            gestures.push(g);
        }
    }
    PatternVal {
        notes,
        span_ticks: p.span_ticks * n as i64,
        gestures,
        modifiers: p.modifiers.clone(),
    }
}

fn shift_gesture_mut(g: &mut ScoreGesture, delta: i64) {
    match g {
        ScoreGesture::ControlChange { at, .. }
        | ScoreGesture::PitchBend { at, .. }
        | ScoreGesture::Keyswitch { at, .. } => {
            at.0 = (at.0 + delta).max(0);
        }
    }
}

fn shift_gesture_in_slice(mut g: ScoreGesture, start: i64, end: i64) -> Option<ScoreGesture> {
    let at = match &g {
        ScoreGesture::ControlChange { at, .. }
        | ScoreGesture::PitchBend { at, .. }
        | ScoreGesture::Keyswitch { at, .. } => at.0,
    };
    if at >= start && at < end {
        shift_gesture_mut(&mut g, -start);
        Some(g)
    } else {
        None
    }
}

fn parse_express_record(rec: &BTreeMap<String, Value>) -> BTreeMap<String, ExpressCurve> {
    let mut out = BTreeMap::new();
    for (k, v) in rec {
        match v {
            Value::Num { value, .. } => {
                out.insert(k.clone(), ExpressCurve::Scalar(*value as f32));
            }
            Value::List(pts) => {
                let mut pairs = Vec::with_capacity(pts.len());
                for p in pts.iter() {
                    if let Value::List(xy) = p {
                        if xy.len() >= 2 {
                            pairs.push((
                                xy[0].as_f64().unwrap_or(0.0) as f32,
                                xy[1].as_f64().unwrap_or(0.0) as f32,
                            ));
                        }
                    }
                }
                if !pairs.is_empty() {
                    out.insert(k.clone(), ExpressCurve::Piecewise(pairs));
                }
            }
            Value::Curve(c) => {
                let pairs = c
                    .points
                    .iter()
                    .map(|(x, y)| (*x as f32, *y as f32))
                    .collect();
                out.insert(k.clone(), ExpressCurve::Piecewise(pairs));
            }
            _ => {}
        }
    }
    out
}

fn parse_voice_mode(v: &Value) -> Option<VoiceMode> {
    match v.as_str()? {
        "Poly" => Some(VoiceMode::Poly),
        "Mono" => Some(VoiceMode::Mono),
        "MonoLegato" => Some(VoiceMode::MonoLegato),
        "PolyLegato" => Some(VoiceMode::PolyLegato),
        _ => None,
    }
}

fn flatten_device_values(
    items: &[Value],
    branch_idx: usize,
    next_id: &mut u32,
) -> Vec<DeviceInstanceSpec> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::Device(d) => {
                let nid = NodeId(*next_id);
                *next_id += 1;
                let di = out.len();
                let (inst, _) = (**d).clone().into_instance(nid, format!("rack.b{branch_idx}.d{di}"));
                out.push(inst);
            }
            Value::List(nested) => {
                out.extend(flatten_device_values(nested, branch_idx, next_id));
            }
            _ => {}
        }
    }
    out
}

pub fn collect_fx_device_vals(val: &Value, out: &mut Vec<DeviceVal>) -> Result<(), String> {
    match val {
        Value::Null => Ok(()),
        Value::Device(d) => {
            out.push((**d).clone());
            Ok(())
        }
        Value::PatchRef { name, compiled } => {
            out.push(DeviceVal::from_compiled_patch(
                name.clone(),
                (**compiled).clone(),
            ));
            Ok(())
        }
        Value::List(xs) => {
            for x in xs.iter() {
                collect_fx_device_vals(x, out)?;
            }
            Ok(())
        }
        other => Err(format!(
            "expected FX device, patch, or list of FX devices, got `{other:?}`"
        )),
    }
}

pub fn parse_send_routes_val(val: &Value) -> Result<Vec<SendRoute>, String> {
    let mut out = Vec::new();
    match val {
        Value::Null => {}
        Value::Record(map) => {
            for (bus_id, v) in map.iter() {
                match v {
                    Value::Num { value, .. } => out.push(SendRoute {
                        bus_id: bus_id.clone(),
                        gain_db: *value as f32,
                        pre_fader: false,
                    }),
                    Value::Record(r) => {
                        let gain_db = r
                            .get("gain_db")
                            .or_else(|| r.get("gain"))
                            .and_then(Value::as_f64)
                            .unwrap_or(-12.0) as f32;
                        let pre_fader = r
                            .get("pre_fader")
                            .or_else(|| r.get("pre"))
                            .is_some_and(Value::as_bool);
                        out.push(SendRoute {
                            bus_id: bus_id.clone(),
                            gain_db,
                            pre_fader,
                        });
                    }
                    other => {
                        return Err(format!(
                            "send `{bus_id}` expects a dB gain or send record, got `{other:?}`"
                        ));
                    }
                }
            }
        }
        Value::List(xs) => {
            for x in xs.iter() {
                if let Value::Record(r) = x {
                    if let Some(bus_id) = r
                        .get("bus")
                        .or_else(|| r.get("bus_id"))
                        .and_then(Value::as_str)
                    {
                        let gain_db = r
                            .get("gain_db")
                            .or_else(|| r.get("gain"))
                            .and_then(Value::as_f64)
                            .unwrap_or(-12.0) as f32;
                        let pre_fader = r
                            .get("pre_fader")
                            .or_else(|| r.get("pre"))
                            .is_some_and(Value::as_bool);
                        out.push(SendRoute {
                            bus_id: bus_id.to_owned(),
                            gain_db,
                            pre_fader,
                        });
                    }
                }
            }
        }
        other => {
            return Err(format!(
                "`sends` expects a record `{{ bus: gain_db }}` or list of send records, got `{other:?}`"
            ));
        }
    }
    Ok(out)
}

const VALID_KIT_PAD_KEYS: &[&str] = &[
    "name",
    "source",
    "midi_note",
    "note",
    "gain_db",
    "gain",
    "pan",
    "pan_bias",
    "choke_group",
    "fx",
    "sends",
    // Inline single-sample zone keys (when `path` is given directly on the pad record)
    "path",
    "root_midi",
    "root",
    "keys",
    "key",
    "lokey",
    "hikey",
    "velocity",
    "vel",
    "lovel",
    "hivel",
    "offset_s",
    "offset_seconds",
    "offset",
    "end_s",
    "end_seconds",
    "end",
    "loop_bounds_s",
    "loop_seconds",
    "loop",
    "one_shot",
    "reverse",
    "stretch",
    "warp",
    "song_seconds",
];

fn parse_kit_pad(name: &str, val: &Value) -> Result<KitPadVal, String> {
    let default_note = default_drum_midi(name).round().clamp(0.0, 127.0) as u8;
    match val {
        Value::PatchRef {
            name: pname,
            compiled,
        } => Ok(KitPadVal {
            name: name.to_owned(),
            midi_note: default_note,
            source: KitPadSourceVal::Device(Box::new(DeviceVal::from_compiled_patch(
                pname.clone(),
                (**compiled).clone(),
            ))),
            gain_db: 0.0,
            pan: 0.0,
            choke_group: None,
            fx: Vec::new(),
            sends: Vec::new(),
        }),
        Value::Device(d) => Ok(KitPadVal {
            name: name.to_owned(),
            midi_note: default_note,
            source: KitPadSourceVal::Device(Box::new((**d).clone())),
            gain_db: 0.0,
            pan: 0.0,
            choke_group: None,
            fx: Vec::new(),
            sends: Vec::new(),
        }),
        Value::Str(path) => Ok(KitPadVal {
            name: name.to_owned(),
            midi_note: default_note,
            source: KitPadSourceVal::Sample(Box::new(SampleZoneSpec {
                path: path.clone(),
                root_midi: default_note as f64,
                ..SampleZoneSpec::default()
            })),
            gain_db: 0.0,
            pan: 0.0,
            choke_group: None,
            fx: Vec::new(),
            sends: Vec::new(),
        }),
        Value::Record(r) => {
            for k in r.keys() {
                if !VALID_KIT_PAD_KEYS.contains(&k.as_str()) {
                    return Err(format!(
                        "unknown key `{k}` in kit pad `{name}` (valid pad keys: source, midi_note, note, gain_db, gain, pan, pan_bias, choke_group, fx, sends, path)"
                    ));
                }
            }
            let midi_note = r
                .get("midi_note")
                .or_else(|| r.get("note"))
                .and_then(Value::as_pitch_midi)
                .map(|m| m.round().clamp(0.0, 127.0) as u8)
                .unwrap_or(default_note);
            let gain_db = r
                .get("gain_db")
                .or_else(|| r.get("gain"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32;
            let pan = r
                .get("pan")
                .or_else(|| r.get("pan_bias"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                .clamp(-1.0, 1.0) as f32;
            let choke_group = r
                .get("choke_group")
                .and_then(Value::as_f64)
                .map(|c| c.round().clamp(1.0, 16.0) as u8);

            let mut fx = Vec::new();
            if let Some(fx_val) = r.get("fx") {
                collect_fx_device_vals(fx_val, &mut fx)
                    .map_err(|e| format!("invalid `fx` on kit pad `{name}`: {e}"))?;
            }

            let sends = if let Some(sends_val) = r.get("sends") {
                parse_send_routes_val(sends_val)
                    .map_err(|e| format!("invalid `sends` on kit pad `{name}`: {e}"))?
            } else {
                Vec::new()
            };

            let source = if let Some(src) = r.get("source") {
                match src {
                    Value::PatchRef {
                        name: pname,
                        compiled,
                    } => KitPadSourceVal::Device(Box::new(DeviceVal::from_compiled_patch(
                        pname.clone(),
                        (**compiled).clone(),
                    ))),
                    Value::Device(d) => KitPadSourceVal::Device(Box::new((**d).clone())),
                    Value::Record(zr) => {
                        let mut zone = record_to_sample_zone(zr);
                        if !zr.contains_key("root_midi") && !zr.contains_key("root") {
                            zone.root_midi = midi_note as f64;
                        }
                        KitPadSourceVal::Sample(Box::new(zone))
                    }
                    Value::Str(p) => KitPadSourceVal::Sample(Box::new(SampleZoneSpec {
                        path: p.clone(),
                        root_midi: midi_note as f64,
                        ..SampleZoneSpec::default()
                    })),
                    other => {
                        return Err(format!(
                            "invalid `source` on kit pad `{name}`: expected patch, instrument device, sample zone record, or path string (got `{other:?}`)"
                        ));
                    }
                }
            } else if r.contains_key("path") {
                let mut zone = record_to_sample_zone(r);
                if !r.contains_key("root_midi") && !r.contains_key("root") {
                    zone.root_midi = midi_note as f64;
                }
                KitPadSourceVal::Sample(Box::new(zone))
            } else {
                return Err(format!(
                    "kit pad `{name}` must specify `source` (patch, sampler.zones, sampler.sfz, synth, or sample) or `path`"
                ));
            };

            Ok(KitPadVal {
                name: name.to_owned(),
                midi_note,
                source,
                gain_db,
                pan,
                choke_group,
                fx,
                sends,
            })
        }
        other => Err(format!(
            "invalid kit pad `{name}`: expected pad record, device, patch, or sample path (got `{other:?}`)"
        )),
    }
}

pub fn record_to_sample_zone(r: &BTreeMap<String, Value>) -> SampleZoneSpec {
    let mut z = SampleZoneSpec::default();
    if let Some(s) = r.get("path").and_then(Value::as_str) {
        z.path = s.to_owned();
    }
    if let Some(g) = r
        .get("gain_db")
        .or_else(|| r.get("gain"))
        .and_then(Value::as_f64)
    {
        z.gain_db = g as f32;
    }
    if let Some(root) = r
        .get("root_midi")
        .or_else(|| r.get("root"))
        .and_then(Value::as_pitch_midi)
    {
        z.root_midi = root;
    }
    if let Some(Value::List(ks)) = r.get("keys") {
        if let Some(lo) = ks.first().and_then(Value::as_pitch_midi) {
            z.lokey = lo.round().clamp(0.0, 127.0) as u8;
        }
        if let Some(hi) = ks.get(1).and_then(Value::as_pitch_midi) {
            z.hikey = hi.round().clamp(0.0, 127.0) as u8;
        }
    }
    if let Some(k) = r.get("key").and_then(Value::as_pitch_midi) {
        let ku = k.round().clamp(0.0, 127.0) as u8;
        z.lokey = ku;
        z.hikey = ku;
    }
    if let Some(lo) = r.get("lokey").and_then(Value::as_pitch_midi) {
        z.lokey = lo.round().clamp(0.0, 127.0) as u8;
    }
    if let Some(hi) = r.get("hikey").and_then(Value::as_pitch_midi) {
        z.hikey = hi.round().clamp(0.0, 127.0) as u8;
    }
    if let Some(Value::List(vs)) = r.get("velocity").or_else(|| r.get("vel")) {
        if let Some(lo) = vs.first().and_then(Value::as_f64) {
            z.lovel = lo.round().clamp(0.0, 127.0) as u8;
        }
        if let Some(hi) = vs.get(1).and_then(Value::as_f64) {
            z.hivel = hi.round().clamp(0.0, 127.0) as u8;
        }
    }
    if let Some(lo) = r.get("lovel").and_then(Value::as_f64) {
        z.lovel = lo.round().clamp(0.0, 127.0) as u8;
    }
    if let Some(hi) = r.get("hivel").and_then(Value::as_f64) {
        z.hivel = hi.round().clamp(0.0, 127.0) as u8;
    }
    if let Some(off) = r
        .get("offset_s")
        .or_else(|| r.get("offset_seconds"))
        .or_else(|| r.get("offset"))
        .and_then(Value::as_f64)
    {
        z.offset_s = off.max(0.0);
    }
    if let Some(end) = r
        .get("end_s")
        .or_else(|| r.get("end_seconds"))
        .or_else(|| r.get("end"))
        .and_then(Value::as_f64)
    {
        z.end_s = Some(end.max(0.0));
    }
    if let Some(Value::List(lb)) = r
        .get("loop_bounds_s")
        .or_else(|| r.get("loop_seconds"))
        .or_else(|| r.get("loop"))
    {
        if lb.len() >= 2 {
            z.loop_bounds_s = Some((
                lb[0].as_f64().unwrap_or(0.0),
                lb[1].as_f64().unwrap_or(0.0),
            ));
        }
    }
    if let Some(b) = r.get("one_shot") {
        z.one_shot = b.as_bool();
    }
    if let Some(b) = r.get("reverse") {
        z.reverse = b.as_bool();
    }
    if let Some(c) = r.get("choke_group").and_then(Value::as_f64) {
        z.choke_group = Some(c.round().clamp(1.0, 16.0) as u8);
    }
    if let Some(st) = r.get("stretch").and_then(Value::as_f64) {
        z.stretch = st.max(0.01);
    }
    if let Some(w) = r.get("warp").and_then(Value::as_str) {
        z.warp = match w.to_ascii_lowercase().as_str() {
            "beats" | "wsola" | "beats_wsola" => WarpMode::BeatsWsola,
            "spectral" => WarpMode::Spectral,
            _ => WarpMode::None,
        };
    }
    if let Some(ss) = r.get("song_seconds").and_then(Value::as_f64) {
        z.song_seconds = Some(ss);
    }
    z
}

fn extract_vec_f32_4(val: Option<&Value>) -> Vec<[f32; 4]> {
    let mut out = Vec::new();
    if let Some(Value::List(xs)) = val {
        for x in xs.iter() {
            if let Value::List(row) = x {
                if row.len() >= 4 {
                    out.push([
                        row[0].as_f64().unwrap_or(0.0) as f32,
                        row[1].as_f64().unwrap_or(0.0) as f32,
                        row[2].as_f64().unwrap_or(0.0) as f32,
                        row[3].as_f64().unwrap_or(0.0) as f32,
                    ]);
                }
            }
        }
    }
    out
}

fn extract_vec_f32_2(val: Option<&Value>) -> Vec<[f32; 2]> {
    let mut out = Vec::new();
    if let Some(Value::List(xs)) = val {
        for x in xs.iter() {
            if let Value::List(row) = x {
                if row.len() >= 2 {
                    out.push([
                        row[0].as_f64().unwrap_or(0.0) as f32,
                        row[1].as_f64().unwrap_or(0.0) as f32,
                    ]);
                }
            }
        }
    }
    out
}

fn extract_f64_list(val: Option<&Value>) -> Vec<f64> {
    match val {
        Some(Value::List(xs)) => xs.iter().filter_map(Value::as_f64).collect(),
        _ => Vec::new(),
    }
}

fn value_to_key(v: &Value) -> String {
    match v {
        Value::Str(s) => s.clone(),
        Value::Num { value, .. } => {
            if (value.fract()).abs() < 1e-9 {
                format!("{}", *value as i64)
            } else {
                format!("{value}")
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_owned(),
        _ => format!("{v:?}"),
    }
}

pub fn default_drum_midi(name: &str) -> f64 {
    crate::score_lower::drum_lane_midi(name).unwrap_or(60.0)
}

pub fn resolve_param_idx(spec: &DeviceSpec, name: &str) -> Option<ParamIdx> {
    if let Some(p) = spec.params.iter().find(|p| p.id == name) {
        return Some(p.index);
    }
    let canonical = match (spec.type_id.as_str(), name) {
        ("fx.amp_crunch", "gain") => "drive",
        ("fx.amp_crunch", "tone") => "tone_hz",
        ("fx.amp_crunch", "level" | "output") => "output_db",
        (_, "cutoff" | "freq") => {
            if matches!(
                spec.type_id.as_str(),
                "fx.eq" | "fx.allpass" | "fx.dynamic_eq"
            ) {
                "frequency_hz"
            } else {
                "cutoff_hz"
            }
        }
        (_, "q" | "res") => {
            if spec.params.iter().any(|p| p.id == "q") {
                "q"
            } else {
                "resonance"
            }
        }
        (_, "gain" | "level") => "gain_db",
        (_, "thresh" | "threshold") => "threshold_db",
        (_, "up_threshold_db" | "up_thresh") => "upward_threshold_db",
        (_, "up_ratio") => "upward_ratio",
        (_, "ceiling") => "ceiling_db",
        (_, "makeup") => "makeup_db",
        (_, "knee") => "knee_db",
        (_, "attack") => {
            if spec.params.iter().any(|p| p.id == "attack_ms") {
                "attack_ms"
            } else if spec.params.iter().any(|p| p.id == "attack_s") {
                "attack_s"
            } else {
                "attack"
            }
        }
        (_, "decay") => {
            if spec.params.iter().any(|p| p.id == "decay_s") {
                "decay_s"
            } else {
                "decay"
            }
        }
        (_, "release") => {
            if spec.params.iter().any(|p| p.id == "release_ms") {
                "release_ms"
            } else {
                "release_s"
            }
        }
        (_, "predelay_ms" | "predelay" | "pre_delay") => "pre_delay_ms",
        (_, "time") => "time_s",
        (_, "slice") => "slice_s",
        (_, "lookahead") => "lookahead_ms",
        (_, "hold") => "hold_ms",
        (_, "range") => "range_db",
        (_, "tone") => "tone_hz",
        ("fx.drive", "bias") => "asymmetry",
        ("fx.morph_filter", "drive_db") => "drive",
        ("fx.transient", "attack_db") => "attack",
        ("fx.transient", "sustain_db") => "sustain",
        (_, "output") => "output_db",
        (_, "rate") => {
            if spec.params.iter().any(|p| p.id == "rate_hz") {
                "rate_hz"
            } else {
                "rate"
            }
        }
        (_, "depth") => "depth_ms",
        (_, "delay") => "delay_ms",
        (_, "window") => "window_ms",
        (_, "grain") => "grain_ms",
        (_, "pitch") => "pitch_st",
        (_, "speed") => "speed_hz",
        _ => return None,
    };
    spec.params.iter().find(|p| p.id == canonical).map(|p| p.index)
}

pub fn set_param(list: &mut Vec<(ParamIdx, f32)>, idx: ParamIdx, val: f32) {
    if let Some((_, existing)) = list.iter_mut().find(|(i, _)| *i == idx) {
        *existing = val;
    } else {
        list.push((idx, val));
    }
}

/// Converts a pure `.mz` `Value` into a `serde_json::Value` for `json_encode(...)`.
pub fn value_to_json(val: &Value) -> Result<serde_json::Value, String> {
    match val {
        Value::Null => Ok(serde_json::Value::Null),
        Value::Bool(b) => Ok(serde_json::Value::Bool(*b)),
        Value::Num { value, dim } => {
            let n = if *dim == DimHint::Ticks {
                *value / CANONICAL_PPQ as f64
            } else {
                *value
            };
            if !n.is_finite() {
                return Err("`json_encode`: non-finite numeric value".to_owned());
            }
            if n.fract() == 0.0 && n >= (i64::MIN as f64) && n <= (i64::MAX as f64) && n.abs() < 9_007_199_254_740_992.0 {
                // Keep integer literals clean (e.g. `version: 1`, `startSyllable: 0`) when exact,
                // while preserving fractional values as JSON floats.
                if *dim == DimHint::None && n == (n as i64) as f64 {
                    return Ok(serde_json::Value::Number(serde_json::Number::from(n as i64)));
                }
            }
            serde_json::Number::from_f64(n)
                .map(serde_json::Value::Number)
                .ok_or_else(|| "`json_encode`: failed encoding numeric value".to_owned())
        }
        Value::Str(s) => Ok(serde_json::Value::String(s.clone())),
        Value::List(xs) => {
            let mut arr = Vec::with_capacity(xs.len());
            for x in xs.iter() {
                arr.push(value_to_json(x)?);
            }
            Ok(serde_json::Value::Array(arr))
        }
        Value::Record(map) => {
            let mut obj = serde_json::Map::with_capacity(map.len());
            for (k, v) in map.iter() {
                obj.insert(k.clone(), value_to_json(v)?);
            }
            Ok(serde_json::Value::Object(obj))
        }
        _ => Err("`json_encode` only supports null, bool, number, string, list, and record values".to_owned()),
    }
}

/// Extracts an ordered whitespace-separated lyric string from a `PatternVal`'s chronological
/// note events for sequential-syllable vocal synthesizers:
/// - Rejoins hyphenated multi-syllable words (`"be-"` + `"yond"` -> `"beyond"`).
/// - Emits `"~"` for explicit melisma / tie / slur continuations.
/// - Strips surrounding punctuation (preserving internal apostrophes) and skips non-sung/keyswitch events.
pub fn extract_part_lyrics(pat: &PatternVal) -> String {
    let mut indexed: Vec<(usize, &PatternNote)> = pat.notes.iter().enumerate().collect();
    indexed.sort_by_key(|&(idx, n)| (n.at_ticks, idx));

    let mut tokens: Vec<String> = Vec::new();
    let mut in_hyphen_word = false;
    let mut last_voicing: Option<(i64, u64)> = None;

    let is_strip_punct = |c: char| matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '"' | '(' | ')' | '[' | ']' | '{' | '}');

    for (_, n) in indexed {
        if n.voicing_group != 0 && last_voicing == Some((n.at_ticks, n.voicing_group)) {
            continue;
        }
        if n.ks.is_some() {
            continue;
        }
        let raw = n.tag.trim();
        if raw.eq_ignore_ascii_case("rest")
            || raw.eq_ignore_ascii_case("breath")
            || raw.eq_ignore_ascii_case("ks")
        {
            in_hyphen_word = false;
            continue;
        }
        if n.voicing_group != 0 {
            last_voicing = Some((n.at_ticks, n.voicing_group));
        }

        let is_melisma = matches!(raw, "~" | "-" | "_" | "+")
            || raw.eq_ignore_ascii_case("slur")
            || (raw.is_empty() && (n.slur || n.tie));

        if is_melisma {
            in_hyphen_word = false;
            tokens.push("~".to_owned());
            continue;
        }
        if raw.is_empty() {
            in_hyphen_word = false;
            continue;
        }

        let trimmed = raw.trim_matches(is_strip_punct);
        if trimmed.is_empty() {
            continue;
        }
        let starts_hyphen = trimmed.starts_with('-');
        let ends_hyphen = trimmed.ends_with('-');
        let core: String = trimmed
            .trim_matches('-')
            .trim_matches(is_strip_punct)
            .chars()
            .filter(|&c| c != '-')
            .collect();
        if core.is_empty() {
            if starts_hyphen || ends_hyphen {
                in_hyphen_word = false;
                tokens.push("~".to_owned());
            }
            continue;
        }
        if (in_hyphen_word || starts_hyphen) && !tokens.is_empty() {
            if let Some(prev) = tokens.last_mut() {
                if prev == "~" {
                    tokens.push(core);
                } else {
                    prev.push_str(&core);
                }
            }
        } else {
            tokens.push(core);
        }
        in_hyphen_word = ends_hyphen;
    }

    tokens.join(" ")
}
