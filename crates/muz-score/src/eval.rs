//! Pure functional evaluator for `.mz` expressions, qualified modules, first-class
//! `Pattern` / `Device` / `Curve` / `Ir` / `Modifier` values, and built-in libraries.

use crate::PitchSpec;
use crate::audio_inspect::{detect_audio_onsets, read_audio_info};
use crate::binding::{BindIssue, value_kind};
use crate::compiler::{VocalSynthOptions, apply_vocal_synth_kv};
use crate::perf_meta::{
    ExpressCurve, ModifierError, PerformModifier, ScoreGesture, VocalControl, VocalNoteMeta,
    articulation_effect,
};
use crate::score_lower::{
    BarGrid, DEFAULT_FERMATA, DEFAULT_GATE, ScoreFrame, ScoreIssueKind, drum_lane_midi,
    drum_steps_fit, fermata_articulation, fermata_factor, is_articulation, unknown_annotation,
    unknown_drum_lane,
};
use muz_sema::{
    CompiledPatch, builtin_device_specs, expr_dotted_name, normalize_unit_value,
    resolve_builtin_type_id,
};
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::{
    ByteSpan, CANONICAL_PPQ, DeviceCategory, DeviceExtraSpec, DeviceInstanceSpec, DeviceSpec,
    Diagnostic, DiagnosticSeverity, FormSpine, KitSpec, KitVoiceSource, KitVoiceSpec, Meter,
    NodeId, ParamIdx, ParamSpec, ProceduralIrSpec, RackBranchSpec, RackModSource, RackModSpec,
    RackModTarget, RackSpec, SampleZoneSpec, ScoreTick, SendRoute, SfzProgramOptions, VoiceMode,
    WarpMode,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

mod errors;
mod rhythm;
use rhythm::{Durations, grid, repeat_pattern};
mod lanes;
pub(crate) use lanes::lane_dim;
mod lower_fn;
mod reference;
pub use reference::field_reference;
mod modifiers;
mod patch_instance;
mod scope;
pub use scope::Scope;
pub(crate) mod signatures;
mod units;
use units::UnitDescription;

pub use errors::{EvalError, EvalErrorKind, USER_WARNING_CODE, nearest_names};
use modifiers::{Arg, MODIFIER_NAMES};
pub use modifiers::{ModifierSource, PatternScope};
pub use patch_instance::PatchSource;
use patch_instance::{CallArgSpans, TableKey};
use signatures::Sig;

/// Function calls and expression levels one evaluation may nest on an
/// ordinary thread (a test thread has 2 MiB of stack).
const DEFAULT_CALL_LIMIT: usize = 64;
const DEFAULT_EXPR_LIMIT: usize = 256;
/// Function calls one evaluation may nest on a thread with
/// [`DEEP_EVAL_STACK_BYTES`] of stack, where the compiler evaluates. A call
/// takes up to about 20 KiB of stack and five to seven expression levels.
pub const DEEP_CALL_LIMIT: usize = 5_000;
/// Expression levels one evaluation may nest on the deep thread: a recursion
/// is stopped by the call limit first, an absurdly nested expression by this.
const DEEP_EXPR_LIMIT: usize = 80_000;
/// Stack of the thread the compiler evaluates on.
pub const DEEP_EVAL_STACK_BYTES: usize = 512 << 20;
/// Most copies `pattern.repeat(n)` and `pattern * n` make.
const MAX_REPEAT: f64 = 100_000.0;

/// Bare words read as symbols from the syntax, by the argument position that
/// takes them. They are never looked up as names, so a binding called `up`
/// cannot change `strum(up 4ms)`.
pub(crate) fn symbol_word_for(
    callee: Option<&str>,
    arg_name: Option<&str>,
    position: usize,
    word: &str,
) -> bool {
    let callee = callee.map(|c| c.rsplit('.').next().unwrap_or(c));
    let is_voice_mode = matches!(word, "Poly" | "Mono" | "MonoLegato" | "PolyLegato");
    let is_direction = matches!(word, "up" | "down");
    let is_interp = matches!(word, "linear" | "smooth" | "step");
    match (callee, arg_name) {
        (_, Some("voice_mode")) => is_voice_mode,
        (Some("strum"), None | Some("direction" | "dir")) => is_direction,
        (Some("curve"), Some("interp")) => is_interp,
        (Some("curve"), None) => position == 1 && is_interp,
        _ => false,
    }
}

/// True when `name` can be called without a binding: a builtin function, a
/// device constructor or a catalogue device.
pub(crate) fn is_builtin_function(name: &str) -> bool {
    signatures::builtin(name).is_some()
        || signatures::DEVICE_CONSTRUCTORS.contains(&name)
        || resolve_builtin_type_id(name).is_some()
        || signatures::PATTERN_FUNCTION_FORMS.contains(&name)
}

/// The value of a name every module can read without a binding.
fn constant(name: &str) -> Option<Value> {
    match name {
        "pi" | "PI" => Some(Value::num(std::f64::consts::PI)),
        "tau" | "TAU" => Some(Value::num(std::f64::consts::TAU)),
        "null" | "none" => Some(Value::Null),
        _ => None,
    }
}

/// True when `name` reads as a value without a binding: a constant, a pitch, or the
/// namespace of a device or patch operator (`fx.reverb()`).
pub(crate) fn is_constant_name(name: &str) -> bool {
    constant(name).is_some()
        || parse_scientific_pitch(name).is_some()
        || matches!(name, "tracks" | "buses")
        || matches!(
            name,
            "fx" | "synth"
                | "sampler"
                | "vocal"
                | "amp"
                | "bus"
                | "filter"
                | "osc"
                | "noise"
                | "env"
                | "note"
                | "audio"
                | "song"
        )
}

/// The name a dotted path starts with: `a` in `a.b.c`.
fn expr_root_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(name),
        ExprKind::Field { base, .. } => expr_root_name(base),
        _ => None,
    }
}

/// The error being carried out of the evaluation in progress.
#[derive(Clone, Debug)]
struct PendingError {
    message: String,
    kind: EvalErrorKind,
    origin: Option<(String, ByteSpan)>,
    entry_span: Option<ByteSpan>,
}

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
        Self::from_type(muz_sema::DimType::from_unit(u))
    }
    fn from_type(ty: muz_sema::DimType) -> Self {
        match ty {
            muz_sema::DimType::ScoreTick => DimHint::Ticks,
            muz_sema::DimType::Seconds => DimHint::Seconds,
            muz_sema::DimType::Hz => DimHint::Hz,
            muz_sema::DimType::Db => DimHint::Db,
            muz_sema::DimType::Ratio => DimHint::Ratio,
            muz_sema::DimType::Bpm => DimHint::Bpm,
            muz_sema::DimType::Semitones => DimHint::Semitones,
            muz_sema::DimType::Pitch => DimHint::Pitch,
            _ => DimHint::None,
        }
    }

    /// The dimension's name in diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "plain number",
            Self::Ticks => "score time",
            Self::Seconds => "time in seconds",
            Self::Hz => "frequency",
            Self::Db => "level in dB",
            Self::Ratio => "ratio",
            Self::Bpm => "tempo",
            Self::Semitones => "interval",
            Self::Pitch => "pitch",
        }
    }
}

impl From<DimHint> for muz_sema::DimType {
    fn from(dim: DimHint) -> Self {
        use muz_sema::DimType;
        match dim {
            DimHint::None => DimType::Scalar,
            DimHint::Ticks => DimType::ScoreTick,
            DimHint::Seconds => DimType::Seconds,
            DimHint::Hz => DimType::Hz,
            DimHint::Db => DimType::Db,
            DimHint::Ratio => DimType::Ratio,
            DimHint::Bpm => DimType::Bpm,
            DimHint::Semitones => DimType::Semitones,
            DimHint::Pitch => DimType::Pitch,
        }
    }
}

fn quantity_error(function: &'static str, a: DimHint, b: DimHint) -> EvalErrorKind {
    if (function, a, b) == ("/", DimHint::None, DimHint::Ticks) {
        EvalErrorKind::ScoreTimeDivision
    } else {
        EvalErrorKind::DimensionMismatch {
            function,
            lhs: a.label(),
            rhs: b.label(),
        }
    }
}

fn arithmetic_dim(op: BinaryOp, a: DimHint, b: DimHint) -> Option<DimHint> {
    muz_sema::quantities::arithmetic(op, a.into(), b.into())
        .ok()
        .map(DimHint::from_type)
}

pub(crate) fn comparable_dim(a: DimHint, b: DimHint) -> Option<DimHint> {
    muz_sema::quantities::comparable(a.into(), b.into())
        .ok()
        .map(DimHint::from_type)
}

/// The dimensions of the first two numbers at one place in `a` and `b` (the
/// values themselves, or the items or fields of two lists or records) that
/// may not meet; see [`comparable_dim`].
fn incomparable_dims(a: &Value, b: &Value) -> Option<(DimHint, DimHint)> {
    match (a, b) {
        (Value::Num { dim: da, .. }, Value::Num { dim: db, .. }) => {
            comparable_dim(*da, *db).is_none().then_some((*da, *db))
        }
        (Value::List(xs), Value::List(ys)) => xs
            .iter()
            .zip(ys.iter())
            .find_map(|(x, y)| incomparable_dims(x, y)),
        (Value::Record(xs), Value::Record(ys)) => xs
            .iter()
            .find_map(|(k, x)| ys.get(k).and_then(|y| incomparable_dims(x, y))),
        _ => None,
    }
}

/// The one dimension shared by every dimensioned entry of `dims` (plain
/// numbers aside), or the first two that differ.
fn uniform_dim(dims: impl IntoIterator<Item = DimHint>) -> Result<DimHint, (DimHint, DimHint)> {
    let mut found = DimHint::None;
    for d in dims {
        if d == DimHint::None || d == found {
            continue;
        }
        if found != DimHint::None {
            return Err((found, d));
        }
        found = d;
    }
    Ok(found)
}

/// The numeric dimension a type annotation names; `None` for plain numbers
/// and for types that are not numbers.
fn dim_of_type(name: &str) -> DimHint {
    DimHint::from_type(muz_sema::DimType::from_type_ref(&TypeRef {
        name: name.to_owned(),
        span: ByteSpan::default(),
    }))
}

/// The role a device plays where it is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRole {
    /// A track's sound source.
    Instrument,
    /// An insert on a track or bus.
    Effect,
}

impl DeviceRole {
    fn label(self) -> &'static str {
        match self {
            Self::Instrument => "an instrument",
            Self::Effect => "an effect",
        }
    }
}

/// The role a device of `spec` plays, or `None` when it declares none.
fn role_of(spec: &DeviceSpec) -> Option<DeviceRole> {
    match spec.category {
        DeviceCategory::Instrument | DeviceCategory::VocalSynth => Some(DeviceRole::Instrument),
        DeviceCategory::InsertFx | DeviceCategory::BusFx => Some(DeviceRole::Effect),
        DeviceCategory::ExternalPlugin => None,
    }
}

fn device_role_mismatch(spec: &DeviceSpec, wanted: DeviceRole) -> Option<EvalErrorKind> {
    let found = role_of(spec)?;
    (found != wanted).then(|| EvalErrorKind::DeviceRole {
        device: spec.type_id.clone(),
        expected: wanted.label(),
        found: found.label(),
    })
}

/// Why `value`, bound to `name`, does not match annotation `ty`. A plain
/// number is accepted for a dimensioned type (the static checker reports
/// literals); a number of another dimension is not. `null` matches every
/// type. Unknown type names are reported by the static checker.
fn annotation_mismatch(name: &str, ty: Option<&TypeRef>, value: &Value) -> Option<EvalErrorKind> {
    let ty = ty?;
    let mismatch = |found: String| {
        Some(EvalErrorKind::AnnotationMismatch {
            name: name.to_owned(),
            expected: ty.name.clone(),
            found,
        })
    };
    let device_spec = match value {
        Value::Device(d) => Some(&d.spec),
        Value::PatchRef { compiled, .. } => Some(&compiled.device_spec),
        _ => None,
    };
    let fits = match (ty.name.as_str(), value) {
        (_, Value::Null) => true,
        ("Instrument" | "Fx", _) => {
            let wanted = if ty.name == "Instrument" {
                DeviceRole::Instrument
            } else {
                DeviceRole::Effect
            };
            match device_spec {
                Some(spec) => match role_of(spec) {
                    Some(role) if role != wanted => {
                        return mismatch(format!("`{}`, {}", spec.type_id, role.label()));
                    }
                    _ => true,
                },
                None => false,
            }
        }
        ("Device", _) => device_spec.is_some(),
        ("Modifier", v) => matches!(v, Value::Modifier(_)),
        ("Pattern", v) => matches!(v, Value::Pattern(_)),
        ("Curve", v) => matches!(v, Value::Curve(_)),
        ("String", v) => matches!(v, Value::Str(_)),
        ("Bool", v) => matches!(v, Value::Bool(_)),
        ("List" | "Array" | "FxChain", v) => matches!(v, Value::List(_)),
        ("Record" | "Map", v) => matches!(v, Value::Record(_)),
        ("Fn", v) => matches!(v, Value::Closure(_) | Value::PatchRef { .. }),
        ("Int", v) => {
            matches!(v, Value::Num { value, dim: DimHint::None, .. } if value.fract() == 0.0)
        }
        ("Float" | "Number" | "Scalar", v) => {
            matches!(
                v,
                Value::Num {
                    dim: DimHint::None | DimHint::Ratio,
                    ..
                }
            )
        }
        ("Pitch", Value::Str(s)) => parse_scientific_pitch(s).is_some(),
        (other, v) => match dim_of_type(other) {
            // `Signal`, `Stereo` and names the static checker reports.
            DimHint::None => true,
            want => matches!(v, Value::Num { dim, .. } if *dim == DimHint::None || *dim == want),
        },
    };
    if fits {
        None
    } else {
        let found = match value {
            Value::Num { dim, .. } if *dim != DimHint::None => format!("a {}", dim.label()),
            Value::Device(d) => format!("a `{}` device", d.spec.type_id),
            other => format!("a {}", other.type_name()),
        };
        mismatch(found)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CurveInterp {
    #[default]
    Linear,
    Smooth,
    Step,
    SmoothStep,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CurveVal {
    pub points: Vec<(f64, f64)>,
    pub interp: CurveInterp,
    /// Dimension of every position. In a score-time curve a position
    /// written as a plain number is stored in ticks, read as beats.
    pub x_dim: DimHint,
    /// Dimension of every value; a plain-number value is only mixed with
    /// dimensions whose stored magnitude it equals (`0`, `-3` with `dB`).
    pub y_dim: DimHint,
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
                if matches!(self.interp, CurveInterp::Step | CurveInterp::SmoothStep)
                    || (x1 - x0).abs() < 1e-12
                {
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

/// Free-form typed user metadata value stored on a note's `meta` record,
/// distinct from `express` instrument lanes.
#[derive(Clone, Debug, PartialEq)]
pub enum NoteMetaValue {
    Null,
    Bool(bool),
    Num { value: f64, dim: DimHint },
    Str(String),
    List(Vec<NoteMetaValue>),
    Record(BTreeMap<String, NoteMetaValue>),
}

impl NoteMetaValue {
    pub fn from_value(v: &Value, callee: &str, field: &str) -> Result<Self, EvalErrorKind> {
        match v {
            Value::Null => Ok(Self::Null),
            Value::Bool(b) => Ok(Self::Bool(*b)),
            Value::Num { value, dim, .. } => Ok(Self::Num {
                value: *value,
                dim: *dim,
            }),
            Value::Str(s) => Ok(Self::Str(s.clone())),
            Value::List(xs) => xs
                .iter()
                .map(|x| Self::from_value(x, callee, field))
                .collect::<Result<Vec<_>, _>>()
                .map(Self::List),
            Value::Record(m) => m
                .iter()
                .map(|(k, val)| Ok((k.clone(), Self::from_value(val, callee, field)?)))
                .collect::<Result<BTreeMap<_, _>, _>>()
                .map(Self::Record),
            other => Err(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: field.to_owned(),
                expected: "a metadata value (null, bool, number, string, list, or record)",
                found: other.type_name(),
            }),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Num { value, dim } => Value::quantity(*value, *dim),
            Self::Str(s) => Value::Str(s.clone()),
            Self::List(xs) => Value::list(xs.iter().map(Self::to_value).collect()),
            Self::Record(m) => {
                Value::record(m.iter().map(|(k, v)| (k.clone(), v.to_value())).collect())
            }
        }
    }
}

fn parse_meta_record(
    rec: &BTreeMap<String, Value>,
    callee: &str,
) -> Result<BTreeMap<String, NoteMetaValue>, EvalErrorKind> {
    let mut out = BTreeMap::new();
    for (k, v) in rec {
        out.insert(k.clone(), NoteMetaValue::from_value(v, callee, "meta")?);
    }
    Ok(out)
}

/// Like NotationSource, call sites describe the writing, not the music.
/// Comparing them would invalidate the meter layout of an otherwise
/// untouched drum pattern just because it passed through a function.
#[derive(Clone, Debug, Default)]
pub struct CallSites {
    pub(crate) sites: Vec<NoteSource>,
    pub(crate) pitch_source: Option<NoteSource>,
}

/// A place in the score that a note or number came from. The file name is shared:
/// one is recorded for every note and number evaluated.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NoteSource {
    pub file: Arc<str>,
    pub span: ByteSpan,
}

impl From<&NoteSource> for muz_types::SourceLocation {
    fn from(source: &NoteSource) -> Self {
        Self {
            file: source.file.to_string(),
            span: source.span,
        }
    }
}

impl PartialEq for CallSites {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PatternNote {
    pub source: Option<NoteSource>,
    /// Inner expression followed by calls returning this note. A direct
    /// written note needs only its source until it enters a pattern call.
    pub calls: CallSites,
    pub at_ticks: i64,
    pub dur_ticks: i64,
    pub pitch: PitchSpec,
    pub velocity: f32,
    pub gate: f32,
    /// Lyric and vocal controls, each a typed field (never read from `tags`).
    pub vocal: VocalNoteMeta,
    /// Free labels (`.tag(name)`, drum lane names, `grace`).
    pub tags: Vec<String>,
    pub articulation: String,
    pub articulation_span: Option<ByteSpan>,
    pub glide_s: f64,
    pub slur: bool,
    pub tie: bool,
    pub express: BTreeMap<String, ExpressCurve>,
    /// Free-form typed user metadata (distinct from `express` instrument lanes).
    pub meta: BTreeMap<String, NoteMetaValue>,
    pub cc: Vec<(u8, f32)>,
    pub bend: Option<f32>,
    pub ks: Option<u8>,
    pub voicing_group: u64,
    /// The innermost [`PatternScope`] of its pattern whose modifiers reach this note;
    /// `None` when only the pattern's own `modifiers` do.
    pub scope: Option<u32>,
}

impl PatternNote {
    fn record_call(&mut self, file: &Arc<str>, span: ByteSpan) {
        if self.calls.sites.is_empty()
            && let Some(source) = &self.source
        {
            self.calls.sites.push(source.clone());
        }
        if self
            .calls
            .sites
            .last()
            .is_none_or(|loc| loc.span != span || loc.file != *file)
        {
            self.calls.sites.push(NoteSource {
                file: file.clone(),
                span,
            });
        }
    }

    /// The note's pitch as a MIDI note number. Before placement a `^n` degree
    /// note has no chord, so it is read as a step of `key`, the piece's key
    /// (C major when the piece declares none): `^3` in A minor is C.
    pub fn midi_in_key(&self, key: Option<muz_types::KeySignature>) -> f64 {
        match self.pitch {
            PitchSpec::Midi(m) => m,
            PitchSpec::ChordDegree { degree, octave } => {
                ((octave as i32 + 1) * 12 + (degree as i32) * 2) as f64
            }
            PitchSpec::Degree {
                degree,
                accidental,
                octave,
                shift_st,
                ..
            } => {
                key.unwrap_or(muz_types::KeySignature {
                    root: muz_types::PitchClass::C,
                    mode: muz_types::KeyMode::Major,
                })
                .degree_to_midi(degree as i16 - 1, accidental, octave)
                    + shift_st
            }
        }
    }

    /// Moves the note by `semitones`. A `^n` degree note stays a degree note
    /// and keeps following the chord where it is placed, moved by `semitones`.
    pub fn transpose(&mut self, semitones: f64) {
        match &mut self.pitch {
            PitchSpec::Midi(m) => *m += semitones,
            PitchSpec::Degree { shift_st, .. } => *shift_st += semitones,
            // Pattern values never hold a chord-member index (a sketch
            // coordinate): the evaluator reads a written `^n` as `Degree`.
            PitchSpec::ChordDegree { .. } => {
                debug_assert!(false, "a pattern note holds a sketch chord index")
            }
        }
    }

    pub fn end_ticks(&self) -> i64 {
        self.at_ticks + ((self.dur_ticks as f64) * (self.gate as f64)).round() as i64
    }

    /// The note as a record; a degree note's `pitch` is read in `key` (see
    /// [`PatternNote::midi_in_key`]).
    pub fn to_record_in_key(&self, key: Option<muz_types::KeySignature>) -> Value {
        let mut m = BTreeMap::new();
        m.insert(
            "at".into(),
            Value::quantity(self.at_ticks as f64, DimHint::Ticks),
        );
        m.insert(
            "dur".into(),
            Value::quantity(self.dur_ticks as f64, DimHint::Ticks),
        );
        m.insert(
            "pitch".into(),
            Value::Num {
                value: self.midi_in_key(key),
                dim: DimHint::Pitch,
                source: self
                    .calls
                    .pitch_source
                    .as_ref()
                    .or(self.source.as_ref())
                    .cloned(),
            },
        );
        m.insert(
            "velocity".into(),
            Value::quantity(self.velocity as f64, DimHint::Ratio),
        );
        m.insert(
            "gate".into(),
            Value::quantity(self.gate as f64, DimHint::Ratio),
        );
        let text = |v: &Option<String>| v.clone().map_or(Value::Null, Value::Str);
        m.insert("lyric".into(), text(&self.vocal.lyric));
        m.insert("style".into(), text(&self.vocal.style));
        m.insert("prompt".into(), text(&self.vocal.prompt));
        m.insert(
            "control".into(),
            self.vocal
                .control
                .map_or(Value::Null, |c| Value::Str(c.as_str().to_owned())),
        );
        m.insert(
            "seed".into(),
            self.vocal
                .seed
                .map_or(Value::Null, |s| Value::num(s as f64)),
        );
        m.insert(
            "take".into(),
            self.vocal
                .take
                .map_or(Value::Null, |t| Value::num(f64::from(t))),
        );
        m.insert(
            "tags".into(),
            Value::list(self.tags.iter().cloned().map(Value::Str).collect()),
        );
        m.insert("articulation".into(), Value::Str(self.articulation.clone()));
        m.insert(
            "glide_s".into(),
            Value::quantity(self.glide_s, DimHint::Seconds),
        );
        m.insert("slur".into(), Value::Bool(self.slur));
        m.insert("tie".into(), Value::Bool(self.tie));
        let mut expr_rec = BTreeMap::new();
        for (k, v) in &self.express {
            let val = match v {
                ExpressCurve::Scalar(s) => Value::quantity(*s as f64, DimHint::None),
                ExpressCurve::Piecewise(pts) => Value::list(
                    pts.iter()
                        .map(|(t, y)| {
                            Value::list(vec![Value::num(*t as f64), Value::num(*y as f64)])
                        })
                        .collect(),
                ),
            };
            expr_rec.insert(k.clone(), val);
        }
        m.insert("express".into(), Value::record(expr_rec));
        let meta_rec = self
            .meta
            .iter()
            .map(|(k, v)| (k.clone(), v.to_value()))
            .collect();
        m.insert("meta".into(), Value::record(meta_rec));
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
                Some(b) => Value::quantity(b as f64, DimHint::Semitones),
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
        // Notes sharing a group sound as one chord (`strum` staggers them);
        // `from_notes` keeps the grouping.
        m.insert("group".into(), Value::num(self.voicing_group as f64));
        Value::record(m)
    }

    /// Reads a note record returned to `callee` (`map_notes`, `from_notes`,
    /// ...). Fields it does not give keep the values of `fallback`. A field
    /// notes do not have, or a value of the wrong kind or dimension, is an
    /// error: `{ keyswitch: 24 }` used to be ignored without a word. A degree
    /// note of `fallback` whose record comes back with the pitch it was read
    /// as in `key` stays a degree note, so it still follows the chord where
    /// it is placed.
    pub fn from_record(
        rec: &BTreeMap<String, Value>,
        fallback: Option<&Self>,
        callee: &str,
        key: Option<muz_types::KeySignature>,
    ) -> Result<Self, EvalErrorKind> {
        let mut out = fallback.cloned().unwrap_or(Self {
            calls: Default::default(),
            source: None,
            at_ticks: 0,
            dur_ticks: CANONICAL_PPQ,
            pitch: PitchSpec::Midi(60.0),
            velocity: 0.8,
            gate: 0.92,
            vocal: VocalNoteMeta::default(),
            tags: Vec::new(),
            articulation: String::new(),
            articulation_span: None,
            glide_s: 0.0,
            slur: false,
            tie: false,
            express: BTreeMap::new(),
            meta: BTreeMap::new(),
            cc: Vec::new(),
            bend: None,
            ks: None,
            voicing_group: 0,
            scope: None,
        });
        if let Some(field) = rec
            .keys()
            .find(|k| !NOTE_FIELDS.contains(&k.as_str()) && !NOTE_INPUTS.contains(&k.as_str()))
        {
            return Err(EvalErrorKind::UnknownNoteField {
                callee: callee.to_owned(),
                field: field.clone(),
                candidates: nearest_names(field, NOTE_FIELDS.iter().chain(NOTE_INPUTS).copied()),
            });
        }
        let wrong_kind =
            |field: &str, expected: &'static str, found: &Value| EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: field.to_owned(),
                expected,
                found: found.type_name(),
            };
        // A number of one of `dims` (or plain), read as is.
        let number = |field: &str, v: &Value, dims: &[DimHint], expected: &'static str| match v {
            Value::Num { value, dim, .. } if *dim == DimHint::None || dims.contains(dim) => {
                Ok(*value)
            }
            Value::Num { dim, .. } => Err(EvalErrorKind::ArgumentUnit {
                callee: callee.to_owned(),
                name: field.to_owned(),
                expected,
                found: dim.label(),
            }),
            other => Err(wrong_kind(field, expected, other)),
        };
        const BEATS: &str = "score time (`beats`) or a plain number of beats";
        let given = |name: &str| rec.get(name).filter(|v| !matches!(v, Value::Null));
        for field in ["at", "dur"] {
            if let Some(v) = given(field) {
                number(field, v, &[DimHint::Ticks], BEATS)?;
                let ticks = v.as_ticks().unwrap_or_default();
                if field == "at" {
                    out.at_ticks = ticks;
                } else {
                    out.dur_ticks = ticks.max(1);
                }
            }
        }
        if let Some(v) = given("pitch") {
            out.calls.pitch_source = v.number_source();
            let midi = match v {
                Value::Str(s) => parse_scientific_pitch(s),
                v => Some(number(
                    "pitch",
                    v,
                    &[DimHint::Pitch],
                    "a pitch or a plain MIDI note number",
                )?),
            };
            let Some(midi) = midi else {
                return Err(wrong_kind(
                    "pitch",
                    "a pitch or a plain MIDI note number",
                    v,
                ));
            };
            let unchanged_degree = fallback.is_some_and(|f| {
                matches!(f.pitch, PitchSpec::Degree { .. }) && f.midi_in_key(key) == midi
            });
            if !unchanged_degree {
                out.pitch = PitchSpec::Midi(midi);
            }
        }
        for field in ["velocity", "vel"] {
            if let Some(v) = given(field) {
                let f = number(
                    field,
                    v,
                    &[DimHint::Ratio],
                    "a ratio (`%`) or a plain number",
                )?;
                out.velocity = (f as f32).clamp(0.0, 1.0);
            }
        }
        if let Some(v) = given("gate") {
            let f = number(
                "gate",
                v,
                &[DimHint::Ratio],
                "a ratio (`%`) or a plain number",
            )?;
            out.gate = (f as f32).clamp(0.01, 2.0);
        }
        // `tags` replaces the tag list first (preserving order). When `tag` is
        // also given, it is applied strictly after `tags` and moved/appended to
        // the end without duplicates so `tag` deterministically holds last-tag
        // semantics. Neither `tags` nor `tag` is ever a lyric.
        if let Some(v) = given("tags") {
            let Value::List(xs) = v else {
                return Err(wrong_kind("tags", "a list of strings", v));
            };
            out.tags = xs
                .iter()
                .map(|x| match x {
                    Value::Str(s) => Ok(s.clone()),
                    other => Err(wrong_kind("tags", "a list of strings", other)),
                })
                .collect::<Result<_, _>>()?;
        }
        if let Some(v) = given("tag") {
            let Value::Str(s) = v else {
                return Err(wrong_kind("tag", "a string", v));
            };
            if !s.is_empty() {
                out.tags.retain(|t| t != s);
                out.tags.push(s.clone());
            }
        }
        // The vocal fields: a string each (`null` clears it), `control` one of
        // its modes, `seed` and `take` whole numbers.
        for field in ["lyric", "style", "prompt"] {
            let Some(v) = rec.get(field) else { continue };
            let text = match v {
                Value::Null => None,
                Value::Str(s) => Some(s.clone()),
                other => return Err(wrong_kind(field, "a string", other)),
            };
            match field {
                "lyric" => out.vocal.lyric = text,
                "style" => out.vocal.style = text,
                _ => out.vocal.prompt = text,
            }
        }
        if let Some(v) = rec.get("control") {
            out.vocal.control = match v {
                Value::Null => None,
                Value::Str(s) => Some(VocalControl::parse(s).ok_or_else(|| {
                    EvalErrorKind::ParameterValue {
                        device: callee.to_owned(),
                        name: "control".to_owned(),
                        found: s.clone(),
                        valid: VocalControl::NAMES
                            .iter()
                            .map(|n| (*n).to_owned())
                            .collect(),
                    }
                })?),
                other => return Err(wrong_kind("control", "`\"score\"` or `\"melody\"`", other)),
            };
        }
        for (field, max) in [("seed", u64::MAX as f64), ("take", f64::from(u32::MAX))] {
            let Some(v) = rec.get(field) else { continue };
            let whole = match v {
                Value::Null => None,
                v => {
                    let f = number(field, v, &[], "a non-negative whole number")?;
                    if !(f >= 0.0 && f.fract() == 0.0 && f <= max) {
                        return Err(EvalErrorKind::ArgumentRange {
                            callee: callee.to_owned(),
                            name: field.to_owned(),
                            value: f,
                            min: 0.0,
                            max,
                            unit: crate::perf_meta::ArgUnit::Whole,
                        });
                    }
                    Some(f)
                }
            };
            match field {
                "seed" => out.vocal.seed = whole.map(|f| f as u64),
                _ => out.vocal.take = whole.map(|f| f as u32),
            }
        }
        if let Some(v) = given("articulation") {
            let Value::Str(s) = v else {
                return Err(wrong_kind("articulation", "a string", v));
            };
            if out.articulation != *s {
                out.articulation_span = None;
            }
            out.articulation = s.clone();
        }
        for field in ["glide_s", "glide"] {
            if let Some(v) = given(field) {
                let expected = "a time (`ms`, `s`) or a plain number of seconds";
                out.glide_s = number(field, v, &[DimHint::Seconds], expected)?.max(0.0);
            }
        }
        for field in ["slur", "tie"] {
            if let Some(v) = given(field) {
                let Value::Bool(b) = v else {
                    return Err(wrong_kind(field, "a bool", v));
                };
                if field == "slur" {
                    out.slur = *b;
                } else {
                    out.tie = *b;
                }
            }
        }
        if let Some(v) = given("express") {
            let Value::Record(em) = v else {
                return Err(wrong_kind("express", "a record of expression lanes", v));
            };
            out.express = parse_express_record(em);
        }
        if let Some(v) = rec.get("meta") {
            match v {
                Value::Null => out.meta.clear(),
                Value::Record(mm) => {
                    out.meta = parse_meta_record(mm, callee)?;
                }
                other => return Err(wrong_kind("meta", "a record of user metadata", other)),
            }
        }
        if let Some(v) = given("cc") {
            let pair = |item: &Value| match item {
                Value::List(pair) if pair.len() == 2 => {
                    match (pair[0].as_f64(), pair[1].as_f64()) {
                        (Some(c), Some(val)) => Some((c.clamp(0.0, 127.0) as u8, val as f32)),
                        _ => None,
                    }
                }
                _ => None,
            };
            let Value::List(ccs) = v else {
                return Err(wrong_kind("cc", "a list of `[controller, value]` pairs", v));
            };
            out.cc = ccs
                .iter()
                .map(|item| {
                    pair(item).ok_or_else(|| wrong_kind("cc", "a `[controller, value]` pair", item))
                })
                .collect::<Result<_, _>>()?;
        }
        if let Some(v) = given("bend") {
            let f = number(
                "bend",
                v,
                &[DimHint::Semitones],
                "an interval (`st`, `c`) or a plain number of semitones",
            )?;
            out.bend = if f.abs() > 1e-6 { Some(f as f32) } else { None };
        }
        if let Some(v) = rec.get("ks") {
            out.ks = match v {
                Value::Null => None,
                v => match v.as_pitch_midi() {
                    Some(k) => Some(k.round().clamp(0.0, 127.0) as u8),
                    None => return Err(wrong_kind("ks", "a pitch or a plain MIDI note number", v)),
                },
            };
        }
        if let Some(v) = given("group") {
            let g = number("group", v, &[], "a whole number")?;
            out.voicing_group = g.max(0.0) as u64;
        }
        Ok(out)
    }
}

/// The evaluator accepts three additional names only when writing a record.
const NOTE_INPUTS: &[&str] = &["glide", "tag", "vel"];

const NOTE_FIELDS: &[&str] = &[
    "articulation",
    "at",
    "bend",
    "cc",
    "control",
    "dur",
    "express",
    "gate",
    "glide_s",
    "group",
    "ks",
    "lyric",
    "meta",
    "pitch",
    "prompt",
    "seed",
    "slur",
    "style",
    "tags",
    "take",
    "tie",
    "velocity",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PatternVal {
    pub notes: Vec<PatternNote>,
    pub span_ticks: i64,
    pub gestures: Vec<ScoreGesture>,
    /// Modifiers that reach every note, after any [`PatternScope`] of the note.
    pub modifiers: Vec<PerformModifier>,
    /// Modifiers that reach only some notes: those of a pattern combined into this one
    /// (`seq`, `stack`, a splice, a part's declarations), each kept to its own notes.
    pub scopes: Vec<PatternScope>,
    /// The `score { }` or `drums { }` notation the value was read from, if any.
    pub notation: NotationSource,
}

/// The `score { }` or `drums { }` notation a pattern value was read from. A
/// value alone lays its bars out in the piece's default meter; where it is
/// placed, its bars take the meters of the place instead
/// (`Evaluator::relayout_at`). Not part of the value's identity: two patterns
/// with equal notes are equal.
///
/// A `drums { }` value is read again in the bars of its place, while its notes
/// and span are still the ones the blocks gave (`* n`, `.repeat(n)` and `seq`
/// of such values keep it). A `score { }` value keeps the music of each bar and
/// moves the bar to where it starts in the place, while its span and the
/// onsets of its notes are still ones the notation gave, whatever else changed
/// (`.transpose`, `.with`, `filter_notes`, `map_notes` of pitches, levels or
/// lengths keep it).
#[derive(Clone, Debug, Default)]
pub struct NotationSource(Option<Rc<Notation>>);

/// A `drums { }` block with the module it is written in and the local names
/// it was read with (its step annotations may use them: `x@vel(level)`).
type DrumBlockRef = (Rc<DrumsBlock>, Arc<str>, Scope);

#[derive(Debug)]
pub struct Notation {
    /// The `drums { }` blocks, each with the module it is written in, in
    /// order; empty for `score { }` notation.
    blocks: Vec<DrumBlockRef>,
    /// Every bar written, as (start, length of its music) in the default layout.
    pub(crate) bars: Vec<(i64, i64)>,
    /// The notes and span the notation gave in the default meter.
    notes: Vec<PatternNote>,
    span_ticks: i64,
}

impl PartialEq for NotationSource {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl NotationSource {
    fn drums(blocks: Vec<DrumBlockRef>, bars: Vec<(i64, i64)>, laid_out: &PatternVal) -> Self {
        Self(Some(Rc::new(Notation {
            blocks,
            bars,
            notes: laid_out.notes.clone(),
            span_ticks: laid_out.span_ticks,
        })))
    }

    fn score(bars: Vec<(i64, i64)>, laid_out: &PatternVal) -> Self {
        Self::drums(Vec::new(), bars, laid_out)
    }

    /// The notation, when `pat` still holds what it gave: exactly its notes
    /// for drums; for a score, the same span and only onsets it wrote, so that
    /// each note still belongs to the bar it was written in.
    pub(crate) fn intact(&self, pat: &PatternVal) -> Option<&Notation> {
        self.0.as_deref().filter(|n| {
            n.span_ticks == pat.span_ticks
                && if n.blocks.is_empty() {
                    let onsets: BTreeSet<i64> = n.notes.iter().map(|n| n.at_ticks).collect();
                    pat.notes.iter().all(|p| onsets.contains(&p.at_ticks))
                } else {
                    n.notes == pat.notes
                }
        })
    }

    /// The bars the value was written in, whether or not its notes changed since.
    pub fn bars(&self) -> Option<&[(i64, i64)]> {
        self.0.as_deref().map(|n| n.bars.as_slice())
    }

    /// `items` one after another, when every one is intact notation of one kind.
    fn concat<'a>(items: impl IntoIterator<Item = &'a PatternVal>, out: &PatternVal) -> Self {
        let mut blocks = Vec::new();
        let mut bars = Vec::new();
        let mut drums = None;
        let mut offset = 0;
        for item in items {
            let Some(n) = item.notation.intact(item) else {
                return Self::default();
            };
            let is_drums = !n.blocks.is_empty();
            if *drums.get_or_insert(is_drums) != is_drums {
                return Self::default();
            }
            blocks.extend(n.blocks.iter().cloned());
            bars.extend(n.bars.iter().map(|(s, l)| (s + offset, *l)));
            offset += item.span_ticks;
        }
        if drums.is_none() {
            return Self::default();
        }
        Self::drums(blocks, bars, out)
    }

    /// `items` at once, when every one is an intact score with the same bars.
    fn stack<'a>(items: impl IntoIterator<Item = &'a PatternVal>, out: &PatternVal) -> Self {
        let mut bars: Option<Vec<(i64, i64)>> = None;
        for item in items {
            let Some(n) = (item.notation.intact(item))
                .filter(|n| n.blocks.is_empty() && n.span_ticks == out.span_ticks)
            else {
                return Self::default();
            };
            let all = bars.get_or_insert_with(|| n.bars.clone());
            if !all.iter().map(|b| b.0).eq(n.bars.iter().map(|b| b.0)) {
                return Self::default();
            }
            for (bar, other) in all.iter_mut().zip(&n.bars) {
                bar.1 = bar.1.max(other.1);
            }
        }
        bars.map_or_else(Self::default, |bars| Self::score(bars, out))
    }
}

/// A pattern value placed where its bars may have another meter.
#[derive(Debug)]
pub enum Relayout {
    /// Its bars already line up with the bars of the place, or it was not
    /// written in bars.
    Same,
    /// The value laid out in the bars of the place. `overfull` is the first
    /// bar whose music fitted the meter it was written in but is longer than
    /// the bar of the place it lands on, so what follows it starts late.
    Relaid {
        pattern: PatternVal,
        overfull: Option<OverfullBar>,
    },
    /// Its bars do not line up with the place from bar `bar` (counted from 1)
    /// on, and its notes changed too much since they were written to lay it out
    /// again.
    Misaligned { bar: u32 },
}

/// A bar of a pattern value longer than the bar of the place it lands on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverfullBar {
    /// The bar of the value, counted from 1.
    pub bar: u32,
    /// The length of its music, in ticks.
    pub length: i64,
    /// The meter and length of the bar of the place.
    pub meter: Meter,
    pub holds: i64,
}

impl PatternVal {
    /// Like [`Self::recompute_span`], but a note sounding past `limit` (the end
    /// of the form, into the tail) lengthens the span only up to `limit`.
    pub fn recompute_span_within(&mut self, limit: i64) {
        let max_end = self
            .notes
            .iter()
            .map(|n| (n.at_ticks + n.dur_ticks).min(limit))
            .max()
            .unwrap_or(0);
        self.span_ticks = self.span_ticks.max(max_end);
    }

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
            KitPadSourceVal::Device(d)
                if d.asset_path.is_some() && d.spec.type_id != "sampler.sfz" =>
            {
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

    pub fn into_instance(
        self,
        node_id: NodeId,
        path: String,
    ) -> (DeviceInstanceSpec, Option<(String, f32)>) {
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
    Expr(Arc<Expr>),
    Block {
        stmts: Vec<Stmt>,
        tail: Option<Box<Expr>>,
    },
}

#[derive(Clone, Debug)]
pub struct ClosureVal {
    pub params: Arc<[ParamDecl]>,
    pub body: ClosureBody,
    pub captured: Scope,
    pub module_key: Arc<str>,
    /// The declared return type of a `fn`, checked against each result.
    pub return_ty: Option<TypeRef>,
}

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Num {
        /// Carried through binding, indexing and callback arguments. Numerical
        /// operations start a new expression, never guessing between operands.
        source: Option<NoteSource>,
        value: f64,
        dim: DimHint,
    },
    Str(String),
    List(Rc<Vec<Value>>),
    Record(Rc<BTreeMap<String, Value>>),
    Range {
        start: f64,
        end: f64,
        dim: DimHint,
    },
    SendAt {
        target: String,
        gain_db: f32,
    },
    Closure(Rc<ClosureVal>),
    Module(Rc<BTreeMap<String, Value>>),
    Pattern(Rc<PatternVal>),
    Device(Rc<DeviceVal>),
    Curve(Rc<CurveVal>),
    Ir(ProceduralIrSpec),
    Modifier(PerformModifier),
    PatchRef {
        name: String,
        /// The patch compiled with its declared defaults.
        compiled: Rc<CompiledPatch>,
        /// The declaration, so that each call compiles its own instance; `None` when the
        /// patch failed to compile (the error is already reported).
        source: Option<Rc<PatchSource>>,
    },
}

impl Value {
    // map and flat_map return patterns inside lists. Keep the invocation
    // before seq/stack takes the patterns out. Avoid expanding shared trees
    // of nested lists on every function return.
    fn record_pattern_call(&mut self, file: &Arc<str>, span: ByteSpan) {
        let record = |pattern: &mut Rc<PatternVal>| {
            for note in &mut Rc::make_mut(pattern).notes {
                note.record_call(file, span);
            }
        };
        match self {
            Self::Pattern(pattern) => record(pattern),
            Self::List(items) if items.iter().any(|item| matches!(item, Self::Pattern(_))) => {
                for item in Rc::make_mut(items) {
                    if let Self::Pattern(pattern) = item {
                        record(pattern);
                    }
                }
            }
            _ => {}
        }
    }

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
        params: Arc<[ParamDecl]>,
        body: ClosureBody,
        captured: Scope,
        module_key: Arc<str>,
    ) -> Self {
        Self::Closure(Rc::new(ClosureVal {
            params,
            body,
            captured,
            module_key,
            return_ty: None,
        }))
    }

    /// A `fn` declaration: a closure whose results are checked against its
    /// declared return type (`fn f(x): Freq = x` called with `3s` is an error).
    pub fn function(
        params: Vec<ParamDecl>,
        body: ClosureBody,
        module_key: String,
        return_ty: Option<TypeRef>,
    ) -> Self {
        Self::Closure(Rc::new(ClosureVal {
            params: params.into(),
            body,
            captured: Scope::new(),
            module_key: module_key.into(),
            return_ty,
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

    pub fn quantity(value: f64, dim: DimHint) -> Self {
        Self::Num {
            value,
            dim,
            source: None,
        }
    }

    fn number_source(&self) -> Option<NoteSource> {
        match self {
            Self::Num { source, .. } => source.clone(),
            _ => None,
        }
    }

    pub fn num(value: f64) -> Self {
        Self::quantity(value, DimHint::None)
    }

    pub fn ticks(t: i64) -> Self {
        Self::quantity(t as f64, DimHint::Ticks)
    }

    pub(crate) const DEFAULT_MUTE_FLOOR_DB: f64 = -76.;

    pub(crate) fn window_floor_db(floor: Option<&Value>) -> Result<f64, String> {
        match floor {
            None | Some(Value::Null) => Ok(Self::DEFAULT_MUTE_FLOOR_DB),
            Some(Value::Num { value, dim: DimHint::Db | DimHint::None, .. })
                if (-160.0..=0.0).contains(value) => Ok(*value),
            _ => Err("Mute window `floor_db` must be a finite dB number between `-160dB` and `0dB` inclusive. Use `silent = true` for exact zero.".into()),
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Num { value, .. } => Some(*value),
            Self::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    /// Short name of the value's kind, for diagnostics.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Num { .. } => "number",
            Self::Str(_) => "string",
            Self::List(_) => "list",
            Self::Record(_) => "record",
            Self::Range { .. } => "range",
            Self::SendAt { .. } => "send",
            Self::Closure(_) => "function",
            Self::Module(_) => "module",
            Self::Pattern(_) => "pattern",
            Self::Device(_) => "device",
            Self::Curve(_) => "curve",
            Self::Ir(_) => "impulse response",
            Self::Modifier(_) => "modifier",
            Self::PatchRef { .. } => "patch",
        }
    }

    pub fn as_ticks(&self) -> Option<i64> {
        match self {
            Self::Num {
                value,
                dim: DimHint::Ticks,
                ..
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
}

pub struct Evaluator {
    pub root_dir: PathBuf,
    pub builtins: BTreeMap<String, DeviceSpec>,
    pub modules: BTreeMap<String, BTreeMap<String, Value>>,
    pub current_module: Arc<str>,
    pub spine: Option<FormSpine>,
    pub default_meter: Meter,
    /// Bar lengths of every meter the piece declares anywhere, in ticks.
    pub declared_bar_ticks: BTreeSet<i64>,
    /// Every meter the piece declares anywhere (form sections, meter changes,
    /// part-local meters and the default).
    pub declared_meters: Vec<Meter>,
    /// Non-fatal diagnostics collected while evaluating and lowering.
    pub warnings: Vec<Diagnostic>,
    pub next_group_id: u64,
    part_patterns_by_name: BTreeMap<String, Rc<PatternVal>>,
    /// Nesting of the expressions and calls being evaluated.
    depth: usize,
    /// Nesting of the function calls being evaluated.
    call_depth: usize,
    /// Most nested function calls and expression levels allowed; see
    /// [`Evaluator::use_deep_stack`].
    call_limit: usize,
    expr_limit: usize,
    /// Declared track, bus and part ids (plus `master`). A bare identifier that
    /// is not bound but names one of these evaluates to its routing name.
    routing_symbols: BTreeSet<String>,
    /// Set while evaluating text (`lyrics <expr>`): a routing id is not a value
    /// there, so an unbound name is reported instead of read as its own text.
    text_only: bool,
    pending_error: Option<PendingError>,
    /// Module the evaluation in progress was entered from.
    entry_module: Arc<str>,
    /// Spans of the calls in progress that are written in `entry_module`.
    entry_call_sites: Vec<ByteSpan>,
    /// Set by `eval_with_item` for the call it evaluates: a built-in modifier
    /// name resolves to the modifier even when a function shadows it.
    builtin_modifier_first: bool,
    /// Argument spans of the call whose arguments `eval_args` evaluated last, for
    /// patch-constructor diagnostics.
    last_call_args: Option<CallArgSpans>,
    /// Computed patch tables; see [`Evaluator::computed_table_value`].
    computed_table_cache: BTreeMap<TableKey, Value>,
    /// Latest results of [`Evaluator::note_records`], oldest first.
    note_records_cache: VecDeque<NoteRecords>,
}

/// Note lists kept by [`Evaluator::note_records`].
const NOTE_RECORDS_KEPT: usize = 8;

/// The records of one pattern's notes. The weak reference keeps the pattern's address
/// from being reused without keeping its notes alive or making an edit copy them.
struct NoteRecords {
    pattern: Weak<PatternVal>,
    key: Option<muz_types::KeySignature>,
    records: Value,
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
            current_module: "".into(),
            spine: None,
            default_meter: Meter { beats: 4, unit: 4 },
            declared_bar_ticks: BTreeSet::new(),
            declared_meters: Vec::new(),
            warnings: Vec::new(),
            next_group_id: 1,
            part_patterns_by_name: BTreeMap::new(),
            depth: 0,
            call_depth: 0,
            call_limit: DEFAULT_CALL_LIMIT,
            expr_limit: DEFAULT_EXPR_LIMIT,
            routing_symbols: BTreeSet::from(["master".to_owned()]),
            text_only: false,
            pending_error: None,
            entry_module: "".into(),
            entry_call_sites: Vec::new(),
            builtin_modifier_first: false,

            last_call_args: None,
            computed_table_cache: BTreeMap::new(),
            note_records_cache: VecDeque::new(),
        }
    }

    /// Allows the nesting that fits a thread with [`DEEP_EVAL_STACK_BYTES`]
    /// of stack ([`DEEP_CALL_LIMIT`] calls). Call only on such a thread; the
    /// default limits fit an ordinary one.
    pub fn use_deep_stack(&mut self) {
        self.call_limit = DEEP_CALL_LIMIT;
        self.expr_limit = DEEP_EXPR_LIMIT;
    }

    /// Declares a track, bus or part id so that forward and cross-file routing
    /// references to it resolve.
    pub fn declare_routing_symbol(&mut self, name: &str) {
        self.routing_symbols.insert(name.to_owned());
    }

    /// Declares every track, bus and part id of `file`.
    pub fn declare_routing_symbols(&mut self, file: &SourceFile) {
        for item in &file.items {
            match item {
                Item::Track(t) => self.declare_routing_symbol(&t.name.name),
                Item::Bus(b) => self.declare_routing_symbol(&b.name.name),
                Item::Part(p) => self.declare_routing_symbol(&p.name.name),
                _ => {}
            }
        }
    }

    pub fn is_routing_symbol(&self, name: &str) -> bool {
        self.routing_symbols.contains(name)
    }

    /// Records `kind` as the failure in progress and returns its message as the error.
    fn fail<T>(&mut self, kind: EvalErrorKind) -> Result<T, String> {
        let message = kind.message();
        self.pending_error = Some(PendingError {
            message: message.clone(),
            kind,
            origin: None,
            entry_span: None,
        });
        Err(message)
    }

    /// The dimension shared by two arguments of `function` (see
    /// [`comparable_dim`]); two dimensions that may not meet are an error.
    fn common_dim(
        &mut self,
        function: &'static str,
        a: DimHint,
        b: DimHint,
    ) -> Result<DimHint, String> {
        match comparable_dim(a, b) {
            Some(d) => Ok(d),
            None => self.fail(EvalErrorKind::DimensionMismatch {
                function,
                lhs: a.label(),
                rhs: b.label(),
            }),
        }
    }

    /// `result` of `function` applied to `input`, or an error when it overflowed.
    fn finite_result(
        &mut self,
        function: &'static str,
        input: f64,
        result: f64,
    ) -> Result<Value, String> {
        if result.is_finite() || !input.is_finite() {
            Ok(Value::num(result))
        } else {
            self.fail(EvalErrorKind::MathOverflow {
                function,
                value: input,
            })
        }
    }

    /// Notes where an error is passing through, innermost expression first.
    fn locate_error(&mut self, message: &str, span: ByteSpan) {
        if self
            .pending_error
            .as_ref()
            .is_none_or(|p| p.message != message)
        {
            self.pending_error = Some(PendingError {
                message: message.to_owned(),
                kind: EvalErrorKind::Other,
                origin: None,
                entry_span: None,
            });
        }
        let in_entry = self.current_module == self.entry_module;
        if let Some(p) = self.pending_error.as_mut() {
            if p.origin.is_none() {
                p.origin = Some((self.current_module.to_string(), span));
            }
            if p.entry_span.is_none() && in_entry {
                p.entry_span = Some(span);
            }
        }
    }

    /// Takes the structured form of the failure the last evaluation returned.
    pub fn take_error(&mut self) -> Option<EvalError> {
        let p = self.pending_error.take()?;
        let (file, span) = match p.origin {
            Some((file, span)) => (file, Some(span)),
            None => (self.entry_module.to_string(), None),
        };
        Some(EvalError {
            kind: p.kind,
            message: p.message,
            file,
            span,
            entry_file: self.entry_module.to_string(),
            entry_span: p.entry_span,
        })
    }

    /// Takes the span of the innermost failing expression written in the module
    /// the last evaluation was entered from, so it pairs with that module's file.
    pub fn take_error_span(&mut self) -> Option<ByteSpan> {
        self.pending_error.take().and_then(|p| p.entry_span)
    }

    /// Builds the diagnostic for the failure the last evaluation returned.
    /// `message` is the `Err` it returned; `code`, `file` and `span` are used
    /// when the failure has no structured form or no span of its own.
    pub fn error_diagnostic(
        &mut self,
        code: DiagCode,
        file: &str,
        span: ByteSpan,
        message: String,
    ) -> Diagnostic {
        match self.take_error() {
            Some(err) if err.message == message => err.to_diagnostic(code, file, span),
            _ => Diagnostic {
                code: code.to_owned(),
                severity: DiagnosticSeverity::Error,
                file: file.to_owned(),
                span,
                message,
            },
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
        let whole_bars = length >= expected - TOLERANCE && rest.min(expected - rest) <= TOLERANCE;
        let fits = if literal.is_some() {
            (length - expected).abs() <= TOLERANCE
                || (bar
                    .items
                    .iter()
                    .filter(|i| {
                        !matches!(
                            i,
                            ScoreItem::Note { grace: true, .. }
                                | ScoreItem::Chord { grace: true, .. }
                        )
                    })
                    .count()
                    == 1
                    && whole_bars)
        } else {
            // A splice may span bars of other meters, which cannot be counted here.
            length == 0 || whole_bars || self.declared_bar_ticks.iter().any(|&t| t != expected)
        };
        if fits
            || self
                .warnings
                .iter()
                .any(|d| d.code == DiagCode::W0301 && d.file == file && d.span == bar.span)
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
            code: DiagCode::W0301,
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

    /// A pitch argument of a pattern builder: a pitch, a pitch name or a
    /// plain MIDI note number. `note(1s, ...)` is an error, not MIDI 1.
    fn pitch_arg(&mut self, callee: &str, name: &str, value: &Value) -> Result<f64, String> {
        let unit = units::ParamUnit::Pitch;
        match value {
            Value::Num {
                value,
                dim: DimHint::Pitch | DimHint::None,
                ..
            } => Ok(*value),
            Value::Str(s) if parse_scientific_pitch(s).is_some() => {
                Ok(parse_scientific_pitch(s).expect("checked"))
            }
            Value::Num { dim, .. } => self.fail(EvalErrorKind::ArgumentUnit {
                callee: callee.to_owned(),
                name: name.to_owned(),
                expected: unit.expected(),
                found: dim.label(),
            }),
            other => self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: name.to_owned(),
                expected: unit.expected(),
                found: other.type_name(),
            }),
        }
    }

    /// Ticks of the `dur` argument of `note`, `chord` or `rest`: `beats` or a
    /// plain number of beats, one beat when not given. `note(c4, 1s)` used to
    /// last one beat; a time in seconds is an error. A note must last longer
    /// than zero, a rest may not be negative.
    fn duration_arg(
        &mut self,
        callee: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
        index: usize,
        sounding: bool,
    ) -> Result<i64, String> {
        let beats =
            self.modifier_value(callee, pos, named, Some(index), &["dur"], Arg::Beats, 1.0)?;
        let ticks = (beats * CANONICAL_PPQ as f64).round() as i64;
        let min = i64::from(sounding);
        if ticks < min {
            return self.fail(EvalErrorKind::ArgumentRange {
                callee: callee.to_owned(),
                name: "dur".to_owned(),
                value: beats,
                min: min as f64 / CANONICAL_PPQ as f64,
                max: f64::INFINITY,
                unit: crate::perf_meta::ArgUnit::Beats,
            });
        }
        Ok(ticks)
    }

    /// A condition of `if`, `!`, `&&`, `||` or a predicate: `true` or `false`.
    /// A number, string, list or `null` used to count as truthy or falsy, so
    /// `if n.velocity` or a predicate returning a note passed silently.
    fn condition(&mut self, what: &str, value: Value) -> Result<bool, String> {
        match value {
            Value::Bool(b) => Ok(b),
            other => self.fail(EvalErrorKind::ArgumentType {
                callee: what.to_owned(),
                name: "condition".to_owned(),
                expected: "`true` or `false`",
                found: other.type_name(),
            }),
        }
    }

    /// The `velocity` (0 to 1) and `gate` (0.01 to 2) of `note` or `chord`.
    /// Values outside those ranges are errors unless `clamp` is true for velocity.
    fn velocity_and_gate(
        &mut self,
        callee: &str,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
        clamp_vel: bool,
    ) -> Result<(f32, f32), String> {
        let vel_range = if clamp_vel {
            Arg::Ratio(f64::MIN, f64::MAX)
        } else {
            Arg::Ratio(0.0, 1.0)
        };
        let velocity = self.modifier_value(
            callee,
            pos,
            named,
            Some(2),
            &["velocity", "vel"],
            vel_range,
            0.8,
        )?;
        let velocity = if clamp_vel {
            velocity.clamp(0.0, 1.0)
        } else {
            velocity
        };
        let gate = self.modifier_value(
            callee,
            pos,
            named,
            None,
            &["gate"],
            Arg::Ratio(0.01, 2.0),
            0.92,
        )?;
        Ok((velocity as f32, gate as f32))
    }

    pub fn module_env_mut(&mut self, key: &str) -> &mut BTreeMap<String, Value> {
        self.modules.entry(key.to_owned()).or_default()
    }

    pub fn get_binding(&self, module_key: &str, name: &str) -> Option<&Value> {
        self.modules.get(module_key).and_then(|m| m.get(name))
    }

    /// Evaluates one item of a `with` clause in module `module_key`. A call
    /// named after a built-in modifier (`flam(25ms)`) builds that modifier
    /// even when an imported function of the same name is in scope, so
    /// `use "std/perform.mz"` cannot shadow it. The item must evaluate to a
    /// modifier, a list of modifiers or a record of vocal options; anything
    /// else is an error (E0353) instead of being dropped.
    pub fn eval_with_item(&mut self, module_key: &str, expr: &Expr) -> Result<Value, String> {
        let prev = std::mem::replace(&mut self.current_module, module_key.into());
        let result = self.eval_with_position(expr, &Scope::new());
        self.current_module = prev;
        let value = result?;
        fn is_modifier_item(v: &Value) -> bool {
            match v {
                Value::Modifier(_) | Value::Record(_) => true,
                Value::List(xs) => xs.iter().all(is_modifier_item),
                _ => false,
            }
        }
        if is_modifier_item(&value) {
            return Ok(value);
        }
        let message = self.fail::<()>(EvalErrorKind::NotAModifier {
            found: value.type_name(),
        });
        let message = message.unwrap_err();
        self.locate_error(&message, expr.span);
        Err(message)
    }

    pub fn eval_in_module(
        &mut self,
        module_key: &str,
        expr: &Expr,
        locals: &Scope,
    ) -> Result<Value, String> {
        let prev = std::mem::replace(&mut self.current_module, module_key.into());
        let res = self.eval_expr(expr, locals);
        self.current_module = prev;
        res
    }

    /// Evaluates `expr` in `module_key` where text is expected (`lyrics <expr>`):
    /// a track, bus or part id written anywhere in it is an undefined name, not
    /// the text of the id.
    pub fn eval_text_in_module(&mut self, module_key: &str, expr: &Expr) -> Result<Value, String> {
        let prev = std::mem::replace(&mut self.text_only, true);
        let res = self.eval_in_module(module_key, expr, &Scope::new());
        self.text_only = prev;
        res
    }

    pub fn eval_expr(&mut self, expr: &Expr, locals: &Scope) -> Result<Value, String> {
        if self.depth == 0 {
            self.pending_error = None;
            self.entry_module = self.current_module.clone();
            self.entry_call_sites.clear();
        }
        if self.depth >= self.expr_limit {
            return self.fail(EvalErrorKind::RecursionLimit {
                function: String::new(),
                limit: self.expr_limit,
            });
        }
        self.depth += 1;
        let mut result = self.eval_expr_inner(expr, locals);
        if let Ok(Value::Num {
            source,
            dim: DimHint::Pitch | DimHint::None,
            ..
        }) = &mut result
            && source.is_none()
        {
            *source = Some(NoteSource {
                file: self.current_module.clone(),
                span: expr.span,
            });
        }
        self.depth -= 1;
        if let Err(message) = &result {
            self.locate_error(message, expr.span);
        }
        result
    }

    pub(crate) fn tempo_start_bpm(t: &muz_types::TempoCurve) -> f64 {
        match t {
            muz_types::TempoCurve::ConstantBpm(b) => *b,
            muz_types::TempoCurve::LinearRamp { start_bpm, .. } => *start_bpm,
            muz_types::TempoCurve::PiecewisePoints(pts) => {
                pts.first().map_or(120.0, |(_, b, _)| *b)
            }
        }
    }

    /// The key a degree note is read in before it is placed: the piece's key.
    pub fn unplaced_key(&self) -> Option<muz_types::KeySignature> {
        self.spine.as_ref().and_then(|s| s.key)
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

    fn resolve_section<'a>(&'a self, name: &str) -> Result<(&'a FormSpine, usize), String> {
        let spine = self
            .spine
            .as_ref()
            .ok_or_else(|| format!("cannot query section `{name}`: no FormSpine is loaded"))?;
        // An exact id (`verse#2`), else the first section of that name (`verse` -> `verse#1`).
        let sections = &spine.sections;
        if let Some(index) = sections.iter().position(|s| s.id == name).or_else(|| {
            sections
                .iter()
                .position(|s| s.id.split('#').next() == Some(name))
        }) {
            return Ok((spine, index));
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
        let bars = sec.bar_count() as u32;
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
            Value::quantity(Self::tempo_start_bpm(&sec.tempo), DimHint::Bpm),
        );
        Value::record(m)
    }

    fn lookup_var(&self, name: &str, locals: &Scope) -> Option<Value> {
        if let Some(v) = locals.get(name) {
            return Some(v.clone());
        }
        if let Some(v) = self
            .modules
            .get(&*self.current_module)
            .and_then(|m| m.get(name))
        {
            return Some(v.clone());
        }
        constant(name)
    }

    /// True when [`Self::lookup_var`] finds `name`.
    fn is_bound(&self, name: &str, locals: &Scope) -> bool {
        locals.contains_key(name)
            || self
                .modules
                .get(&*self.current_module)
                .is_some_and(|m| m.contains_key(name))
            || constant(name).is_some()
    }

    /// The notes of `p` as records. Checks ask for the notes of the same few parts
    /// over and over, so the latest answers are kept while their pattern lives.
    fn note_records(&mut self, p: &Rc<PatternVal>) -> Value {
        let key = self.unplaced_key();
        if let Some(hit) = self
            .note_records_cache
            .iter()
            .find(|hit| hit.key == key && std::ptr::eq(hit.pattern.as_ptr(), Rc::as_ptr(p)))
        {
            return hit.records.clone();
        }
        let records = Value::list(p.notes.iter().map(|n| n.to_record_in_key(key)).collect());
        self.note_records_cache
            .retain(|hit| hit.pattern.strong_count() > 0);
        if self.note_records_cache.len() == NOTE_RECORDS_KEPT {
            self.note_records_cache.pop_front();
        }
        self.note_records_cache.push_back(NoteRecords {
            pattern: Rc::downgrade(p),
            key,
            records: records.clone(),
        });
        records
    }

    /// Names a misspelled identifier could have meant: locals, module bindings
    /// and routing ids.
    fn name_candidates(&self, name: &str, locals: &Scope) -> Vec<String> {
        let module = self.modules.get(&*self.current_module);
        nearest_names(
            name,
            locals
                .visible()
                .into_keys()
                .chain(
                    module
                        .into_iter()
                        .flat_map(|m| m.keys())
                        .map(String::as_str),
                )
                .chain(self.routing_symbols.iter().map(String::as_str))
                .chain(["pi", "tau", "null"]),
        )
    }

    /// Names a misspelled function could have meant: builtins, device
    /// constructors and callable bindings.
    fn function_candidates(&self, name: &str, locals: &Scope) -> Vec<String> {
        let mut pool: Vec<&str> = Vec::new();
        let module = self.modules.get(&*self.current_module);
        let module = module.into_iter().flatten().map(|(k, v)| (k.as_str(), v));
        for (k, v) in locals.visible().into_iter().chain(module) {
            if matches!(v, Value::Closure(_) | Value::PatchRef { .. }) {
                pool.push(k);
            }
        }
        for builtin in signatures::builtin_names() {
            pool.push(builtin);
        }
        for type_id in self.builtins.keys() {
            pool.push(type_id.as_str());
            // Devices are also callable by their short surface name (`reverb`).
            if let Some((_, short)) = type_id.split_once('.')
                && resolve_builtin_type_id(short).is_some()
            {
                pool.push(short);
            }
        }
        nearest_names(name, pool)
    }

    /// `base.field` for every value kind.
    fn eval_field(&mut self, base: &Expr, base_val: Value, field: &str) -> Result<Value, String> {
        match base_val {
            Value::Module(m) => match m.get(field) {
                Some(v) => Ok(v.clone()),
                None => Err(format!("symbol `{field}` not found in module")),
            },
            Value::Record(r) => match r.get(field) {
                Some(v) => Ok(v.clone()),
                None => self.fail(EvalErrorKind::MissingField {
                    field: field.to_owned(),
                    available: r.keys().cloned().collect(),
                }),
            },
            Value::Pattern(p) => match field {
                "span" => Ok(Value::ticks(p.span_ticks)),
                "notes" => Ok(self.note_records(&p)),
                _ => {
                    // A part or track id followed by a kit pad name is a routing
                    // path (`sidechain: drums.kick`), even when a `part drums`
                    // is bound as a pattern in the same scope.
                    let prefix = self.part_pattern_name(&p).map(str::to_owned).or_else(|| {
                        let dotted = expr_dotted_name(base)?;
                        let id = dotted.rsplit('.').next().unwrap_or(&dotted);
                        self.routing_symbols.contains(id).then(|| id.to_owned())
                    });
                    match prefix {
                        Some(prefix) => Ok(Value::Str(format!("{prefix}.{field}"))),
                        None => self.fail(EvalErrorKind::MissingField {
                            field: field.to_owned(),
                            available: vec!["span".to_owned(), "notes".to_owned()],
                        }),
                    }
                }
            },
            Value::Curve(c) => match field {
                "points" => Ok(curve_points_value(&c)),
                _ => self.fail(EvalErrorKind::MissingField {
                    field: field.to_owned(),
                    available: vec!["points".to_owned()],
                }),
            },
            // A track, bus or part id followed by a kit pad name is a routing path.
            Value::Str(prefix) if self.routing_symbols.contains(&prefix) => {
                match self.part_patterns_by_name.get(&prefix) {
                    Some(p) if field == "span" => Ok(Value::ticks(p.span_ticks)),
                    Some(p) if field == "notes" => Ok(Value::list(
                        p.notes
                            .iter()
                            .map(|n| n.to_record_in_key(self.unplaced_key()))
                            .collect(),
                    )),
                    _ => Ok(Value::Str(format!("{prefix}.{field}"))),
                }
            }
            other => self.fail(EvalErrorKind::NoFields {
                field: field.to_owned(),
                found: other.type_name(),
            }),
        }
    }

    /// `base[index]`: an out-of-range position or a missing key is an error;
    /// `get(base, index, default)` is the lenient form.
    fn eval_index(&mut self, b: Value, idx: Value) -> Result<Value, String> {
        // A position is a whole number; `xs[1.6]` is not `xs[2]`.
        let fractional = |b: &Value| EvalErrorKind::NotIndexable {
            found: b.type_name(),
            index: "fractional number",
        };
        fn position(value: f64, len: usize) -> Result<usize, EvalErrorKind> {
            let i = value as i64;
            let resolved = if i < 0 { len as i64 + i } else { i };
            if resolved >= 0 && (resolved as usize) < len {
                Ok(resolved as usize)
            } else {
                Err(EvalErrorKind::IndexOutOfRange { index: i, len })
            }
        }
        match (b, idx) {
            (b, Value::Num { value, .. } | Value::Range { start: value, .. })
                if value.fract() != 0.0 =>
            {
                self.fail(fractional(&b))
            }
            (b, Value::Range { end, .. }) if end.fract() != 0.0 => self.fail(fractional(&b)),
            // `xs[a..b]` takes positions a up to b (exclusive); both bounds
            // must lie within the list, like a single index.
            (Value::List(xs), Value::Range { start, end, .. }) => {
                let len = xs.len();
                let (s, e) = (start as i64, end as i64);
                if s < 0 || s as usize > len {
                    return self.fail(EvalErrorKind::IndexOutOfRange { index: s, len });
                }
                if e < s || e as usize > len {
                    return self.fail(EvalErrorKind::IndexOutOfRange { index: e, len });
                }
                Ok(Value::list(xs[s as usize..e as usize].to_vec()))
            }
            (Value::List(xs), Value::Num { value, .. }) => match position(value, xs.len()) {
                Ok(i) => Ok(xs[i].clone()),
                Err(kind) => self.fail(kind),
            },
            (Value::Record(r), Value::Str(k)) => match r.get(&k) {
                Some(v) => Ok(v.clone()),
                None => self.fail(EvalErrorKind::MissingField {
                    field: k,
                    available: r.keys().cloned().collect(),
                }),
            },
            (Value::Str(s), Value::Num { value, .. }) => {
                let chars: Vec<char> = s.chars().collect();
                match position(value, chars.len()) {
                    Ok(i) => Ok(Value::Str(chars[i].to_string())),
                    Err(kind) => self.fail(kind),
                }
            }
            (b, idx) => self.fail(EvalErrorKind::NotIndexable {
                found: b.type_name(),
                index: idx.type_name(),
            }),
        }
    }

    fn eval_expr_inner(&mut self, expr: &Expr, locals: &Scope) -> Result<Value, String> {
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => Ok(Value::quantity(
                normalize_unit_value(*value, *unit),
                DimHint::from_unit(*unit),
            )),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            ExprKind::StringLit(s) => Ok(Value::Str(s.clone())),
            ExprKind::PitchLit { midi, .. } => Ok(Value::quantity(*midi, DimHint::Pitch)),
            ExprKind::Ident(name) => {
                let routing_text = |v: &Value| matches!(v, Value::Str(s) if s == name);
                if let Some(v) = self.lookup_var(name, locals)
                    && !(self.text_only && routing_text(&v) && self.routing_symbols.contains(name))
                {
                    Ok(v)
                } else if let Some(midi) = parse_scientific_pitch(name) {
                    Ok(Value::quantity(midi, DimHint::Pitch))
                } else if !self.text_only && self.routing_symbols.contains(name) {
                    // A declared track, bus or part id (`sidechain = vocal`,
                    // `-> master`), possibly declared later or in another file.
                    Ok(Value::Str(name.clone()))
                } else {
                    let candidates = self.name_candidates(name, locals);
                    self.fail(EvalErrorKind::UndefinedName {
                        name: name.clone(),
                        candidates,
                    })
                }
            }
            ExprKind::Field { base, field } => {
                // `synth.studio` without its call parentheses is not a value.
                if let Some(root) = expr_root_name(base)
                    && !self.is_bound(root, locals)
                    && let Some(dotted) = expr_dotted_name(expr)
                    && resolve_builtin_type_id(&dotted).is_some()
                    && !self.routing_symbols.contains(root)
                {
                    let candidates = vec![format!("{dotted}()")];
                    return self.fail(EvalErrorKind::UndefinedName {
                        name: dotted,
                        candidates,
                    });
                }
                let base_val = self.eval_expr(base, locals)?;
                self.eval_field(base, base_val, &field.name)
            }
            ExprKind::Index { base, index } => {
                let b = self.eval_expr(base, locals)?;
                let idx = self.eval_expr(index, locals)?;
                self.eval_index(b, idx)
            }
            ExprKind::Unary { op, expr } => {
                let v = self.eval_expr(expr, locals)?;
                match op {
                    UnaryOp::Pos => Ok(v),
                    UnaryOp::Neg => match v {
                        Value::Num { value, dim, .. } => Ok(Value::quantity(-value, dim)),
                        Value::Bool(b) => Ok(Value::num(if b { -1.0 } else { 0.0 })),
                        other => self.fail(EvalErrorKind::OperandType {
                            op: "-",
                            lhs: other.type_name(),
                            rhs: None,
                        }),
                    },
                    UnaryOp::Not => Ok(Value::Bool(!self.condition("!", v)?)),
                }
            }
            ExprKind::Binary { op, lhs, rhs } => {
                // Short-circuit && and ||
                if *op == BinaryOp::And {
                    let lv = self.eval_expr(lhs, locals)?;
                    if !self.condition("&&", lv)? {
                        return Ok(Value::Bool(false));
                    }
                    let rv = self.eval_expr(rhs, locals)?;
                    return Ok(Value::Bool(self.condition("&&", rv)?));
                }
                if *op == BinaryOp::Or {
                    let lv = self.eval_expr(lhs, locals)?;
                    if self.condition("||", lv)? {
                        return Ok(Value::Bool(true));
                    }
                    let rv = self.eval_expr(rhs, locals)?;
                    return Ok(Value::Bool(self.condition("||", rv)?));
                }
                if *op == BinaryOp::SendAt {
                    let lv = self.eval_expr(lhs, locals)?;
                    let rv = self.eval_expr(rhs, locals)?;
                    let target = match &lv {
                        Value::Str(s) => Some(s.clone()),
                        Value::Pattern(p) => self
                            .part_pattern_name(p)
                            .map(str::to_owned)
                            .or_else(|| expr_dotted_name(lhs)),
                        _ => None,
                    };
                    let (Some(target), Value::Num { value, .. }) = (target, &rv) else {
                        return self.fail(EvalErrorKind::OperandType {
                            op: "@",
                            lhs: lv.type_name(),
                            rhs: Some(rv.type_name()),
                        });
                    };
                    return Ok(Value::SendAt {
                        target,
                        gain_db: *value as f32,
                    });
                }
                let lv = self.eval_expr(lhs, locals)?;
                let rv = self.eval_expr(rhs, locals)?;
                self.eval_binary(*op, lv, rv)
            }
            // `< x` / `> x` is a bound, not a value: check-rule lowering reads it
            // from the syntax, and anywhere else it must not collapse to `x`.
            ExprKind::PrefixCmp { .. } => Err(
                "a bare comparator (`< x`, `> x`) is only valid as a check rule argument"
                    .to_owned(),
            ),
            ExprKind::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    if let ExprKind::Spread(inner) = &it.kind {
                        match self.eval_expr(inner, locals)? {
                            Value::List(xs) => out.extend(xs.iter().cloned()),
                            other => {
                                return self.fail(EvalErrorKind::OperandType {
                                    op: "...",
                                    lhs: other.type_name(),
                                    rhs: None,
                                });
                            }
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
                            let val = match &value.kind {
                                ExprKind::Ident(word)
                                    if symbol_word_for(None, Some(key.as_str()), 0, word) =>
                                {
                                    Value::Str(word.clone())
                                }
                                _ => self.eval_expr(value, locals)?,
                            };
                            map.insert(key.clone(), val);
                        }
                        RecordEntry::Spread { expr, .. } => match self.eval_expr(expr, locals)? {
                            Value::Record(src) => {
                                for (k, v) in src.iter() {
                                    map.insert(k.clone(), v.clone());
                                }
                            }
                            other => {
                                return self.fail(EvalErrorKind::OperandType {
                                    op: "...",
                                    lhs: other.type_name(),
                                    rhs: None,
                                });
                            }
                        },
                    }
                }
                Ok(Value::record(map))
            }
            ExprKind::Lambda { params, body } => Ok(Value::closure(
                params.clone(),
                ClosureBody::Expr(body.clone()),
                locals.clone(),
                self.current_module.clone(),
            )),
            ExprKind::Score(sb) => self.eval_score_block(sb, locals),
            ExprKind::Drums(db) => self.eval_drums_block(db, locals).map(Value::pattern),
            ExprKind::Block { stmts, tail } => self.eval_block(stmts, tail.as_deref(), locals),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = self.eval_expr(cond, locals)?;
                if self.condition("if", c)? {
                    self.eval_expr(then_branch, locals)
                } else if let Some(eb) = else_branch {
                    self.eval_expr(eb, locals)
                } else {
                    Ok(Value::Null)
                }
            }
            ExprKind::Call { callee, args } => {
                // Calls written in the entry module are the places a `warn(...)`
                // raised further down is reported at.
                let tracked = self.current_module == self.entry_module;
                if tracked {
                    self.entry_call_sites.push(expr.span);
                }
                let mut result = self.eval_call(callee, args, locals);
                if let Ok(value) = &mut result {
                    value.record_pattern_call(&self.current_module, expr.span);
                }
                if tracked {
                    self.entry_call_sites.pop();
                }
                result
            }
        }
    }

    fn eval_binary(&mut self, op: BinaryOp, lv: Value, rv: Value) -> Result<Value, String> {
        let symbol = match op {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::Range => "..",
            BinaryOp::Arrow => "->",
            _ => "",
        };
        let mismatch = |lv: &Value, rv: &Value| EvalErrorKind::OperandType {
            op: symbol,
            lhs: lv.type_name(),
            rhs: Some(rv.type_name()),
        };
        // Numbers, with `true`/`false` counting as 1 and 0.
        let numbers = |lv: &Value, rv: &Value| -> Option<(f64, DimHint, f64, DimHint)> {
            let dim = |v: &Value| match v {
                Value::Num { dim, .. } => *dim,
                _ => DimHint::None,
            };
            Some((lv.as_f64()?, dim(lv), rv.as_f64()?, dim(rv)))
        };
        // Strings, lists and pattern repetition are dispatched below.
        let result_dim = if matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
        ) && let Some((_, da, _, db)) = numbers(&lv, &rv)
        {
            let Some(dim) = arithmetic_dim(op, da, db) else {
                return self.fail(quantity_error(symbol, da, db));
            };
            dim
        } else {
            DimHint::None
        };
        // Comparing two different dimensions (`1s == 1Hz`, `1kHz > 999s`,
        // `1kHz == 1000`, `[1s] == [1]`) is an error; see `comparable_dim`.
        if matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
        ) && let Some((da, db)) = incomparable_dims(&lv, &rv)
        {
            let function = match op {
                BinaryOp::Eq => "==",
                BinaryOp::NotEq => "!=",
                _ => symbol,
            };
            return self.fail(EvalErrorKind::DimensionMismatch {
                function,
                lhs: da.label(),
                rhs: db.label(),
            });
        }
        match op {
            BinaryOp::Add => match (lv, rv) {
                (Value::Str(a), Value::Str(b)) => Ok(Value::Str(format!("{a}{b}"))),
                (Value::Str(a), n @ Value::Num { .. }) => {
                    Ok(Value::Str(format!("{a}{}", value_text(&n))))
                }
                (Value::List(mut a), Value::List(b)) => {
                    Rc::make_mut(&mut a).extend(b.iter().cloned());
                    Ok(Value::List(a))
                }
                (a, b) => match numbers(&a, &b) {
                    Some((x, _, y, _)) => Ok(Value::quantity(x + y, result_dim)),
                    None => self.fail(mismatch(&a, &b)),
                },
            },
            BinaryOp::Sub => match numbers(&lv, &rv) {
                Some((x, _, y, _)) => Ok(Value::quantity(x - y, result_dim)),
                None => self.fail(mismatch(&lv, &rv)),
            },
            BinaryOp::Mul => match (lv, rv) {
                (Value::Pattern(p), n @ Value::Num { .. }) => {
                    let count =
                        self.modifier_number("*", "count", &n, Arg::Count(0.0, MAX_REPEAT))?;
                    self.rhythm_result(repeat_pattern(&p, count as usize, None))
                        .map(Value::pattern)
                }
                (a, b) => match numbers(&a, &b) {
                    Some((x, _, y, _)) => Ok(Value::quantity(x * y, result_dim)),
                    None => self.fail(mismatch(&a, &b)),
                },
            },
            BinaryOp::Div => match numbers(&lv, &rv) {
                Some((_, _, y, _)) if y.abs() <= 1e-15 => {
                    self.fail(EvalErrorKind::DivisionByZero { op: "division" })
                }
                Some((x, _, y, _)) => Ok(Value::quantity(x / y, result_dim)),
                None => self.fail(mismatch(&lv, &rv)),
            },
            BinaryOp::Mod => match numbers(&lv, &rv) {
                Some((_, _, y, _)) if y.abs() <= 1e-15 => {
                    self.fail(EvalErrorKind::DivisionByZero { op: "modulo" })
                }
                Some((x, _, y, _)) => Ok(Value::quantity(x.rem_euclid(y), result_dim)),
                None => self.fail(mismatch(&lv, &rv)),
            },
            BinaryOp::Eq => Ok(Value::Bool(lv.eq_val(&rv))),
            BinaryOp::NotEq => Ok(Value::Bool(!lv.eq_val(&rv))),
            BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                let ordering = match (&lv, &rv) {
                    (Value::Str(a), Value::Str(b)) => Some(a.cmp(b)),
                    _ => numbers(&lv, &rv).and_then(|(x, _, y, _)| x.partial_cmp(&y)),
                };
                let Some(ordering) = ordering else {
                    return self.fail(mismatch(&lv, &rv));
                };
                Ok(Value::Bool(match op {
                    BinaryOp::Lt => ordering.is_lt(),
                    BinaryOp::LtEq => ordering.is_le(),
                    BinaryOp::Gt => ordering.is_gt(),
                    _ => ordering.is_ge(),
                }))
            }
            BinaryOp::Range | BinaryOp::Arrow => match numbers(&lv, &rv) {
                Some((start, da, end, db)) => match comparable_dim(da, db) {
                    Some(dim) => Ok(Value::Range { start, end, dim }),
                    None => self.fail(quantity_error(symbol, da, db)),
                },
                None => self.fail(mismatch(&lv, &rv)),
            },
            BinaryOp::And | BinaryOp::Or | BinaryOp::SendAt => unreachable!(),
        }
    }

    /// Evaluates a top-level `let` and checks its value against its type
    /// annotation.
    pub fn eval_let(&mut self, ld: &LetDecl) -> Result<Value, String> {
        let value = self.eval_expr(&ld.value, &Scope::new())?;
        self.check_let_annotation(ld, &value)?;
        Ok(value)
    }

    /// `eval_let` with `module_key` as the current module.
    pub fn eval_let_in_module(&mut self, module_key: &str, ld: &LetDecl) -> Result<Value, String> {
        let prev = std::mem::replace(&mut self.current_module, module_key.into());
        let res = self.eval_let(ld);
        self.current_module = prev;
        res
    }

    /// An error when `value` does not match the annotation of `ld`, pointing
    /// at the bound expression.
    fn check_let_annotation(&mut self, ld: &LetDecl, value: &Value) -> Result<(), String> {
        match annotation_mismatch(&ld.name.name, ld.ty.as_ref(), value) {
            None => Ok(()),
            Some(kind) => {
                let message = self.fail::<()>(kind).unwrap_err();
                self.locate_error(&message, ld.value.span);
                Err(message)
            }
        }
    }

    /// Checks a device against the role its position needs: an instrument
    /// for a track, an effect in an insert chain. External plugins declare no
    /// role and pass.
    pub fn check_device_role(
        &mut self,
        device: &DeviceVal,
        role: DeviceRole,
    ) -> Result<(), String> {
        match device_role_mismatch(&device.spec, role) {
            None => Ok(()),
            Some(kind) => self.fail(kind),
        }
    }

    fn eval_block(
        &mut self,
        stmts: &[Stmt],
        tail: Option<&Expr>,
        outer: &Scope,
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
                    self.check_let_annotation(ld, &v)?;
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

    /// Evaluates call arguments. `callee` is the written function name, which
    /// decides where bare symbol words (`up`, `PolyLegato`, `smooth`) are read.
    fn eval_args(
        &mut self,
        callee: Option<&str>,
        args: &[CallArg],
        locals: &Scope,
    ) -> Result<(Vec<Value>, BTreeMap<String, Value>), String> {
        let mut pos = Vec::with_capacity(args.len());
        let mut named = BTreeMap::new();
        let mut spans = CallArgSpans::default();
        spans.pos.reserve(args.len());
        for a in args {
            if let Some(n) = &a.name {
                spans.named.insert(n.name.clone(), (a.span, a.value.span));
            } else {
                spans.pos.push(a.value.span);
            }
            let arg_name = a.name.as_ref().map(|n| n.name.as_str());
            let v = match &a.value.kind {
                ExprKind::Ident(word) if symbol_word_for(callee, arg_name, pos.len(), word) => {
                    Value::Str(word.clone())
                }
                _ => self.eval_expr(&a.value, locals)?,
            };
            if let Some(n) = &a.name {
                if named.insert(n.name.clone(), v).is_some() {
                    // Located at the repeated argument, not the whole call.
                    let r = self.fail(EvalErrorKind::DuplicateArgument {
                        callee: callee.unwrap_or("function").to_owned(),
                        name: n.name.clone(),
                    });
                    return self.at_arg(r, Some(a.span));
                }
            } else {
                pos.push(v);
            }
        }
        self.last_call_args = Some(spans);
        Ok((pos, named))
    }

    fn eval_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        locals: &Scope,
    ) -> Result<Value, String> {
        let builtin_modifier_first = std::mem::take(&mut self.builtin_modifier_first);
        // 1. Check dotted builtin/device constructor names (`sampler.sfz`, `sampler.zones`, `fx.limiter`, `amp.crunch`, etc.)
        if let Some(dotted) = expr_dotted_name(callee) {
            let callee_name = Some(dotted.as_str());
            // Check if base is an imported module (`alias.func(...)`)
            if let ExprKind::Field { base, field } = &callee.kind {
                if let ExprKind::Ident(root) = &base.kind
                    && let Some(Value::Module(m)) = self.lookup_var(root, locals)
                {
                    let target = m.get(&field.name).cloned().ok_or_else(|| {
                        format!("symbol `{}` not found in module `{root}`", field.name)
                    })?;
                    let (pos, named) = self.eval_args(callee_name, args, locals)?;
                    return self.invoke_named(&dotted, target, pos, named);
                }
                // Check if this is a method call on an evaluated receiver (`pat.transpose(...)`, `xs.map(...)`, `c.value(...)`)
                let is_device_constructor = resolve_builtin_type_id(&dotted).is_some()
                    || signatures::DEVICE_CONSTRUCTORS.contains(&dotted.as_str());
                if !is_device_constructor {
                    // `fx.revreb(...)`: a misspelled device, unless `fx` is a value.
                    if let Some((root, rest)) = dotted.split_once('.')
                        && matches!(
                            root,
                            "fx" | "synth" | "sampler" | "vocal" | "amp" | "bus" | "filter"
                        )
                        && !rest.contains('.')
                        && self.lookup_var(root, locals).is_none()
                        && !self.routing_symbols.contains(root)
                    {
                        let candidates = self.device_candidates(&dotted);
                        return self.fail(EvalErrorKind::UnknownDevice {
                            type_id: dotted,
                            candidates,
                        });
                    }
                    // Evaluate base and check if it's a method receiver or callable field
                    let base_val = self.eval_expr(base, locals)?;
                    match &base_val {
                        Value::Record(r) => {
                            let (pos, named) = self.eval_args(callee_name, args, locals)?;
                            if let Some(f @ (Value::Closure(_) | Value::PatchRef { .. })) =
                                r.get(&field.name)
                            {
                                return self.invoke_named(&dotted, f.clone(), pos, named);
                            }
                            return self.eval_method(base_val, &field.name, pos, named);
                        }
                        Value::Module(m) => {
                            let target = m.get(&field.name).cloned().ok_or_else(|| {
                                format!("symbol `{}` not found in module", field.name)
                            })?;
                            let (pos, named) = self.eval_args(callee_name, args, locals)?;
                            return self.invoke_named(&dotted, target, pos, named);
                        }
                        _ => {
                            let (pos, named) = self.eval_method_args(
                                &base_val,
                                &field.name,
                                callee_name,
                                args,
                                locals,
                            )?;
                            return self.eval_method(base_val, &field.name, pos, named);
                        }
                    }
                }
            }

            // Check user-defined binding / patch in scope first, except for a
            // modifier written in a `with` clause.
            if builtin_modifier_first && MODIFIER_NAMES.contains(&dotted.as_str()) {
                let (pos, named) = self.eval_args(callee_name, args, locals)?;
                return self.eval_builtin(&dotted, pos, named);
            }
            if !dotted.contains('.') {
                if let Some(val) = self.lookup_var(&dotted, locals) {
                    match val {
                        Value::Closure(_) | Value::PatchRef { .. } => {
                            let (pos, named) = self.eval_args(callee_name, args, locals)?;
                            return self.invoke_named(&dotted, val, pos, named);
                        }
                        // A part, track or bus may share its name with a builtin
                        // (`part pad`, `fx pad`): only reject values that leave no
                        // builtin to call.
                        other if !self.is_builtin_function(&dotted) => {
                            return self.fail(EvalErrorKind::NotCallable {
                                name: dotted,
                                found: other.type_name(),
                            });
                        }
                        _ => {}
                    }
                }
                if !self.is_builtin_function(&dotted) {
                    let candidates = self.function_candidates(&dotted, locals);
                    return self.fail(EvalErrorKind::UnknownFunction {
                        name: dotted,
                        candidates,
                    });
                }
            }

            let (pos, named) = self.eval_args(callee_name, args, locals)?;
            return self.eval_builtin(&dotted, pos, named);
        }

        // General expression callee (e.g. `(fn(x) => x + 1)(5)` or `arr[0](x)` or `pat.gate(0.8).transpose(2)`)
        if let ExprKind::Field { base, field } = &callee.kind {
            let base_val = self.eval_expr(base, locals)?;
            let (pos, named) = self.eval_method_args(
                &base_val,
                &field.name,
                Some(field.name.as_str()),
                args,
                locals,
            )?;
            match &base_val {
                Value::Module(m) => {
                    let target = m
                        .get(&field.name)
                        .cloned()
                        .ok_or_else(|| format!("symbol `{}` not found in module", field.name))?;
                    return self.invoke_named(&field.name, target, pos, named);
                }
                Value::Record(r) => {
                    if let Some(f @ (Value::Closure(_) | Value::PatchRef { .. })) =
                        r.get(&field.name)
                    {
                        return self.invoke_named(&field.name, f.clone(), pos, named);
                    }
                }
                _ => {}
            }
            return self.eval_method(base_val, &field.name, pos, named);
        }

        let target = self.eval_expr(callee, locals)?;
        let (pos, named) = self.eval_args(None, args, locals)?;
        self.invoke_named("function", target, pos, named)
    }

    fn device_candidates(&self, name: &str) -> Vec<String> {
        nearest_names(name, self.builtins.keys().map(String::as_str))
    }

    /// Checks a builtin call against its signature row. A string naming a
    /// lowered part stands for that part's pattern where a pattern is expected.
    fn check_signature(
        &mut self,
        sig: &'static Sig,
        callee: &str,
        pos: &mut [Value],
        named: &mut BTreeMap<String, Value>,
    ) -> Result<(), String> {
        let has_text = pos
            .iter()
            .chain(named.values())
            .any(|v| matches!(v, Value::Str(_)));
        let pattern_params = if has_text {
            signatures::params_of_kind(sig, "pattern")
        } else {
            Vec::new()
        };
        for (i, names) in pattern_params {
            let slots = pos.get_mut(i).into_iter().chain(
                named
                    .iter_mut()
                    .filter(|(k, _)| names.contains(&k.as_str()))
                    .map(|(_, v)| v),
            );
            for slot in slots {
                if let Value::Str(name) = slot
                    && let Some(p) = self.part_patterns_by_name.get(name.as_str())
                {
                    *slot = Value::Pattern(p.clone());
                }
            }
        }
        match signatures::check_call(sig, callee, pos, named) {
            Ok(()) => Ok(()),
            Err(kind) => self.fail(kind),
        }
    }

    fn is_builtin_function(&self, name: &str) -> bool {
        is_builtin_function(name)
    }

    /// Calls `func` the way builtins call their callbacks: `map` passes
    /// `(item, index)` to functions that may only take `item`, so arguments
    /// past the function's parameters are dropped.
    fn invoke_callback(&mut self, func: Value, mut pos: Vec<Value>) -> Result<Value, String> {
        if let Value::Closure(cl) = &func {
            pos.truncate(cl.params.len());
        }
        self.last_call_args = None;
        self.invoke_named("function", func, pos, BTreeMap::new())
    }

    fn invoke_named(
        &mut self,
        callee_name: &str,
        callee: Value,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        match callee {
            Value::Closure(cl) => {
                if self.call_depth >= self.call_limit {
                    return self.fail(EvalErrorKind::RecursionLimit {
                        function: callee_name.to_owned(),
                        limit: self.call_limit,
                    });
                }
                if pos.len() > cl.params.len() {
                    return self.fail(EvalErrorKind::TooManyArguments {
                        callee: callee_name.to_owned(),
                        max: cl.params.len(),
                        found: pos.len(),
                    });
                }
                for name in named.keys() {
                    match cl.params.iter().position(|p| p.name.name == *name) {
                        Some(idx) if idx < pos.len() => {
                            return self.fail(EvalErrorKind::DuplicateArgument {
                                callee: callee_name.to_owned(),
                                name: name.clone(),
                            });
                        }
                        Some(_) => {}
                        None => {
                            return self.fail(EvalErrorKind::UnknownArgument {
                                callee: callee_name.to_owned(),
                                name: name.clone(),
                                accepted: cl.params.iter().map(|p| p.name.name.clone()).collect(),
                            });
                        }
                    }
                }
                let entered_at_top = self.depth == 0;
                if entered_at_top {
                    self.pending_error = None;
                    self.entry_module = self.current_module.clone();
                    self.entry_call_sites.clear();
                }
                self.depth += 1;
                self.call_depth += 1;
                let prev_mod = std::mem::replace(&mut self.current_module, cl.module_key.clone());
                let res = self.invoke_closure_body(callee_name, &cl, &pos, &named);
                self.current_module = prev_mod;
                self.call_depth -= 1;
                self.depth -= 1;
                res
            }
            Value::PatchRef {
                name,
                compiled,
                source,
            } => {
                let spans = self
                    .last_call_args
                    .take()
                    .filter(|s| s.matches(pos.len(), &named));
                let spec = &compiled.device_spec;
                if pos.len() > spec.params.len() {
                    let at = spans.as_ref().map(|s| s.pos[spec.params.len()]);
                    let r = self.fail(EvalErrorKind::TooManyArguments {
                        callee: name,
                        max: spec.params.len(),
                        found: pos.len(),
                    });
                    return self.at_arg(r, at);
                }
                let mut param_values: Vec<(ParamIdx, f32)> = spec
                    .params
                    .iter()
                    .map(|p| (p.index, p.default_value))
                    .collect();
                let mut vm = None;
                let mut given: BTreeSet<ParamIdx> = BTreeSet::new();
                // Call-site values by parameter id, for the instance compile.
                let mut instance: Vec<(String, Value, Option<ByteSpan>)> = Vec::new();
                for (idx, v) in pos.iter().enumerate() {
                    let ps = &spec.params[idx];
                    given.insert(ps.index);
                    let at = spans.as_ref().map(|s| s.pos[idx]);
                    let r = self.device_param(spec, ps, &ps.id, v);
                    if let Some(f) = self.at_arg(r, at)? {
                        set_param(&mut param_values, ps.index, f);
                        instance.push((ps.id.clone(), v.clone(), at));
                    }
                }
                for (k, v) in &named {
                    let (arg_at, value_at) = match spans.as_ref().and_then(|s| s.named.get(k)) {
                        Some(&(a, v)) => (Some(a), Some(v)),
                        None => (None, None),
                    };
                    if k == "voice_mode" {
                        vm = parse_voice_mode(v);
                        if vm.is_none() {
                            let r = self.fail(EvalErrorKind::ArgumentType {
                                callee: name,
                                name: k.clone(),
                                expected: "`Poly`, `Mono`, `MonoLegato` or `PolyLegato`",
                                found: v.type_name(),
                            });
                            return self.at_arg(r, value_at);
                        }
                        continue;
                    }
                    let Some(pidx) = resolve_param_idx(spec, k) else {
                        let r = self.fail(EvalErrorKind::UnknownArgument {
                            callee: name,
                            name: k.clone(),
                            accepted: spec.params.iter().map(|p| p.id.clone()).collect(),
                        });
                        return self.at_arg(r, arg_at);
                    };
                    if !given.insert(pidx) {
                        let r = self.fail(EvalErrorKind::DuplicateArgument {
                            callee: name,
                            name: k.clone(),
                        });
                        return self.at_arg(r, arg_at);
                    }
                    let ps = spec
                        .params
                        .iter()
                        .find(|p| p.index == pidx)
                        .expect("resolved parameter exists");
                    let r = self.device_param(spec, ps, k, v);
                    if let Some(f) = self.at_arg(r, value_at)? {
                        set_param(&mut param_values, pidx, f);
                        instance.push((ps.id.clone(), v.clone(), value_at));
                    }
                }
                // Each call compiles its own instance, so values read in compile-time
                // operator slots and computed tables are this call's.
                let compiled = match &source {
                    Some(src) => Rc::new(self.compile_patch_call(src, &instance)?),
                    None => compiled,
                };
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
            other => self.fail(EvalErrorKind::NotCallable {
                name: callee_name.to_owned(),
                found: other.type_name(),
            }),
        }
    }

    fn invoke_closure_body(
        &mut self,
        callee_name: &str,
        cl: &ClosureVal,
        pos: &[Value],
        named: &BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let mut call_locals = cl.captured.clone();
        for (idx, p) in cl.params.iter().enumerate() {
            let val = if let Some(v) = named.get(&p.name.name) {
                v.clone()
            } else if let Some(v) = pos.get(idx) {
                v.clone()
            } else if let Some(def) = &p.default {
                self.eval_expr(def, &call_locals)?
            } else {
                return self.fail(EvalErrorKind::MissingArgument {
                    callee: callee_name.to_owned(),
                    name: p.name.name.clone(),
                });
            };
            if let Some(kind) = annotation_mismatch(&p.name.name, p.ty.as_ref(), &val) {
                return self.fail(kind);
            }
            call_locals.insert(p.name.name.clone(), val);
        }
        let result = match &cl.body {
            ClosureBody::Expr(e) => self.eval_expr(e, &call_locals),
            ClosureBody::Block { stmts, tail } => {
                self.eval_block(stmts, tail.as_deref(), &call_locals)
            }
        }?;
        if cl.return_ty.is_some() {
            let returned = format!("{callee_name}(...)");
            if let Some(kind) = annotation_mismatch(&returned, cl.return_ty.as_ref(), &result) {
                return self.fail(kind);
            }
        }
        Ok(result)
    }

    fn eval_method(
        &mut self,
        receiver: Value,
        method: &str,
        pos: Vec<Value>,
        mut named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        let mut pos = pos;
        let table = match &receiver {
            Value::Pattern(_) => Some((signatures::PATTERN_METHODS, "pattern")),
            Value::Curve(_) => Some((signatures::CURVE_METHODS, "curve")),
            Value::Str(_) => Some((signatures::STRING_METHODS, "string")),
            Value::Device(_) => Some((signatures::DEVICE_METHODS, "device")),
            // List and record methods are the builtins of the same name.
            Value::List(_) | Value::Record(_) => {
                if signatures::builtin(method).is_none() {
                    let candidates =
                        nearest_names(method, signatures::BUILTINS.iter().map(|s| s.name));
                    return self.fail(EvalErrorKind::UnknownMethod {
                        receiver: receiver.type_name(),
                        name: method.to_owned(),
                        candidates,
                    });
                }
                None
            }
            other => {
                return self.fail(EvalErrorKind::UnknownMethod {
                    receiver: other.type_name(),
                    name: method.to_owned(),
                    candidates: Vec::new(),
                });
            }
        };
        if let Some((table, receiver_name)) = table {
            let Some(sig) = signatures::method(table, method) else {
                let candidates = nearest_names(method, table.iter().map(|s| s.name));
                return self.fail(EvalErrorKind::UnknownMethod {
                    receiver: receiver_name,
                    name: method.to_owned(),
                    candidates,
                });
            };
            let callee = format!("{receiver_name}.{method}");
            self.check_signature(sig, &callee, &mut pos, &mut named)?;
        }
        let callee = format!("pattern.{method}");
        match receiver {
            Value::Pattern(mut p_rc) => match method {
                "gate" => {
                    let ratio = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["ratio"],
                        Arg::Ratio(0.01, 2.0),
                        0.92,
                    )? as f32;
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.gate = ratio;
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
                "meta" => {
                    let parsed = if let Some(Value::Record(mm)) = pos.first() {
                        match parse_meta_record(mm, &callee) {
                            Ok(m) => m,
                            Err(kind) => return self.fail(kind),
                        }
                    } else if !named.is_empty() {
                        match parse_meta_record(&named, &callee) {
                            Ok(m) => m,
                            Err(kind) => return self.fail(kind),
                        }
                    } else {
                        BTreeMap::new()
                    };
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        for (k, v) in &parsed {
                            n.meta.insert(k.clone(), v.clone());
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "tag" => {
                    let p = Rc::make_mut(&mut p_rc);
                    if let Some(t) = pos.first().and_then(Value::as_str)
                        && !t.is_empty()
                    {
                        for n in &mut p.notes {
                            n.tags.retain(|x| x != t);
                            n.tags.push(t.to_owned());
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "transpose" => {
                    let st = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["semitones"],
                        Arg::Semitones,
                        0.0,
                    )?;
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.transpose(st);
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "repeat" => {
                    let count = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["n"],
                        Arg::Count(0.0, MAX_REPEAT),
                        1.0,
                    )? as usize;
                    let span = if let Some(value) = named.get("span") {
                        let beats = self.modifier_number(&callee, "span", value, Arg::Beats)?;
                        Some((beats * CANONICAL_PPQ as f64).round() as i64)
                    } else {
                        None
                    };
                    self.rhythm_result(repeat_pattern(&p_rc, count, span))
                        .map(Value::pattern)
                }
                "slice" => {
                    let beats = |ticks: i64| ticks as f64 / CANONICAL_PPQ as f64;
                    let start = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["start"],
                        Arg::Beats,
                        0.0,
                    )?;
                    let end = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(1),
                        &["end"],
                        Arg::Beats,
                        beats(p_rc.span_ticks),
                    )?;
                    // A reversed slice is empty by mistake, not by intent.
                    if end < start {
                        return self.fail(EvalErrorKind::ArgumentRange {
                            callee,
                            name: "end".to_owned(),
                            value: end,
                            min: start,
                            max: f64::INFINITY,
                            unit: crate::perf_meta::ArgUnit::Plain,
                        });
                    }
                    let (start, end) = (
                        (start * CANONICAL_PPQ as f64).round() as i64,
                        (end * CANONICAL_PPQ as f64).round() as i64,
                    );
                    let len = end - start;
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
                    let mut out = PatternVal {
                        notes,
                        span_ticks: len,
                        gestures,
                        modifiers: p_rc.modifiers.clone(),
                        scopes: p_rc.scopes.clone(),
                        notation: Default::default(),
                    };
                    // The whole of a score is still in its bars.
                    if start == 0 && p_rc.notation.intact(&out).is_some() {
                        out.notation = p_rc.notation.clone();
                    }
                    Ok(Value::pattern(out))
                }
                "lane" => self.lane_method(p_rc, &pos, &named),
                "shift" | "at" => {
                    let delta = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["offset"],
                        Arg::Beats,
                        0.0,
                    )?;
                    let delta = (delta * CANONICAL_PPQ as f64).round() as i64;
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
                "scale_vel" | "vel_scale" => {
                    let f = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["factor"],
                        Arg::Ratio(0.0, 100.0),
                        1.0,
                    )? as f32;
                    let clamp_opt = match named.get("clamp") {
                        None | Some(Value::Null) => true,
                        Some(Value::Bool(b)) => *b,
                        Some(other) => {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee,
                                name: "clamp".to_owned(),
                                expected: "a bool",
                                found: other.type_name(),
                            });
                        }
                    };
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        let scaled = f64::from(n.velocity) * f64::from(f);
                        if clamp_opt {
                            n.velocity = (scaled as f32).clamp(0.0, 1.0);
                        } else if !(0.0..=1.0).contains(&scaled) {
                            return self.fail(EvalErrorKind::ArgumentRange {
                                callee,
                                name: "velocity".to_owned(),
                                value: scaled,
                                min: 0.0,
                                max: 1.0,
                                unit: crate::perf_meta::ArgUnit::Plain,
                            });
                        } else {
                            n.velocity = scaled as f32;
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "vel" | "velocity" => {
                    let clamp_opt = match named.get("clamp") {
                        None | Some(Value::Null) => false,
                        Some(Value::Bool(b)) => *b,
                        Some(other) => {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee,
                                name: "clamp".to_owned(),
                                expected: "a bool",
                                found: other.type_name(),
                            });
                        }
                    };
                    let range = if clamp_opt {
                        Arg::Ratio(f64::MIN, f64::MAX)
                    } else {
                        Arg::Ratio(0.0, 1.0)
                    };
                    let v = self.modifier_value(
                        &callee,
                        &pos,
                        &named,
                        Some(0),
                        &["velocity"],
                        range,
                        0.8,
                    )?;
                    let v = if clamp_opt {
                        v.clamp(0.0, 1.0) as f32
                    } else {
                        v as f32
                    };
                    let p = Rc::make_mut(&mut p_rc);
                    for n in &mut p.notes {
                        n.velocity = v;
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
                        let res = self.invoke_callback(
                            func.clone(),
                            vec![n.to_record_in_key(self.unplaced_key())],
                        )?;
                        match res {
                            Value::Record(rec) => {
                                match PatternNote::from_record(
                                    &rec,
                                    Some(n),
                                    "pattern.map_notes",
                                    self.unplaced_key(),
                                ) {
                                    Ok(note) => mapped.push(note),
                                    Err(kind) => return self.fail(kind),
                                }
                            }
                            Value::Null => {}
                            other => {
                                return self.fail(EvalErrorKind::ArgumentType {
                                    callee: "pattern.map_notes".to_owned(),
                                    name: "function result".to_owned(),
                                    expected: "a note record or `null`",
                                    found: other.type_name(),
                                });
                            }
                        }
                    }
                    let p = Rc::make_mut(&mut p_rc);
                    p.notes = mapped;
                    p.span_ticks = orig_span;
                    p.recompute_span();
                    Ok(Value::Pattern(p_rc))
                }
                "flat_map_notes" => {
                    let func = pos.into_iter().next().ok_or_else(|| {
                        "`flat_map_notes` requires a function argument".to_owned()
                    })?;
                    let orig_span = p_rc.span_ticks;
                    let mut out: Vec<modifiers::NotesPart> = Vec::new();
                    for n in &p_rc.notes {
                        let res = self.invoke_callback(
                            func.clone(),
                            vec![n.to_record_in_key(self.unplaced_key())],
                        )?;
                        match res {
                            Value::List(items) => {
                                for it in items.iter() {
                                    match it {
                                        Value::Record(rec) => {
                                            match PatternNote::from_record(
                                                rec,
                                                Some(n),
                                                "pattern.flat_map_notes",
                                                self.unplaced_key(),
                                            ) {
                                                Ok(note) => {
                                                    out.push(modifiers::NotesPart::Own(note))
                                                }
                                                Err(kind) => return self.fail(kind),
                                            }
                                        }
                                        other => {
                                            return self.fail(EvalErrorKind::ArgumentType {
                                                callee: "pattern.flat_map_notes".to_owned(),
                                                name: "function result".to_owned(),
                                                expected: "a list of note records",
                                                found: other.type_name(),
                                            });
                                        }
                                    }
                                }
                            }
                            // The pattern's own modifiers stay with its notes, inside
                            // whatever reached the note it replaces.
                            Value::Pattern(sub) => out.push(modifiers::NotesPart::Nested {
                                pattern: sub,
                                within: n.scope,
                            }),
                            Value::Record(rec) => match PatternNote::from_record(
                                &rec,
                                Some(n),
                                "pattern.flat_map_notes",
                                self.unplaced_key(),
                            ) {
                                Ok(note) => out.push(modifiers::NotesPart::Own(note)),
                                Err(kind) => return self.fail(kind),
                            },
                            Value::Null => {}
                            other => {
                                return self.fail(EvalErrorKind::ArgumentType {
                                    callee: "pattern.flat_map_notes".to_owned(),
                                    name: "function result".to_owned(),
                                    expected: "note records, a pattern or `null`",
                                    found: other.type_name(),
                                });
                            }
                        }
                    }
                    let p = Rc::make_mut(&mut p_rc);
                    p.set_notes_nested(out);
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
                        let kept = self.invoke_callback(
                            func.clone(),
                            vec![n.to_record_in_key(self.unplaced_key())],
                        )?;
                        let keep = self.condition("pattern.filter_notes", kept)?;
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
                        match apply_modifier_to_pattern(p, v) {
                            Ok(()) => {}
                            Err(ModifierError::NotAModifier { found }) => {
                                return self.fail(EvalErrorKind::ArgumentType {
                                    callee: "pattern.with".to_owned(),
                                    name: "modifier".to_owned(),
                                    expected: "a modifier",
                                    found,
                                });
                            }
                            Err(other) => return Err(other.to_string()),
                        }
                    }
                    Ok(Value::Pattern(p_rc))
                }
                "span" => Ok(Value::ticks(p_rc.span_ticks)),
                "notes" => Ok(self.note_records(&p_rc)),
                "in_range" | "fold_octaves" => {
                    let Some(low) = pos
                        .first()
                        .or_else(|| named.get("low"))
                        .and_then(Value::as_pitch_midi)
                    else {
                        return self.fail(EvalErrorKind::MissingArgument {
                            callee: format!("pattern.{method}"),
                            name: "low".to_owned(),
                        });
                    };
                    let Some(high) = pos
                        .get(1)
                        .or_else(|| named.get("high"))
                        .and_then(Value::as_pitch_midi)
                    else {
                        return self.fail(EvalErrorKind::MissingArgument {
                            callee: format!("pattern.{method}"),
                            name: "high".to_owned(),
                        });
                    };
                    let (low, high) = if low <= high {
                        (low, high)
                    } else {
                        (high, low)
                    };
                    let spec = crate::score_lower::DegreeVoicing::Window { low, high };
                    let mut p = (*p_rc).clone();
                    for n in &mut p.notes {
                        match &mut n.pitch {
                            PitchSpec::Degree { voicing, .. } => *voicing = Some(spec),
                            PitchSpec::Midi(m) => {
                                *m = crate::score_lower::fold_to_window(*m, low, high);
                            }
                            PitchSpec::ChordDegree { .. } => {}
                        }
                    }
                    Ok(Value::pattern(p))
                }
                "closest_voicing" | "voice_lead" => {
                    let center = pos
                        .first()
                        .or_else(|| named.get("center"))
                        .and_then(Value::as_pitch_midi)
                        .unwrap_or(60.0);
                    let low = pos
                        .get(1)
                        .or_else(|| named.get("low"))
                        .and_then(Value::as_pitch_midi);
                    let high = pos
                        .get(2)
                        .or_else(|| named.get("high"))
                        .and_then(Value::as_pitch_midi);
                    let spec = crate::score_lower::DegreeVoicing::Closest { center, low, high };
                    let mut p = (*p_rc).clone();
                    let mut prev_center = center;
                    let mut cur_onset: Option<i64> = None;
                    let mut cur_sum = 0.0_f64;
                    let mut cur_count = 0usize;
                    let mut order: Vec<usize> = (0..p.notes.len()).collect();
                    order.sort_by_key(|&i| (p.notes[i].at_ticks, i));
                    for idx in order {
                        let at = p.notes[idx].at_ticks;
                        if cur_onset != Some(at) {
                            if cur_count > 0 {
                                prev_center = cur_sum / cur_count as f64;
                                cur_sum = 0.0;
                                cur_count = 0;
                            }
                            cur_onset = Some(at);
                        }
                        match &mut p.notes[idx].pitch {
                            PitchSpec::Degree { voicing, .. } => *voicing = Some(spec),
                            PitchSpec::Midi(m) => {
                                let folded =
                                    crate::score_lower::fold_closest(*m, prev_center, low, high);
                                *m = folded;
                                cur_sum += folded;
                                cur_count += 1;
                            }
                            PitchSpec::ChordDegree { .. } => {}
                        }
                    }
                    Ok(Value::pattern(p))
                }
                other => Err(format!("pattern method `{other}` is not implemented")),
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
                    let mut dims = Vec::with_capacity(c.points.len());
                    for &(x, y) in &c.points {
                        let args = vec![Value::quantity(y, c.y_dim), Value::quantity(x, c.x_dim)];
                        let mapped = self.invoke_callback(f.clone(), args)?;
                        let Value::Num { value: ny, dim, .. } = mapped else {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee: "curve.map".to_owned(),
                                name: "function result".to_owned(),
                                expected: "a number",
                                found: mapped.type_name(),
                            });
                        };
                        pts.push((x, ny));
                        dims.push(dim);
                    }
                    let y_dim = match uniform_dim(dims) {
                        Ok(d) => d,
                        Err((lhs, rhs)) => {
                            return self.fail(EvalErrorKind::DimensionMismatch {
                                function: "curve.map",
                                lhs: lhs.label(),
                                rhs: rhs.label(),
                            });
                        }
                    };
                    Ok(Value::curve(CurveVal {
                        points: pts,
                        interp: c.interp,
                        x_dim: c.x_dim,
                        y_dim,
                    }))
                }
                other => Err(format!("curve method `{other}` is not implemented")),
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
                other => Err(format!("string method `{other}` is not implemented")),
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
                            &mut d.spec,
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
                other => Err(format!("device method `{other}` is not implemented")),
            },
            other => Err(format!("a {} value has no methods", other.type_name())),
        }
    }

    fn eval_builtin(
        &mut self,
        name: &str,
        mut pos: Vec<Value>,
        mut named: BTreeMap<String, Value>,
    ) -> Result<Value, String> {
        // Pattern methods written as functions: `transpose(pattern, 12)`.
        if signatures::PATTERN_FUNCTION_FORMS.contains(&name) {
            if let Some(Value::Str(part)) = pos.first()
                && let Some(p) = self.part_patterns_by_name.get(part.as_str())
            {
                pos[0] = Value::Pattern(p.clone());
            }
            if matches!(pos.first(), Some(Value::Pattern(_))) {
                let pattern = pos.remove(0);
                return self.eval_method(pattern, name, pos, named);
            }
            if signatures::builtin(name).is_none() {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: name.to_owned(),
                    name: "pattern".to_owned(),
                    expected: "a pattern",
                    found: pos.first().map_or("nothing", Value::type_name),
                });
            }
        }
        if let Some(sig) = signatures::builtin(name) {
            self.check_signature(sig, name, &mut pos, &mut named)?;
        }
        let wrong_type = |callee: &str, arg: &str, expected: &'static str, found: &Value| {
            EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: arg.to_owned(),
                expected,
                found: found.type_name(),
            }
        };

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
                // Bounds and step are whole plain numbers: `range(0, 1, 0.25)`
                // used to round its step to 0, `range(0beats, 2beats)` to count
                // ticks.
                let whole = Arg::Count(-1e9, 1e9);
                let (start, end, step) = match (pos.len(), pos.first()) {
                    (1, Some(Value::Range { start, end, dim })) => {
                        let (start, end) =
                            (Value::quantity(*start, *dim), Value::quantity(*end, *dim));
                        (
                            self.modifier_number(name, "start", &start, whole)?,
                            self.modifier_number(name, "end", &end, whole)?,
                            1.0,
                        )
                    }
                    (1, Some(end)) => (0.0, self.modifier_number(name, "end", end, whole)?, 1.0),
                    _ => (
                        self.modifier_number(name, "start", &pos[0], whole)?,
                        self.modifier_number(name, "end", &pos[1], whole)?,
                        match pos.get(2) {
                            Some(step) => self.modifier_number(name, "step", step, whole)?,
                            None => 1.0,
                        },
                    ),
                };
                let (start, end, step) = (start as i64, end as i64, step as i64);
                let limit = 65_536;
                let count = if step == 0 {
                    i64::MAX
                } else {
                    ((end - start) as f64 / step as f64).ceil().max(0.0) as i64
                };
                // A zero step never ends; a longer list is a runaway.
                if step == 0 {
                    return self.fail(EvalErrorKind::MathDomain {
                        function: "range",
                        value: 0.0,
                    });
                }
                if count > limit {
                    return self.fail(EvalErrorKind::ArgumentRange {
                        callee: name.to_owned(),
                        name: "length".to_owned(),
                        value: count as f64,
                        min: 0.0,
                        max: limit as f64,
                        unit: crate::perf_meta::ArgUnit::Whole,
                    });
                }
                let mut out = Vec::new();
                let mut cur = start;
                while (step > 0 && cur < end) || (step < 0 && cur > end) {
                    out.push(Value::num(cur as f64));
                    cur += step;
                }
                return Ok(Value::list(out));
            }
            "map" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => (xs.clone(), f.clone()),
                    (Some(other), _) => {
                        let kind = wrong_type(name, "list", "a list", other);
                        return self.fail(kind);
                    }
                    (None, _) => unreachable!("the signature requires two arguments"),
                };
                let mut out = Vec::with_capacity(xs.len());
                for (idx, item) in xs.iter().enumerate() {
                    out.push(self.invoke_callback(
                        func.clone(),
                        vec![item.clone(), Value::num(idx as f64)],
                    )?);
                }
                return Ok(Value::list(out));
            }
            "flat_map" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => (xs.clone(), f.clone()),
                    (Some(other), _) => {
                        let kind = wrong_type(name, "list", "a list", other);
                        return self.fail(kind);
                    }
                    (None, _) => unreachable!("the signature requires two arguments"),
                };
                let mut out = Vec::new();
                for item in xs.iter() {
                    match self.invoke_callback(func.clone(), vec![item.clone()])? {
                        Value::List(sub) => out.extend(sub.iter().cloned()),
                        other => out.push(other),
                    }
                }
                return Ok(Value::list(out));
            }
            "filter" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    (Some(f @ Value::Closure(_)), Some(Value::List(xs))) => (xs.clone(), f.clone()),
                    (Some(other), _) => {
                        let kind = wrong_type(name, "list", "a list", other);
                        return self.fail(kind);
                    }
                    (None, _) => unreachable!("the signature requires two arguments"),
                };
                let mut out = Vec::new();
                for item in xs.iter() {
                    let kept = self.invoke_callback(func.clone(), vec![item.clone()])?;
                    if self.condition("filter", kept)? {
                        out.push(item.clone());
                    }
                }
                return Ok(Value::list(out));
            }
            "fold" | "reduce" => {
                let Value::List(xs) = pos[0].clone() else {
                    unreachable!("the signature requires a list");
                };
                let mut acc = pos[1].clone();
                let func = pos[2].clone();
                for item in xs.iter() {
                    acc = self.invoke_callback(func.clone(), vec![acc, item.clone()])?;
                }
                return Ok(acc);
            }
            "sort_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => unreachable!("the signature requires a list and a function"),
                };
                enum SortKey {
                    Num(f64),
                    Str(String),
                }
                let mut keyed: Vec<(SortKey, Value)> = Vec::with_capacity(xs.len());
                let mut expect_str: Option<bool> = None;
                for item in xs.iter() {
                    let key = self.invoke_callback(func.clone(), vec![item.clone()])?;
                    let sk = match (&key, expect_str) {
                        (Value::Str(s), None | Some(true)) => {
                            expect_str = Some(true);
                            SortKey::Str(s.clone())
                        }
                        (Value::Str(_), Some(false)) => {
                            let kind = wrong_type(name, "key", "a number", &key);
                            return self.fail(kind);
                        }
                        (k, None | Some(false)) if k.as_f64().is_some() => {
                            expect_str = Some(false);
                            SortKey::Num(k.as_f64().unwrap())
                        }
                        (_, Some(true)) => {
                            let kind = wrong_type(name, "key", "a string", &key);
                            return self.fail(kind);
                        }
                        (_, None | Some(false)) => {
                            let kind = wrong_type(name, "key", "a number or string", &key);
                            return self.fail(kind);
                        }
                    };
                    keyed.push((sk, item.clone()));
                }
                keyed.sort_by(|a, b| match (&a.0, &b.0) {
                    (SortKey::Num(x), SortKey::Num(y)) => x.total_cmp(y),
                    (SortKey::Str(x), SortKey::Str(y)) => x.cmp(y),
                    _ => std::cmp::Ordering::Equal,
                });
                return Ok(Value::list(keyed.into_iter().map(|(_, v)| v).collect()));
            }
            "group_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => unreachable!("the signature requires a list and a function"),
                };
                // A list of groups, in the order each key is first seen, so the
                // result composes with `map`, `filter` and `sort_by`.
                let mut slots: BTreeMap<String, usize> = BTreeMap::new();
                let mut groups: Vec<Vec<Value>> = Vec::new();
                for item in xs.iter() {
                    let kv = self.invoke_callback(func.clone(), vec![item.clone()])?;
                    let slot = *slots.entry(value_to_key(&kv)).or_insert_with(|| {
                        groups.push(Vec::new());
                        groups.len() - 1
                    });
                    groups[slot].push(item.clone());
                }
                return Ok(Value::list(groups.into_iter().map(Value::list).collect()));
            }
            "group_entries" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => unreachable!("the signature requires a list and a function"),
                };
                // Like `group_by`, in first-seen key order, but each group is a
                // `{ key, items }` record preserving the original typed key value.
                let mut slots: BTreeMap<String, usize> = BTreeMap::new();
                let mut groups: Vec<(Value, Vec<Value>)> = Vec::new();
                for item in xs.iter() {
                    let kv = self.invoke_callback(func.clone(), vec![item.clone()])?;
                    let slot = *slots.entry(value_to_key(&kv)).or_insert_with(|| {
                        groups.push((kv.clone(), Vec::new()));
                        groups.len() - 1
                    });
                    groups[slot].1.push(item.clone());
                }
                let out = groups
                    .into_iter()
                    .map(|(k, items)| {
                        let mut rec = BTreeMap::new();
                        rec.insert("key".into(), k);
                        rec.insert("items".into(), Value::list(items));
                        Value::record(rec)
                    })
                    .collect();
                return Ok(Value::list(out));
            }
            "index_by" => {
                let (xs, func) = match (pos.first(), pos.get(1)) {
                    (Some(Value::List(xs)), Some(f)) => (xs.clone(), f.clone()),
                    _ => unreachable!("the signature requires a list and a function"),
                };
                let mut out = BTreeMap::new();
                for item in xs.iter() {
                    let kv = self.invoke_callback(func.clone(), vec![item.clone()])?;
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
                        let hit = self.invoke_callback(f.clone(), vec![x.clone()])?;
                        if self.condition("any", hit)? {
                            return Ok(Value::Bool(true));
                        }
                    }
                }
                return Ok(Value::Bool(false));
            }
            "all" => {
                if let (Some(Value::List(xs)), Some(f)) = (pos.first(), pos.get(1)) {
                    for x in xs.iter() {
                        let hit = self.invoke_callback(f.clone(), vec![x.clone()])?;
                        if !self.condition("all", hit)? {
                            return Ok(Value::Bool(false));
                        }
                    }
                    return Ok(Value::Bool(true));
                }
                return Ok(Value::Bool(true));
            }
            "sum" => {
                // Adds like `+`: items of unrelated dimensions are an error.
                let mut total = None;
                if let Some(Value::List(xs)) = pos.first() {
                    for x in xs.iter() {
                        if !matches!(x, Value::Num { .. }) {
                            let kind = wrong_type(name, "item", "a number", x);
                            return self.fail(kind);
                        }
                        total = Some(match total {
                            Some(prev) => self.eval_binary(BinaryOp::Add, prev, x.clone())?,
                            None => x.clone(),
                        });
                    }
                }
                return Ok(total.unwrap_or_else(|| Value::num(0.0)));
            }
            "find" => {
                if let (Some(Value::List(xs)), Some(f)) = (pos.first(), pos.get(1)) {
                    for x in xs.iter() {
                        let hit = self.invoke_callback(f.clone(), vec![x.clone()])?;
                        if self.condition("find", hit)? {
                            return Ok(x.clone());
                        }
                    }
                }
                return Ok(Value::Null);
            }
            "contains" => {
                let item = pos.get(1).unwrap_or(&Value::Null);
                match pos.first() {
                    Some(Value::List(xs)) => {
                        if let Some((lhs, rhs)) = xs.iter().find_map(|x| incomparable_dims(x, item))
                        {
                            return self.fail(EvalErrorKind::DimensionMismatch {
                                function: "contains",
                                lhs: lhs.label(),
                                rhs: rhs.label(),
                            });
                        }
                        return Ok(Value::Bool(xs.iter().any(|x| x.eq_val(item))));
                    }
                    Some(Value::Str(s)) => {
                        let Some(sub) = item.as_str() else {
                            let kind = wrong_type(name, "item", "a string", item);
                            return self.fail(kind);
                        };
                        return Ok(Value::Bool(s.contains(sub)));
                    }
                    Some(other) => {
                        let kind = wrong_type(name, "collection", "a list or string", other);
                        return self.fail(kind);
                    }
                    None => unreachable!("the signature requires two arguments"),
                }
            }
            "has_tag" => {
                let (Some(Value::Record(rec)), Some(Value::Str(tag))) = (pos.first(), pos.get(1))
                else {
                    unreachable!("the signature requires a note record and a tag string");
                };
                match rec.get("tags") {
                    None | Some(Value::Null) => return Ok(Value::Bool(false)),
                    Some(Value::List(xs)) => {
                        let found = xs.iter().any(|v| matches!(v, Value::Str(s) if s == tag));
                        return Ok(Value::Bool(found));
                    }
                    Some(other) => {
                        let kind = wrong_type(name, "tags", "a list of strings", other);
                        return self.fail(kind);
                    }
                }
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
                    (Some(v), Some(Value::Str(k))) => {
                        lenient_field(v, k, self.unplaced_key()).is_some()
                    }
                    (Some(Value::List(xs)), Some(Value::Num { value, .. })) => {
                        let i = value.round() as i64;
                        let i = if i < 0 { i + xs.len() as i64 } else { i };
                        i >= 0 && (i as usize) < xs.len()
                    }
                    _ => false,
                };
                return Ok(Value::Bool(ok));
            }
            "get" => {
                let def = pos.get(2).cloned().unwrap_or(Value::Null);
                let val = match (pos.first(), pos.get(1)) {
                    (Some(v), Some(Value::Str(k))) => {
                        lenient_field(v, k, self.unplaced_key()).unwrap_or(def)
                    }
                    (Some(Value::List(xs)), Some(Value::Num { value, .. })) => {
                        let i = value.round() as i64;
                        let i = if i < 0 { i + xs.len() as i64 } else { i };
                        usize::try_from(i)
                            .ok()
                            .and_then(|i| xs.get(i).cloned())
                            .unwrap_or(def)
                    }
                    _ => def,
                };
                return Ok(val);
            }
            "str" => {
                let s = pos.first().map(value_text).unwrap_or_default();
                return Ok(Value::Str(s));
            }
            // The magnitude in the unit the value is written in: score time
            // in beats, never raw ticks.
            "int" | "float" | "num" => {
                let magnitude = match pos.first() {
                    Some(Value::Num { value, dim, .. }) => written_number(*value, *dim).0,
                    other => other.and_then(Value::as_f64).unwrap_or(0.0),
                };
                return Ok(Value::num(if name == "int" {
                    magnitude.trunc()
                } else {
                    magnitude
                }));
            }
            // Exact integer `ScoreTick` count as a plain number (for RNG seeds, hashing, etc.).
            "ticks" => match pos.first() {
                Some(
                    v @ Value::Num {
                        dim: DimHint::Ticks | DimHint::None,
                        ..
                    },
                ) => {
                    return Ok(Value::num(v.as_ticks().unwrap_or(0) as f64));
                }
                Some(Value::Num { dim, .. }) => {
                    return self.fail(EvalErrorKind::ArgumentUnit {
                        callee: name.to_owned(),
                        name: "time".to_owned(),
                        expected: "score time (`beats`, `ticks`) or a plain number of beats",
                        found: dim.label(),
                    });
                }
                Some(other) => {
                    let kind = wrong_type(
                        name,
                        "time",
                        "score time (`beats`, `ticks`) or a plain number of beats",
                        other,
                    );
                    return self.fail(kind);
                }
                None => unreachable!("the signature requires a time argument"),
            },
            "join" => {
                let sep = pos.get(1).and_then(Value::as_str).unwrap_or("");
                let parts: Vec<String> = match pos.first() {
                    Some(Value::List(xs)) => xs.iter().map(value_text).collect(),
                    _ => Vec::new(),
                };
                return Ok(Value::Str(parts.join(sep)));
            }
            "format" => {
                let template = pos.first().and_then(Value::as_str).unwrap_or("");
                return match format_template(template, &pos[1..]) {
                    Ok(text) => Ok(Value::Str(text)),
                    Err(kind) => self.fail(kind),
                };
            }
            "warn" => {
                let message = pos.first().and_then(Value::as_str).unwrap_or("").to_owned();
                self.push_user_warning(message);
                return Ok(Value::Null);
            }
            "fail" => {
                let message = pos.first().and_then(Value::as_str).unwrap_or("").to_owned();
                return self.fail(EvalErrorKind::Failed { message });
            }
            "rand" => {
                let mut state = 0x9E37_79B9_7F4A_7C15_u64;
                for v in &pos {
                    let word = match v {
                        // `+ 0.0` folds `-0.0` into `0.0` so equal keys hash alike.
                        // `ScoreTick` values round to exact integer ticks so `rand(n.at)`
                        // matches `rand(ticks(n.at))` identically.
                        Value::Num { value, dim, .. } if value.is_finite() => {
                            let n = if *dim == DimHint::Ticks {
                                value.round()
                            } else {
                                *value
                            };
                            (n + 0.0).to_bits()
                        }
                        Value::Bool(b) => u64::from(*b),
                        Value::Str(text) => text.bytes().fold(0xCBF2_9CE4_8422_2325_u64, |h, b| {
                            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3)
                        }),
                        other => {
                            let kind = wrong_type(name, "key", "a number or string", other);
                            return self.fail(kind);
                        }
                    };
                    state = splitmix64(state ^ word);
                }
                // 53 random bits: a uniform value in [0, 1).
                return Ok(Value::num((state >> 11) as f64 / (1u64 << 53) as f64));
            }
            _ => {}
        }

        // 2. Math & musical builtins
        let val_dim = |v: Option<&Value>| match v {
            Some(Value::Num { dim, .. }) => *dim,
            _ => DimHint::None,
        };
        // Functions of a pure number reject a dimensioned argument instead of
        // dropping its unit: `sin(1s)`, `sqrt(4Hz)`, `midi_to_hz(1s)`.
        let accepted: Option<(&[DimHint], &'static str)> = match name {
            "sin" | "cos" | "tan" | "atan" | "atan2" | "tanh" | "exp" | "exp2" | "log" | "ln"
            | "log2" | "sqrt" | "pow" | "lin_to_db" | "db_of" => Some((
                // A pitch used as a number is its MIDI note number.
                &[DimHint::Ratio, DimHint::Pitch],
                "a plain number, a ratio (`%`) or a pitch",
            )),
            "midi_to_hz" => Some((&[DimHint::Pitch], "a pitch or a plain MIDI note number")),
            "hz_to_midi" => Some((
                &[DimHint::Hz],
                "a frequency (`Hz`, `kHz`) or a plain number of Hz",
            )),
            "db_to_lin" | "gain_of" => {
                Some((&[DimHint::Db], "a level in `dB` or a plain number of dB"))
            }
            "detune" => Some((
                &[DimHint::Semitones],
                "an interval (`c`, `st`) or a plain number of cents",
            )),
            _ => None,
        };
        if let Some((dims, expected)) = accepted {
            for (i, v) in pos.iter().enumerate() {
                if let Value::Num { dim, .. } = v
                    && *dim != DimHint::None
                    && !dims.contains(dim)
                {
                    return self.fail(EvalErrorKind::ArgumentUnit {
                        callee: name.to_owned(),
                        name: format!("argument {}", i + 1),
                        expected,
                        found: dim.label(),
                    });
                }
            }
        }
        match name {
            "min" | "max" => {
                // The result keeps the dimension of its arguments
                // (`min(1beats, 2beats)`); `min(2beats, 1)` is an error.
                let function = if name == "min" { "min" } else { "max" };
                let mut dim = val_dim(pos.first());
                for v in &pos[1..] {
                    dim = self.common_dim(function, dim, val_dim(Some(v)))?;
                }
                let read = |v: &Value| v.as_f64();
                let mut value = pos.first().and_then(read).unwrap_or(0.0);
                for v in &pos[1..] {
                    let x = read(v).unwrap_or(value);
                    value = if name == "min" {
                        value.min(x)
                    } else {
                        value.max(x)
                    };
                }
                return Ok(Value::quantity(value, dim));
            }
            "abs" => {
                let dim = val_dim(pos.first());
                return Ok(Value::quantity(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).abs(),
                    dim,
                ));
            }
            "clamp" => {
                let bounds = self.common_dim("clamp", val_dim(pos.get(1)), val_dim(pos.get(2)))?;
                let dim = self.common_dim("clamp", val_dim(pos.first()), bounds)?;
                let read = |v: Option<&Value>| v.and_then(Value::as_f64);
                let x = read(pos.first()).unwrap_or(0.0);
                let lo = read(pos.get(1)).unwrap_or(0.0);
                let hi = read(pos.get(2)).unwrap_or(1.0);
                // `f64::clamp` panics on these bounds.
                if lo > hi || lo.is_nan() || hi.is_nan() {
                    return self.fail(EvalErrorKind::ClampBounds { lo, hi });
                }
                return Ok(Value::quantity(x.clamp(lo, hi), dim));
            }
            "clamp_vel" => {
                for (i, v) in pos.iter().enumerate() {
                    if let Value::Num { dim, .. } = v
                        && !matches!(dim, DimHint::None | DimHint::Ratio)
                    {
                        return self.fail(EvalErrorKind::ArgumentUnit {
                            callee: name.to_owned(),
                            name: format!("argument {}", i + 1),
                            expected: "a ratio (`%`) or a plain number",
                            found: dim.label(),
                        });
                    }
                }
                let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let lo = pos.get(1).and_then(Value::as_f64).unwrap_or(0.0);
                let hi = pos.get(2).and_then(Value::as_f64).unwrap_or(1.0);
                if lo > hi || lo.is_nan() || hi.is_nan() {
                    return self.fail(EvalErrorKind::ClampBounds { lo, hi });
                }
                let lo = lo.clamp(0.0, 1.0);
                let hi = hi.clamp(0.0, 1.0);
                let dim = if matches!(val_dim(pos.first()), DimHint::Ratio) {
                    DimHint::Ratio
                } else {
                    DimHint::None
                };
                return Ok(Value::quantity(x.clamp(lo, hi), dim));
            }
            "sin" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).sin(),
                ));
            }
            "cos" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).cos(),
                ));
            }
            "tan" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).tan(),
                ));
            }
            "atan" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).atan(),
                ));
            }
            "atan2" => {
                let y = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let x = pos.get(1).and_then(Value::as_f64).unwrap_or(1.0);
                return Ok(Value::num(y.atan2(x)));
            }
            "tanh" => {
                return Ok(Value::num(
                    pos.first().and_then(Value::as_f64).unwrap_or(0.0).tanh(),
                ));
            }
            "exp" | "exp2" => {
                let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let result = if name == "exp" { x.exp() } else { x.exp2() };
                let function = if name == "exp" { "exp" } else { "exp2" };
                return self.finite_result(function, x, result);
            }
            "log" | "ln" | "log2" => {
                let x = pos.first().and_then(Value::as_f64).unwrap_or(1.0);
                if x.is_nan() || x <= 0.0 {
                    let function = if name == "log2" { "log2" } else { "log" };
                    return self.fail(EvalErrorKind::MathDomain { function, value: x });
                }
                return Ok(Value::num(if name == "log2" { x.log2() } else { x.ln() }));
            }
            "sqrt" => {
                let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                if x.is_nan() || x < 0.0 {
                    return self.fail(EvalErrorKind::MathDomain {
                        function: "sqrt",
                        value: x,
                    });
                }
                return Ok(Value::num(x.sqrt()));
            }
            "pow" => {
                let a = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let b = pos.get(1).and_then(Value::as_f64).unwrap_or(1.0);
                let result = a.powf(b);
                if result.is_nan() && !a.is_nan() && !b.is_nan() {
                    // A negative base with a fractional exponent has no real value.
                    return self.fail(EvalErrorKind::MathDomain {
                        function: "pow",
                        value: a,
                    });
                }
                return self.finite_result("pow", a, result);
            }
            "floor" | "ceil" | "round" => {
                // The result keeps the dimension; score time rounds in beats,
                // not in ticks (`round(2.5beats)` is 3 beats).
                let x = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                let dim = val_dim(pos.first());
                let scale = if dim == DimHint::Ticks {
                    CANONICAL_PPQ as f64
                } else {
                    1.0
                };
                let unit = x / scale;
                let rounded = match name {
                    "floor" => unit.floor(),
                    "ceil" => unit.ceil(),
                    _ => unit.round(),
                };
                return Ok(Value::quantity(rounded * scale, dim));
            }
            "mod" => {
                let (a, b) = (pos[0].clone(), pos[1].clone());
                return self.eval_binary(BinaryOp::Mod, a, b);
            }
            "midi_to_hz" => {
                let m = pos.first().and_then(Value::as_pitch_midi).unwrap_or(69.0);
                return Ok(Value::quantity(
                    440.0 * 2.0_f64.powf((m - 69.0) / 12.0),
                    DimHint::Hz,
                ));
            }
            "hz_to_midi" => {
                let hz = pos.first().and_then(Value::as_f64).unwrap_or(440.0);
                if hz.is_nan() || hz <= 0.0 {
                    return self.fail(EvalErrorKind::MathDomain {
                        function: "hz_to_midi",
                        value: hz,
                    });
                }
                return Ok(Value::quantity(
                    69.0 + 12.0 * (hz / 440.0).log2(),
                    DimHint::Pitch,
                ));
            }
            "db_to_lin" | "gain_of" => {
                let db = pos.first().and_then(Value::as_f64).unwrap_or(0.0);
                return self.finite_result("db_to_lin", db, 10.0_f64.powf(db / 20.0));
            }
            "lin_to_db" | "db_of" => {
                let lin = pos.first().and_then(Value::as_f64).unwrap_or(1.0);
                if lin.is_nan() || lin < 0.0 {
                    return self.fail(EvalErrorKind::MathDomain {
                        function: "lin_to_db",
                        value: lin,
                    });
                }
                // Silence reads as the -240 dB floor.
                let lin = lin.max(1e-12);
                return Ok(Value::quantity(20.0 * lin.log10(), DimHint::Db));
            }
            "detune" => {
                let val = pos.first().cloned().unwrap_or(Value::num(0.0));
                let semitones = match val {
                    Value::Num {
                        value,
                        dim: DimHint::Semitones,
                        ..
                    } => value,
                    Value::Num { value, .. } => value * 0.01, // raw cents -> semitones
                    _ => 0.0,
                };
                return Ok(Value::num(2.0_f64.powf(semitones / 12.0)));
            }
            "pitch_to_midi" => {
                let m = pos.first().and_then(Value::as_pitch_midi).unwrap_or(60.0);
                return Ok(Value::quantity(m, DimHint::Pitch));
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
                let mut raw = Vec::new();
                // A malformed point list is an error, never a curve without points.
                match pos.first().or_else(|| named.get("points")) {
                    Some(Value::List(_)) => {}
                    Some(other) => {
                        let kind = wrong_type(
                            name,
                            "points",
                            "a list of `[position, value]` pairs",
                            other,
                        );
                        return self.fail(kind);
                    }
                    None => {
                        return Err(
                            "`curve` expects a list of `[position, value]` pairs".to_owned()
                        );
                    }
                }
                if let Some(Value::List(items)) = pos.first().or_else(|| named.get("points")) {
                    for it in items.iter() {
                        let point = match it {
                            Value::List(pair) if pair.len() == 2 => match (&pair[0], &pair[1]) {
                                (
                                    Value::Num {
                                        value: x, dim: dx, ..
                                    },
                                    Value::Num {
                                        value: y, dim: dy, ..
                                    },
                                ) => Some((*x, *dx, *y, *dy)),
                                _ => None,
                            },
                            _ => None,
                        };
                        let Some(point) = point else {
                            let kind = wrong_type(name, "point", "a `[position, value]` pair", it);
                            return self.fail(kind);
                        };
                        raw.push(point);
                    }
                }
                // Every position, and every value, shares one dimension. A
                // plain position in a score-time curve is beats; a plain value
                // beside times is ambiguous (seconds or milliseconds?).
                let x_dim = match uniform_dim(raw.iter().map(|p| p.1)) {
                    Ok(d) => d,
                    Err((lhs, rhs)) => {
                        return self.fail(EvalErrorKind::DimensionMismatch {
                            function: "curve",
                            lhs: lhs.label(),
                            rhs: rhs.label(),
                        });
                    }
                };
                let y_dim = match uniform_dim(raw.iter().map(|p| p.3)) {
                    Ok(d) => d,
                    Err((lhs, rhs)) => {
                        return self.fail(EvalErrorKind::DimensionMismatch {
                            function: "curve",
                            lhs: lhs.label(),
                            rhs: rhs.label(),
                        });
                    }
                };
                if matches!(y_dim, DimHint::Seconds | DimHint::Ticks)
                    && raw.iter().any(|p| p.3 == DimHint::None && p.2 != 0.0)
                {
                    return self.fail(EvalErrorKind::DimensionMismatch {
                        function: "curve",
                        lhs: y_dim.label(),
                        rhs: DimHint::None.label(),
                    });
                }
                let pts: Vec<(f64, f64)> = raw
                    .iter()
                    .map(|&(x, dx, y, _)| {
                        let x = if x_dim == DimHint::Ticks && dx == DimHint::None {
                            x * CANONICAL_PPQ as f64
                        } else {
                            x
                        };
                        (x, y)
                    })
                    .collect();
                let interp_str = pos
                    .get(1)
                    .or_else(|| named.get("interp"))
                    .and_then(Value::as_str)
                    .unwrap_or("linear");
                let interp = match interp_str.to_ascii_lowercase().as_str() {
                    "linear" => CurveInterp::Linear,
                    "smooth" => CurveInterp::Smooth,
                    "step" => CurveInterp::Step,
                    "smooth_step" => CurveInterp::SmoothStep,
                    _ => {
                        return self.fail(EvalErrorKind::ArgumentType {
                            callee: name.to_owned(),
                            name: "interp".to_owned(),
                            expected: "`linear`, `smooth`, `step` or `smooth_step`",
                            found: "an unrecognized string",
                        });
                    }
                };
                return Ok(Value::curve(CurveVal {
                    points: pts,
                    interp,
                    x_dim,
                    y_dim,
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
                if let (Some(Value::Curve(c)), Some(f)) =
                    (pos.first().cloned(), pos.get(1).cloned())
                {
                    return self.eval_method(Value::Curve(c), "map", vec![f], BTreeMap::new());
                }
                return Ok(Value::Null);
            }
            "curve_add" | "curve_mul" => {
                if let (Some(Value::Curve(a)), Some(b)) = (pos.first(), pos.get(1)) {
                    let is_add = name == "curve_add";
                    let op = if is_add { BinaryOp::Add } else { BinaryOp::Mul };
                    let (b_x_dim, b_y_dim) = match b {
                        Value::Curve(bc) => (bc.x_dim, bc.y_dim),
                        Value::Num { dim, .. } => (a.x_dim, *dim),
                        _ => (a.x_dim, DimHint::None),
                    };
                    let mismatch = |lhs: DimHint, rhs: DimHint| EvalErrorKind::DimensionMismatch {
                        function: if is_add { "curve_add" } else { "curve_mul" },
                        lhs: lhs.label(),
                        rhs: rhs.label(),
                    };
                    let Ok(x_dim) = uniform_dim([a.x_dim, b_x_dim]) else {
                        return self.fail(mismatch(a.x_dim, b_x_dim));
                    };
                    let Some(y_dim) = arithmetic_dim(op, a.y_dim, b_y_dim) else {
                        return self.fail(mismatch(a.y_dim, b_y_dim));
                    };
                    // Plain positions beside score time are beats.
                    let in_x_dim = |c: &CurveVal| -> CurveVal {
                        let mut c = c.clone();
                        if x_dim == DimHint::Ticks && c.x_dim == DimHint::None {
                            for p in &mut c.points {
                                p.0 *= CANONICAL_PPQ as f64;
                            }
                        }
                        c
                    };
                    let a = &in_x_dim(a);
                    let b = &match b {
                        Value::Curve(bc) => Value::curve(in_x_dim(bc)),
                        other => other.clone(),
                    };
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
                        x_dim,
                        y_dim,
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
                let f_lo = rec.get("f_lo").and_then(Value::as_f64).unwrap_or(90.0) as f32;
                let f_hi = rec.get("f_hi").and_then(Value::as_f64).unwrap_or(6500.0) as f32;
                let density = rec.get("density").and_then(Value::as_f64).unwrap_or(0.05) as f32;
                let eta_curve = extract_vec_f32_2(rec.get("eta_curve"));
                let direct_ratio = extract_vec_f32_2(rec.get("direct_ratio"));
                let taps = rec
                    .get("taps")
                    .and_then(Value::as_f64)
                    .unwrap_or(4096.0)
                    .max(64.0) as usize;
                let seed = rec.get("seed").and_then(Value::as_f64).unwrap_or(1.0) as u64;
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
                    Value::quantity(info.duration_s, DimHint::Seconds),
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
                        .map(|t| Value::quantity(t, DimHint::Seconds))
                        .collect(),
                ));
            }
            _ => {}
        }

        // 5. Pattern builders & predicates
        match name {
            "note" => {
                let pitch = pos.first().or_else(|| named.get("pitch"));
                let pitch_midi = match pitch {
                    Some(v) => self.pitch_arg(name, "pitch", v)?,
                    None => 60.0,
                };
                let dur_ticks = self.duration_arg(name, &pos, &named, 1, true)?;
                let clamp_vel = match named.get("clamp") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return self.fail(wrong_type(name, "clamp", "a bool", other));
                    }
                };
                let (vel, gate) = self.velocity_and_gate(name, &pos, &named, clamp_vel)?;
                let mut tags = Vec::new();
                if let Some(v) = named.get("tags").filter(|v| !matches!(v, Value::Null)) {
                    let Value::List(xs) = v else {
                        return self.fail(wrong_type(name, "tags", "a list of strings", v));
                    };
                    for x in xs.iter() {
                        match x {
                            Value::Str(s) => tags.push(s.clone()),
                            other => {
                                return self.fail(wrong_type(
                                    name,
                                    "tags",
                                    "a list of strings",
                                    other,
                                ));
                            }
                        }
                    }
                }
                let tag = named
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !tag.is_empty() {
                    tags.retain(|t| t != &tag);
                    tags.push(tag);
                }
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
                let meta = match named.get("meta") {
                    None | Some(Value::Null) => BTreeMap::new(),
                    Some(Value::Record(r)) => match parse_meta_record(r, name) {
                        Ok(m) => m,
                        Err(kind) => return self.fail(kind),
                    },
                    Some(other) => {
                        return self.fail(wrong_type(
                            name,
                            "meta",
                            "a record of user metadata",
                            other,
                        ));
                    }
                };
                // A slurred note continues the note before it without a new attack.
                let slur = match named.get("slur") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return self.fail(wrong_type(name, "slur", "`true` or `false`", other));
                    }
                };
                let vg = self.alloc_group();
                return Ok(Value::pattern(PatternVal {
                    notes: vec![PatternNote {
                        calls: CallSites {
                            pitch_source: pitch.and_then(Value::number_source),
                            ..Default::default()
                        },
                        source: None,
                        at_ticks: 0,
                        dur_ticks,
                        pitch: PitchSpec::Midi(pitch_midi),
                        velocity: vel,
                        gate,
                        vocal: VocalNoteMeta::default(),
                        tags,
                        articulation,
                        articulation_span: None,
                        glide_s: 0.0,
                        slur,
                        tie: false,
                        express,
                        meta,
                        cc: Vec::new(),
                        bend: None,
                        ks: None,
                        voicing_group: vg,
                        scope: None,
                    }],
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                    scopes: Vec::new(),
                    notation: Default::default(),
                }));
            }
            "rest" => {
                let dur_ticks = self.duration_arg(name, &pos, &named, 0, false)?;
                return Ok(Value::pattern(PatternVal {
                    notes: Vec::new(),
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                    scopes: Vec::new(),
                    notation: Default::default(),
                }));
            }
            "chord" => {
                let mut pitches = Vec::new();
                if let Some(Value::List(xs)) = pos.first().or_else(|| named.get("pitches")) {
                    for x in xs.iter() {
                        let midi = self.pitch_arg(name, "pitches", x)?;
                        pitches.push((midi, x.number_source()));
                    }
                }
                let dur_ticks = self.duration_arg(name, &pos, &named, 1, true)?;
                let (vel, gate) = self.velocity_and_gate(name, &pos, &named, false)?;
                let vg = self.alloc_group();
                let notes = pitches
                    .into_iter()
                    .map(|(p, pitch_source)| PatternNote {
                        calls: CallSites {
                            pitch_source,
                            ..Default::default()
                        },
                        source: None,
                        at_ticks: 0,
                        dur_ticks,
                        pitch: PitchSpec::Midi(p),
                        velocity: vel,
                        gate,
                        vocal: VocalNoteMeta::default(),
                        tags: Vec::new(),
                        articulation: String::new(),
                        articulation_span: None,
                        glide_s: 0.0,
                        slur: false,
                        tie: false,
                        express: BTreeMap::new(),
                        meta: BTreeMap::new(),
                        cc: Vec::new(),
                        bend: None,
                        ks: None,
                        voicing_group: vg,
                        scope: None,
                    })
                    .collect();
                return Ok(Value::pattern(PatternVal {
                    notes,
                    span_ticks: dur_ticks,
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                    scopes: Vec::new(),
                    notation: Default::default(),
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
                // Each item's modifiers stay with its own notes.
                let mut scopes = Vec::new();
                // A sequence of notation values is laid out again where it is
                // placed, like each of them.
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Pattern(p) = item else {
                        let kind = wrong_type(name, "item", "a pattern", item);
                        return self.fail(kind);
                    };
                    parts.push(p.clone());
                    let base_group = self.alloc_group();
                    for mut n in p.notes_scoped_into(&mut scopes, None) {
                        n.at_ticks += cursor;
                        n.voicing_group = base_group.wrapping_add(n.voicing_group);
                        notes.push(n);
                    }
                    for mut g in p.gestures.iter().cloned() {
                        shift_gesture_mut(&mut g, cursor);
                        gestures.push(g);
                    }
                    cursor += p.span_ticks;
                }
                let mut out = PatternVal {
                    notes,
                    span_ticks: cursor,
                    gestures,
                    modifiers: Vec::new(),
                    scopes,
                    notation: Default::default(),
                };
                out.notation = NotationSource::concat(parts.iter().map(|p| &**p), &out);
                return Ok(Value::pattern(out));
            }
            "stack" => {
                let items: &[Value] = match pos.first() {
                    Some(Value::List(xs)) => xs.as_slice(),
                    _ => pos.as_slice(),
                };
                let mut max_span: i64 = 0;
                let mut notes = Vec::new();
                let mut gestures = Vec::new();
                // Each item's modifiers stay with its own notes.
                let mut scopes = Vec::new();
                let mut parts = Vec::with_capacity(items.len());
                for item in items {
                    let Value::Pattern(p) = item else {
                        let kind = wrong_type(name, "item", "a pattern", item);
                        return self.fail(kind);
                    };
                    parts.push(p.clone());
                    max_span = max_span.max(p.span_ticks);
                    notes.extend(p.notes_scoped_into(&mut scopes, None));
                    gestures.extend(p.gestures.iter().cloned());
                }
                notes.sort_by_key(|n| n.at_ticks);
                let mut out = PatternVal {
                    notes,
                    span_ticks: max_span,
                    gestures,
                    modifiers: Vec::new(),
                    scopes,
                    notation: Default::default(),
                };
                out.notation = NotationSource::stack(parts.iter().map(|p| &**p), &out);
                return Ok(Value::pattern(out));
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
                            Value::Str(s) => s
                                .chars()
                                .filter(|c| !c.is_whitespace() && *c != '|')
                                .collect(),
                            Value::List(xs) => xs
                                .iter()
                                .filter_map(|x| x.as_str().and_then(|s| s.chars().next()))
                                .collect(),
                            _ => Vec::new(),
                        };
                        if steps.is_empty() {
                            continue;
                        }
                        let cells = self.rhythm_result(grid(span_ticks, steps.len()))?;
                        for (cell, ch) in cells.zip(steps) {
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
                            let mut tags = vec![lane_name.clone()];
                            if matches!(ch, 'g' | 'G') {
                                tags.push(GHOST_TAG.to_owned());
                            }
                            notes.push(PatternNote {
                                calls: Default::default(),
                                source: None,
                                at_ticks: cell.start.0,
                                dur_ticks: cell.end.0 - cell.start.0,
                                pitch: PitchSpec::Midi(midi),
                                velocity: vel,
                                gate: 0.9,
                                vocal: VocalNoteMeta::default(),
                                tags,
                                articulation: String::new(),
                                articulation_span: None,
                                glide_s: 0.0,
                                slur: false,
                                tie: false,
                                express: BTreeMap::new(),
                                meta: BTreeMap::new(),
                                cc: Vec::new(),
                                bend: None,
                                ks: None,
                                voicing_group: vg,
                                scope: None,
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
                    scopes: Vec::new(),
                    notation: Default::default(),
                }));
            }
            "lane" => return self.lane_builtin(&pos, &named),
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
                    scopes: Vec::new(),
                    notation: Default::default(),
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
                                    .clamp(0.0, 127.0)
                                    as u8;
                                let value =
                                    r.get("value").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                                gestures.push(ScoreGesture::ControlChange {
                                    at: ScoreTick(at),
                                    cc,
                                    value,
                                });
                            }
                            Value::Pattern(p) => {
                                gestures.extend(p.gestures.iter().cloned());
                            }
                            other => {
                                let kind =
                                    wrong_type(name, "event", "a control record or pattern", other);
                                return self.fail(kind);
                            }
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
                    scopes: Vec::new(),
                    notation: Default::default(),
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
                    scopes: Vec::new(),
                    notation: Default::default(),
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
                    scopes: Vec::new(),
                    notation: Default::default(),
                }));
            }
            "section" => {
                let name = pos
                    .first()
                    .or_else(|| named.get("name"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "`section(name)` requires a section name string".to_owned())?;
                let (spine, index) = self.resolve_section(name)?;
                let start_bar = spine.section_start_bars()[index];
                let sec = &spine.sections[index];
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
                        .ok_or_else(|| {
                            "`at(...)` section record is missing `id`/`name`".to_owned()
                        })?,
                    _ => {
                        return Err(
                            "`at(section_name, bar = 1, beat = 1)` expects a section name string"
                                .to_owned(),
                        );
                    }
                };
                self.resolve_section(sec_name)?;
                // `bar` is a whole bar number, `beat` a plain (possibly
                // fractional) beat number within that bar.
                let bar = self.modifier_value(
                    name,
                    &pos,
                    &named,
                    Some(1),
                    &["bar"],
                    Arg::Count(-1e6, 1e6),
                    1.0,
                )?;
                let beat = match named.get("beat").or_else(|| pos.get(2)) {
                    None | Some(Value::Null) => 1.0,
                    Some(Value::Num {
                        value,
                        dim: DimHint::None,
                        ..
                    }) => *value,
                    Some(Value::Num { dim, .. }) => {
                        return self.fail(EvalErrorKind::ArgumentUnit {
                            callee: name.to_owned(),
                            name: "beat".to_owned(),
                            expected: "a plain beat number (`1` is the downbeat)",
                            found: dim.label(),
                        });
                    }
                    Some(other) => {
                        let kind = wrong_type(name, "beat", "a plain beat number", other);
                        return self.fail(kind);
                    }
                };
                // Whole bars come from the section's bar table, so they follow
                // its meter changes; a fraction is of the bar it lands in.
                let (spine, index) = self.resolve_section(sec_name)?;
                let sec = &spine.sections[index];
                let bars = sec.bars();
                let section_end = sec.span.end.0;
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
                let beats_per_bar = bar_len as f64 / CANONICAL_PPQ as f64;
                if beat >= 1.0 && beat >= beats_per_bar + 1.0 {
                    return self.fail(EvalErrorKind::BeatOutsideBar {
                        beat,
                        beats_per_bar,
                    });
                }
                let tick = bar_start
                    + ((bar - 1.0 - whole) * bar_len as f64).round() as i64
                    + ((beat - 1.0) * CANONICAL_PPQ as f64).round() as i64;
                // A position before the section or past its end is a wrong
                // bar or beat, not a position in a neighbouring section.
                if bar < 1.0 || beat < 1.0 || tick > section_end {
                    let bars = bars.len() as u32;
                    let (spine, index) = self.resolve_section(sec_name)?;
                    let sec = &spine.sections[index];
                    let section = sec.id.clone();
                    return self.fail(EvalErrorKind::PositionOutsideSection {
                        section,
                        bar,
                        beat,
                        bars,
                    });
                }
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
                            "`harmony(section_name)` expects a section name string".to_owned()
                        );
                    }
                };
                let (spine, index) = self.resolve_section(sec_name)?;
                let sec = &spine.sections[index];
                let octave = named
                    .get("octave")
                    .or_else(|| pos.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(4.0)
                    .round() as i32;
                let base_oct = (octave + 1) * 12;
                let mut out = Vec::with_capacity(sec.harmony.len());
                for (idx, (tick, chord)) in sec.harmony.iter().enumerate() {
                    // An `NC` span has no chord; it ends the chord before it.
                    let Some(chord) = chord else { continue };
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
                        .map(|&iv| Value::quantity(root_midi + iv as f64, DimHint::Pitch))
                        .collect();
                    let mut rec = BTreeMap::new();
                    rec.insert("at".into(), Value::ticks(tick.0));
                    rec.insert("local_at".into(), Value::ticks(tick.0 - sec.span.start.0));
                    rec.insert("dur".into(), Value::ticks(dur_ticks));
                    rec.insert("symbol".into(), Value::Str(chord.symbol.clone()));
                    rec.insert("root".into(), Value::quantity(root_midi, DimHint::Pitch));
                    rec.insert("bass".into(), Value::quantity(bass_midi, DimHint::Pitch));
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
                let floor_db = Value::window_floor_db(
                    named
                        .get("floor_db")
                        .or_else(|| named.get("floor"))
                        .or_else(|| pos.get(3)),
                )?;
                let silent = named.get("silent").is_some_and(Value::as_bool);
                let mut rec = BTreeMap::new();
                rec.insert("start".into(), Value::ticks(start));
                rec.insert("end".into(), Value::ticks(end));
                rec.insert("ramp".into(), Value::ticks(ramp.max(0)));
                rec.insert("floor_db".into(), Value::quantity(floor_db, DimHint::Db));
                rec.insert("silent".into(), Value::Bool(silent));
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
                let Value::Pattern(p) = target else {
                    unreachable!("the signature requires a pattern");
                };
                return Ok(Value::Str(extract_part_lyrics(p)));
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
                    return Ok(self.note_records(p));
                }
                return Ok(Value::list(Vec::new()));
            }
            "from_notes" => {
                let mut notes = Vec::new();
                // Notes that shared a group, onset, and duration (a chord) share a fresh
                // voicing group so `from_notes(notes(p), ...)` keeps chords together for
                // `strum`. Notes inheriting a template `group` via `merge(proto, ...)` with
                // different durations (or onsets) receive distinct groups so longer sustains
                // are never silently truncated when lowered into single-duration voicings.
                let mut groups: BTreeMap<(u64, i64, i64), u64> = BTreeMap::new();
                let explicit_span = pos
                    .get(1)
                    .or_else(|| named.get("span"))
                    .filter(|v| !matches!(v, Value::Null))
                    .and_then(Value::as_ticks);
                let clip = match pos
                    .get(2)
                    .or_else(|| named.get("clip"))
                    .filter(|v| !matches!(v, Value::Null))
                {
                    None => false,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return self.fail(wrong_type(name, "clip", "a bool", other));
                    }
                };
                if let Some(Value::List(xs)) = pos.first() {
                    for x in xs.iter() {
                        let Value::Record(rec) = x else {
                            let kind = wrong_type(name, "notes", "a list of note records", x);
                            return self.fail(kind);
                        };
                        let mut n = match PatternNote::from_record(rec, None, "from_notes", None) {
                            Ok(n) => n,
                            Err(kind) => return self.fail(kind),
                        };
                        if clip && let Some(limit) = explicit_span {
                            let limit = limit.max(0);
                            if n.at_ticks >= limit {
                                continue;
                            }
                            if n.at_ticks < 0 {
                                let end = n.at_ticks + n.dur_ticks;
                                if end <= 0 {
                                    continue;
                                }
                                n.at_ticks = 0;
                                n.dur_ticks = end.min(limit).max(1);
                            } else if n.at_ticks + n.dur_ticks > limit {
                                n.dur_ticks = (limit - n.at_ticks).max(1);
                            }
                        }
                        let written = rec.get("group").is_some_and(|g| !matches!(g, Value::Null));
                        n.voicing_group = if written && n.voicing_group != 0 {
                            let key = (n.voicing_group, n.at_ticks, n.dur_ticks);
                            match groups.get(&key) {
                                Some(g) => *g,
                                None => {
                                    let fresh = self.alloc_group();
                                    groups.insert(key, fresh);
                                    fresh
                                }
                            }
                        } else {
                            self.alloc_group()
                        };
                        notes.push(n);
                    }
                }
                notes.sort_by_key(|n| n.at_ticks);
                let mut p = PatternVal {
                    notes,
                    span_ticks: explicit_span.map(|s| s.max(0)).unwrap_or(0),
                    gestures: Vec::new(),
                    modifiers: Vec::new(),
                    scopes: Vec::new(),
                    notation: Default::default(),
                };
                if !(clip && explicit_span.is_some()) {
                    p.recompute_span();
                }
                return Ok(Value::pattern(p));
            }
            "disjoint" => {
                if let (Some(Value::Pattern(a)), Some(Value::Pattern(b))) =
                    (pos.first(), pos.get(1))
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
            _ => {}
        }

        // 6. Performance modifiers (used in `with ...` and `.with(...)`). Every
        // argument is checked for its unit and range: a beat value is not a
        // time in seconds, and `gate(72)` is not a gate of 72%.
        if MODIFIER_NAMES.contains(&name) {
            return self.build_modifier(name, &pos, &named).map(Value::Modifier);
        }
        if name == "exempt" || name == "only" {
            let target = pos
                .first()
                .or_else(|| named.get("modifier"))
                .cloned()
                .ok_or_else(|| format!("`{name}` requires a modifier argument"))?;
            let classes_val = pos
                .get(1)
                .or_else(|| named.get("classes"))
                .or_else(|| named.get(if name == "exempt" { "except" } else { "only" }))
                .ok_or_else(|| format!("`{name}` requires a note-class name or list of names"))?;
            let classes = self.modifier_classes(name, "classes", classes_val)?;
            return if name == "exempt" {
                self.wrap_modifier_filter(name, target, classes, Vec::new())
            } else {
                self.wrap_modifier_filter(name, target, Vec::new(), classes)
            };
        }

        // 7. First-class Device constructors (`fx`, `rack`, `kit`, `sampler.sfz`, `sampler.zones`, `plugin`, and every catalogue device)
        match name {
            "fx" => {
                let Some(Value::Str(raw_id)) = pos.first() else {
                    let kind = match pos.first() {
                        Some(other) => wrong_type(name, "type_id", "a device id string", other),
                        None => EvalErrorKind::MissingArgument {
                            callee: name.to_owned(),
                            name: "type_id".to_owned(),
                        },
                    };
                    return self.fail(kind);
                };
                let type_id = resolve_builtin_type_id(raw_id).unwrap_or(raw_id);
                if !self.builtins.contains_key(type_id) {
                    let candidates = self.device_candidates(raw_id);
                    return self.fail(EvalErrorKind::UnknownDevice {
                        type_id: raw_id.clone(),
                        candidates,
                    });
                }
                if pos.len() > 2 {
                    return self.fail(EvalErrorKind::TooManyArguments {
                        callee: name.to_owned(),
                        max: 2,
                        found: pos.len(),
                    });
                }
                let mut merged = named;
                match pos.get(1) {
                    None | Some(Value::Null) => {}
                    Some(Value::Record(r)) => {
                        for (k, v) in r.iter() {
                            if merged.insert(k.clone(), v.clone()).is_some() {
                                return self.fail(EvalErrorKind::DuplicateArgument {
                                    callee: raw_id.clone(),
                                    name: k.clone(),
                                });
                            }
                        }
                    }
                    Some(other) => {
                        let kind = wrong_type(name, "params", "a parameter record", other);
                        return self.fail(kind);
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
                return Ok(Value::Device(Rc::new(
                    self.build_plugin_device(name, pos, named)?,
                )));
            }
            _ => {}
        }

        if let Some(type_id) = resolve_builtin_type_id(name) {
            return Ok(Value::Device(Rc::new(
                self.build_builtin_device(type_id, pos, named)?,
            )));
        }

        let candidates = self.function_candidates(name, &Scope::new());
        self.fail(EvalErrorKind::UnknownFunction {
            name: name.to_owned(),
            candidates,
        })
    }

    /// Reports `warn(message)` at the caller's own source: the innermost call in
    /// progress, written in the module the evaluation was entered from, that
    /// led to the function raising the warning.
    fn push_user_warning(&mut self, message: String) {
        let sites = &self.entry_call_sites;
        // When `warn(...)` itself is written in that module it is the innermost
        // call; the call that reached its function is the one before it.
        let own_call = usize::from(self.current_module == self.entry_module && sites.len() > 1);
        let span = sites
            .len()
            .checked_sub(1 + own_call)
            .map(|i| sites[i])
            .unwrap_or_default();
        let warning = Diagnostic {
            code: USER_WARNING_CODE.to_owned(),
            severity: DiagnosticSeverity::Warning,
            file: self.entry_module.to_string(),
            span,
            message,
        };
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn build_builtin_device(
        &mut self,
        type_id: &str,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let Some(mut spec) = self.builtins.get(type_id).cloned() else {
            let candidates = self.device_candidates(type_id);
            return self.fail(EvalErrorKind::UnknownDevice {
                type_id: type_id.to_owned(),
                candidates,
            });
        };
        let mut param_values: Vec<(ParamIdx, f32)> = spec
            .params
            .iter()
            .map(|p| (p.index, p.default_value))
            .collect();
        let mut voice_mode = (type_id == muz_types::devices::param::synth_woodwind::TYPE_ID)
            .then_some(VoiceMode::MonoLegato);
        let mut asset_path = None;
        let mut extra: Option<Box<DeviceExtraSpec>> = None;
        let mut sidechain = None;
        let mut custom_id: Option<String> = None;
        let mut vocal_opts: Option<VocalSynthOptions> = None;

        let mut param_pos = 0usize;
        // Parameters set by position, which a named argument may not set again.
        let mut positional: Vec<ParamIdx> = Vec::new();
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
                        if !self.vocal_synth_option(&spec, &mut opts, rk, rv)? {
                            self.set_vocal_synth_param(&spec, rk, rv, &mut param_values)?;
                        }
                    }
                    if !opts.is_empty() {
                        vocal_opts = Some(opts);
                    }
                }
                Value::Record(rec) => {
                    for (k, rv) in rec.iter() {
                        self.apply_device_kv(
                            &mut spec,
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
                Value::Null => param_pos += 1,
                other => {
                    let Some(p) = spec.params.get(param_pos) else {
                        return self.fail(EvalErrorKind::TooManyArguments {
                            callee: spec.type_id.clone(),
                            max: spec.params.len(),
                            found: param_pos + 1,
                        });
                    };
                    // The studio synths take a level or, written in Hz, a
                    // cutoff first: the unit decides, never the magnitude.
                    let p = if param_pos == 0
                        && matches!(
                            spec.type_id.as_str(),
                            "synth.studio" | "sampler.clean_strat"
                        )
                        && matches!(
                            other,
                            Value::Num {
                                dim: DimHint::Hz,
                                ..
                            }
                        ) {
                        &spec.params[1]
                    } else {
                        p
                    };
                    let (idx, written) = (p.index, p.id.clone());
                    self.bind_time_unit(&mut spec, idx, &other);
                    let param = spec.params.iter().find(|p| p.index == idx).unwrap();
                    if let Some(f) = self.device_param(&spec, param, &written, &other)? {
                        set_param(&mut param_values, idx, f);
                    }
                    positional.push(idx);
                    param_pos += 1;
                }
            }
        }
        for (k, v) in named {
            // `synth.studio(-6dB, gain_db = -3dB)` gives one parameter twice.
            if resolve_param_idx(&spec, &k).is_some_and(|idx| positional.contains(&idx)) {
                return self.fail(EvalErrorKind::DuplicateArgument {
                    callee: spec.type_id.clone(),
                    name: k,
                });
            }
            self.apply_device_kv(
                &mut spec,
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

    /// The source selects the clock for a tempo-aware slot. Keep the
    /// catalogue immutable so two instances can choose different clocks.
    /// The initial tempo only scales knob bounds and the reset value.
    fn bind_time_unit(&self, spec: &mut DeviceSpec, index: ParamIdx, value: &Value) {
        use muz_types::{ParamUnit, TimePolicy};
        let Some(slot) = spec
            .params
            .iter_mut()
            .find(|p| p.index == index && p.domain.time == TimePolicy::Tempo)
        else {
            return;
        };
        let Value::Num { dim, .. } = value else {
            return;
        };
        let Some(base) = self
            .builtins
            .get(&spec.type_id)
            .and_then(|s| s.params.iter().find(|p| p.index == index))
        else {
            return;
        };
        *slot = if units::canonical(*dim) == Some(ParamUnit::Ticks) {
            base.in_beats((self.current_bpm() / 60.) as f32)
                .expect("finite tempo and synced control")
        } else {
            base.clone()
        };
    }

    /// The engine value of parameter `param` of `spec` set to `value` (written
    /// as `written`), or `None` for `null`, which leaves the default. A number
    /// of another dimension, a name the parameter does not have and an index
    /// outside an enumeration are errors.
    fn device_param(
        &mut self,
        spec: &DeviceSpec,
        param: &ParamSpec,
        written: &str,
        value: &Value,
    ) -> Result<Option<f32>, String> {
        let unit = param.domain.storage;
        let valid = || units::valid_values(param);
        // A patch is called by its own name.
        let callee = spec
            .type_id
            .strip_prefix("patch.")
            .unwrap_or(&spec.type_id)
            .to_owned();
        let number = match value {
            Value::Null => return Ok(None),
            Value::Str(s) => {
                if let Some(index) = param.domain.labels.index(s) {
                    return Ok(Some(index));
                }
                if param.domain.labels.choices().is_empty() {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: callee.clone(),
                        name: written.to_owned(),
                        expected: unit.expected(),
                        found: "string",
                    });
                }
                return self.fail(EvalErrorKind::ParameterValue {
                    device: callee.clone(),
                    name: written.to_owned(),
                    found: format!("\"{s}\""),
                    valid: valid(),
                });
            }
            Value::Bool(b) if unit == units::ParamUnit::Scalar => f64::from(u8::from(*b)),
            Value::Num { value, dim, .. } => {
                match param
                    .domain
                    .to_storage(*value, units::canonical(*dim), None)
                {
                    Some(native) => native,
                    None => {
                        return self.fail(EvalErrorKind::ArgumentUnit {
                            callee: callee.clone(),
                            name: written.to_owned(),
                            expected: unit.expected(),
                            found: dim.label(),
                        });
                    }
                }
            }
            other => {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: callee.clone(),
                    name: written.to_owned(),
                    expected: unit.expected(),
                    found: other.type_name(),
                });
            }
        };
        if !units::discrete_value_ok(param, number) {
            return self.fail(EvalErrorKind::ParameterValue {
                device: callee.clone(),
                name: written.to_owned(),
                found: number.to_string(),
                valid: valid(),
            });
        }
        // A value outside a catalogue parameter's range would be clamped by
        // the engine, so `gain_db = 500dB` is a typo, not +24 dB. A patch
        // parameter's scale is a nominal knob range, not a limit: its values
        // are checked against the range its declared type can mean when the
        // patch instance is compiled (`muz_sema::compile_patch_instance`).
        let catalogued = self.builtins.contains_key(&spec.type_id);
        let bounds = match param.scale {
            _ if !catalogued => None,
            muz_types::ParamScale::Linear { min, max } => Some((min, max)),
            muz_types::ParamScale::LogHz { min_hz, max_hz } => Some((min_hz, max_hz)),
            muz_types::ParamScale::Decibel { min_db, max_db } => Some((min_db, max_db)),
            muz_types::ParamScale::Stepped { .. } | muz_types::ParamScale::Boolean => None,
        };
        if let Some((min, max)) = bounds
            && min <= max
            && !(f64::from(min) - 1e-6..=f64::from(max) + 1e-6).contains(&number)
        {
            // The bounds as written in the scale (`0.0005`), not their f32 expansion.
            let decimal = |x: f32| x.to_string().parse().unwrap_or(f64::from(x));
            return self.fail(EvalErrorKind::ArgumentRange {
                callee,
                name: written.to_owned(),
                value: number,
                min: decimal(min),
                max: decimal(max),
                unit: crate::perf_meta::ArgUnit::Plain,
            });
        }
        Ok(Some(number as f32))
    }

    /// A stereo position written as `name` on `callee`: a plain number from
    /// -1 (left) to 1 (right), or a percentage (`-100%`..`100%`). Another
    /// dimension, or a position outside that range, is an error, never a clamp.
    pub fn pan_value(&mut self, callee: &str, name: &str, value: &Value) -> Result<f32, String> {
        const EXPECTED: &str = "a pan position from -1 to 1 (or `%`)";
        let pan = match value {
            Value::Num {
                value,
                dim: DimHint::None | DimHint::Ratio,
                ..
            } => *value,
            Value::Num { dim, .. } => {
                return self.fail(EvalErrorKind::ArgumentUnit {
                    callee: callee.to_owned(),
                    name: name.to_owned(),
                    expected: EXPECTED,
                    found: dim.label(),
                });
            }
            other => {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: callee.to_owned(),
                    name: name.to_owned(),
                    expected: EXPECTED,
                    found: other.type_name(),
                });
            }
        };
        if !(-1.0..=1.0).contains(&pan) {
            return self.fail(EvalErrorKind::ArgumentRange {
                callee: callee.to_owned(),
                name: name.to_owned(),
                value: pan,
                min: -1.0,
                max: 1.0,
                unit: crate::perf_meta::ArgUnit::Plain,
            });
        }
        Ok(pan as f32)
    }

    /// `value` in `unit`, for a device option that is not itself a parameter
    /// (`decay`, `damping_hz`, `drive_db`, ...). `null` is `None`.
    fn option_in_unit(
        &mut self,
        callee: &str,
        written: &str,
        unit: units::ParamUnit,
        value: &Value,
    ) -> Result<Option<f64>, String> {
        match value {
            Value::Null => Ok(None),
            Value::Num { value, dim, .. } => match muz_types::ParamDomain::native(unit).to_storage(
                *value,
                units::canonical(*dim),
                None,
            ) {
                Some(native) => Ok(Some(native)),
                None => self.fail(EvalErrorKind::ArgumentUnit {
                    callee: callee.to_owned(),
                    name: written.to_owned(),
                    expected: unit.expected(),
                    found: dim.label(),
                }),
            },
            other => self.fail(EvalErrorKind::ArgumentType {
                callee: callee.to_owned(),
                name: written.to_owned(),
                expected: unit.expected(),
                found: other.type_name(),
            }),
        }
    }

    /// The value an `automate` endpoint sets parameter `param` of `spec` to,
    /// read in the parameter's unit like a device argument (`5ms` on an
    /// `_ms` parameter is 5, a level in dB on a frequency is an error), or
    /// through `alias` when the target was named in another unit.
    pub fn automation_value(
        &mut self,
        spec: &DeviceSpec,
        param: ParamIdx,
        written: &str,
        alias: Option<AutomationAlias>,
        value: &Value,
    ) -> Result<f32, String> {
        if let Some(alias) = alias {
            return match self.option_in_unit(&spec.type_id, written, alias.unit(), value)? {
                Some(x) => Ok(alias.apply(x) as f32),
                None => self.fail(EvalErrorKind::AutomationEndpoint { found: "null" }),
            };
        }
        let Some(param_spec) = spec.params.iter().find(|p| p.index == param).cloned() else {
            // A hosted plugin parameter resolved later: no unit to check.
            return match value.as_f64() {
                Some(v) => Ok(v as f32),
                None => self.fail(EvalErrorKind::AutomationEndpoint {
                    found: value.type_name(),
                }),
            };
        };
        match self.device_param(spec, &param_spec, written, value)? {
            Some(v) => Ok(v),
            None => self.fail(EvalErrorKind::AutomationEndpoint { found: "null" }),
        }
    }

    /// Reads `key` as a `vocal.synth` option; `false` when it is none.
    fn vocal_synth_option(
        &mut self,
        spec: &DeviceSpec,
        opts: &mut VocalSynthOptions,
        key: &str,
        value: &Value,
    ) -> Result<bool, String> {
        match apply_vocal_synth_kv(opts, key, value) {
            Ok(matched) => Ok(matched),
            Err(expected) => self.fail(EvalErrorKind::ArgumentType {
                callee: spec.type_id.clone(),
                name: key.to_owned(),
                expected,
                found: value.type_name(),
            }),
        }
    }

    /// Sets a `vocal.synth` parameter from an options record. A key that is
    /// neither a vocal option nor a parameter, or a value of the wrong kind,
    /// is an error.
    fn set_vocal_synth_param(
        &mut self,
        spec: &DeviceSpec,
        key: &str,
        value: &Value,
        param_values: &mut Vec<(ParamIdx, f32)>,
    ) -> Result<(), String> {
        let Some(pidx) = resolve_param_idx(spec, key) else {
            let mut valid: Vec<String> = VOCAL_SYNTH_OPTIONS
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            valid.extend(spec.params.iter().map(|p| p.id.clone()));
            return self.fail(EvalErrorKind::UnknownDeviceParameter {
                device: spec.type_id.clone(),
                name: key.to_owned(),
                valid,
            });
        };
        let param = spec
            .params
            .iter()
            .find(|p| p.index == pidx)
            .expect("resolved parameter exists");
        if let Some(f) = self.device_param(spec, param, key, value)? {
            set_param(param_values, pidx, f);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_device_kv(
        &mut self,
        spec: &mut DeviceSpec,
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
        // A value of the wrong kind is an error; `null` leaves the default.
        let mismatch = |expected: &'static str| EvalErrorKind::ArgumentType {
            callee: spec.type_id.clone(),
            name: k.to_owned(),
            expected,
            found: v.type_name(),
        };
        if matches!(v, Value::Null) && k != "voice_mode" {
            return Ok(());
        }
        if spec.type_id == "vocal.synth" {
            if matches!(k, "opts" | "synth_opts")
                && let Value::Record(rec) = v
            {
                let mut opts = vocal_opts.take().unwrap_or_default();
                for (rk, rv) in rec.iter() {
                    if !self.vocal_synth_option(spec, &mut opts, rk, rv)? {
                        self.set_vocal_synth_param(spec, rk, rv, param_values)?;
                    }
                }
                if !opts.is_empty() {
                    *vocal_opts = Some(opts);
                }
                return Ok(());
            }
            let mut opts = vocal_opts.take().unwrap_or_default();
            let matched = self.vocal_synth_option(spec, &mut opts, k, v)?;
            if !opts.is_empty() {
                *vocal_opts = Some(opts);
            }
            if matched {
                return Ok(());
            }
        }
        match k {
            "id" => {
                if !matches!(v, Value::Str(_)) {
                    return self.fail(mismatch("an id string"));
                }
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
                    *custom_id = Some(s.to_owned());
                }
            }
            "voice_mode" => {
                let solo = spec.type_id == muz_types::devices::param::synth_woodwind::TYPE_ID;
                *voice_mode = if matches!(v, Value::Null) {
                    solo.then_some(VoiceMode::MonoLegato)
                } else {
                    let Some(mode) = parse_voice_mode(v) else {
                        return self.fail(mismatch("`Poly`, `Mono`, `MonoLegato` or `PolyLegato`"));
                    };
                    if solo && !matches!(mode, VoiceMode::Mono | VoiceMode::MonoLegato) {
                        return self.fail(EvalErrorKind::ParameterValue {
                            device: spec.type_id.clone(),
                            name: k.to_owned(),
                            found: value_text(v),
                            valid: vec!["Mono".into(), "MonoLegato".into()],
                        });
                    }
                    Some(mode)
                };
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
                    _ => return self.fail(mismatch("a track, bus or part name")),
                }
            }
            "decay" | "decay_s" if spec.type_id == "fx.reverb" => {
                let unit = units::ParamUnit::Seconds;
                if let Some(seconds) = self.option_in_unit(&spec.type_id, k, unit, v)? {
                    let feedback = AutomationAlias::ReverbDecay.apply(seconds);
                    set_param(param_values, ParamIdx(0), feedback as f32);
                }
            }
            "damping_hz" if spec.type_id == "fx.reverb" => {
                let unit = units::ParamUnit::Hz;
                if let Some(hz) = self.option_in_unit(&spec.type_id, k, unit, v)? {
                    let pole = AutomationAlias::ReverbDamping.apply(hz);
                    set_param(param_values, ParamIdx(1), pole as f32);
                }
            }
            "drive_db" if spec.type_id == "fx.drive" => {
                let unit = units::ParamUnit::Db;
                if let Some(db) = self.option_in_unit(&spec.type_id, k, unit, v)? {
                    set_param(param_values, ParamIdx(0), 10_f64.powf(db / 20.) as f32);
                }
            }
            "up_ratio" if spec.type_id == "fx.comp" => {
                let unit = units::ParamUnit::Scalar;
                if let Some(ratio) = self.option_in_unit(&spec.type_id, k, unit, v)? {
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
            "release_ms" if spec.type_id == "sampler.zones" => {
                let unit = units::ParamUnit::Millis;
                if let Some(ms) = self.option_in_unit(&spec.type_id, k, unit, v)? {
                    set_param(param_values, ParamIdx(2), (ms * 0.001) as f32);
                }
            }
            "asset" | "sfz" | "path" => {
                if !matches!(v, Value::Str(_)) {
                    return self.fail(mismatch("a path string"));
                }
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
                _ => return self.fail(mismatch("an impulse response or a path string")),
            },
            other => {
                if let Some(pidx) = resolve_param_idx(spec, other) {
                    self.bind_time_unit(spec, pidx, v);
                    let param = spec
                        .params
                        .iter()
                        .find(|p| p.index == pidx)
                        .expect("resolved parameter exists");
                    // `null` leaves the parameter at its default.
                    if let Some(f) = self.device_param(spec, param, other, v)? {
                        set_param(param_values, pidx, f);
                    }
                } else if spec.type_id == "vocal.synth" {
                    let mut valid: Vec<String> = VOCAL_SYNTH_OPTIONS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    valid.push("opts".to_owned());
                    valid.extend(spec.params.iter().map(|p| p.id.clone()));
                    return self.fail(EvalErrorKind::UnknownDeviceParameter {
                        device: spec.type_id.clone(),
                        name: other.to_owned(),
                        valid,
                    });
                } else {
                    // Catalogue devices and patches alike: a name that is not a
                    // parameter is a mistake, never ignored.
                    return self.fail(EvalErrorKind::UnknownDeviceParameter {
                        device: spec.type_id.clone(),
                        name: other.to_owned(),
                        valid: spec.params.iter().map(|p| p.id.clone()).collect(),
                    });
                }
            }
        }
        Ok(())
    }

    fn build_rack_device(
        &mut self,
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

        // Branches: a device, a chain of devices, or a record with a chain and
        // its own level and pan. Anything else, and an instrument in a
        // branch, is an error instead of an empty or dropped branch.
        let mut branches = Vec::new();
        let mut sub_node_id = 1u32;
        let Value::List(bs) = branches_val else {
            return self.fail(EvalErrorKind::ArgumentType {
                callee: "fx.rack".to_owned(),
                name: "branches".to_owned(),
                expected: "a list of branches",
                found: branches_val.type_name(),
            });
        };
        for (bi, b) in bs.iter().enumerate() {
            let (chain, gain_db, pan) = match b {
                Value::Device(_) => (vec![b.clone()], 0.0, 0.0),
                Value::List(chain) => (chain.as_slice().to_vec(), 0.0, 0.0),
                Value::Record(r) => {
                    const BRANCH_FIELDS: &[&str] = &["devices", "chain", "gain_db", "gain", "pan"];
                    if let Some(key) = r.keys().find(|k| !BRANCH_FIELDS.contains(&k.as_str())) {
                        return self.fail(EvalErrorKind::UnknownArgument {
                            callee: format!("fx.rack branch {bi}"),
                            name: key.clone(),
                            accepted: BRANCH_FIELDS.iter().map(|s| (*s).to_owned()).collect(),
                        });
                    }
                    let callee = format!("fx.rack branch {bi}");
                    let gain_db = match r.get("gain_db").or_else(|| r.get("gain")) {
                        Some(v) => {
                            self.option_in_unit(&callee, "gain_db", units::ParamUnit::Db, v)?
                        }
                        None => None,
                    };
                    let pan = match r.get("pan") {
                        Some(v) => Some(f64::from(self.pan_value(&callee, "pan", v)?)),
                        None => None,
                    };
                    let chain = match r.get("devices").or_else(|| r.get("chain")) {
                        Some(Value::List(xs)) => xs.as_slice().to_vec(),
                        Some(d @ Value::Device(_)) => vec![d.clone()],
                        other => {
                            return self.fail(EvalErrorKind::ArgumentType {
                                callee,
                                name: "devices".to_owned(),
                                expected: "a device or a list of devices",
                                found: other.map_or("nothing", Value::type_name),
                            });
                        }
                    };
                    (
                        chain,
                        gain_db.unwrap_or(0.0) as f32,
                        pan.unwrap_or(0.0) as f32,
                    )
                }
                other => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: "fx.rack".to_owned(),
                        name: format!("branches[{bi}]"),
                        expected: "a device, a list of devices or a branch record",
                        found: other.type_name(),
                    });
                }
            };
            let mut flat = Vec::new();
            flatten_rack_chain(&chain, &mut flat);
            let mut devices = Vec::with_capacity(flat.len());
            for (di, item) in flat.into_iter().enumerate() {
                let Value::Device(d) = item else {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: format!("fx.rack branch {bi}"),
                        name: format!("device {di}"),
                        expected: "a device",
                        found: item.type_name(),
                    });
                };
                self.check_device_role(&d, DeviceRole::Effect)?;
                let nid = NodeId(sub_node_id);
                sub_node_id += 1;
                // The device's short name (its `id`, or the type's) is its
                // path inside the rack: `automate <track>.<name>.<param>`.
                let path = d.short_name.clone();
                let (inst, _) = (*d).clone().into_instance(nid, path);
                devices.push(inst);
            }
            branches.push(RackBranchSpec {
                devices,
                gain_db,
                pan,
            });
        }

        // Modulations: the source must be a known shape and the target an
        // existing parameter of an existing branch device.
        let mut modulations = Vec::new();
        let Value::List(ms) = mods_val else {
            return self.fail(EvalErrorKind::ArgumentType {
                callee: "fx.rack".to_owned(),
                name: "mods".to_owned(),
                expected: "a list of modulation records",
                found: mods_val.type_name(),
            });
        };
        const MOD_FIELDS: &[&str] = &[
            "source",
            "target",
            "base",
            "base_value",
            "rate_hz",
            "rate",
            "depth",
            "phase",
            "attack_ms",
            "attack",
            "release_ms",
            "release",
        ];
        const SOURCES: &[(&str, RackModSource)] = &[
            ("lfo_sine", RackModSource::LfoSine),
            ("sine", RackModSource::LfoSine),
            ("lfo_triangle", RackModSource::LfoTriangle),
            ("triangle", RackModSource::LfoTriangle),
            ("tri", RackModSource::LfoTriangle),
            ("lfo_saw", RackModSource::LfoSaw),
            ("saw", RackModSource::LfoSaw),
            ("lfo_square", RackModSource::LfoSquare),
            ("square", RackModSource::LfoSquare),
            ("envelope_follower", RackModSource::EnvelopeFollower),
            ("env", RackModSource::EnvelopeFollower),
            ("follower", RackModSource::EnvelopeFollower),
        ];
        for (mi, m) in ms.iter().enumerate() {
            let callee = format!("fx.rack mod {mi}");
            let Value::Record(r) = m else {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: "fx.rack".to_owned(),
                    name: format!("mods[{mi}]"),
                    expected: "a modulation record",
                    found: m.type_name(),
                });
            };
            if let Some(key) = r.keys().find(|k| !MOD_FIELDS.contains(&k.as_str())) {
                return self.fail(EvalErrorKind::UnknownArgument {
                    callee,
                    name: key.clone(),
                    accepted: MOD_FIELDS.iter().map(|s| (*s).to_owned()).collect(),
                });
            }
            let source = match r.get("source") {
                None | Some(Value::Null) => RackModSource::LfoSine,
                Some(Value::Str(s)) => {
                    match SOURCES.iter().find(|(n, _)| n.eq_ignore_ascii_case(s)) {
                        Some((_, src)) => *src,
                        None => {
                            return self.fail(EvalErrorKind::ParameterValue {
                                device: callee,
                                name: "source".to_owned(),
                                found: format!("\"{s}\""),
                                valid: SOURCES.iter().map(|(n, _)| (*n).to_owned()).collect(),
                            });
                        }
                    }
                }
                Some(other) => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee,
                        name: "source".to_owned(),
                        expected: "a modulation source name",
                        found: other.type_name(),
                    });
                }
            };
            let target = match r.get("target") {
                Some(Value::Str(s)) => {
                    let parts: Vec<&str> = s.splitn(3, '.').collect();
                    match parts.as_slice() {
                        [b, d, p] => match (b.parse::<u16>(), d.parse::<u16>()) {
                            (Ok(b), Ok(d)) => Some((b, d, (*p).to_owned())),
                            _ => None,
                        },
                        _ => None,
                    }
                }
                Some(Value::Record(tr)) => {
                    match (
                        tr.get("branch").and_then(Value::as_f64),
                        tr.get("device").and_then(Value::as_f64),
                        tr.get("param").and_then(Value::as_str),
                    ) {
                        (Some(b), Some(d), Some(p)) if b >= 0.0 && d >= 0.0 => {
                            Some((b as u16, d as u16, p.to_owned()))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            // The parameter, its canonical id (the kernel matches ids, not
            // aliases) and the unit its base and depth are written in. Device
            // index 65535 addresses the branch's own mix controls.
            let resolved = target.as_ref().and_then(|(b, d, p)| {
                let branch = branches.get(usize::from(*b))?;
                if *d == u16::MAX {
                    let i = ["gain_db", "pan", "mute", "invert"]
                        .iter()
                        .position(|n| n == p)?;
                    let unit = if i == 0 {
                        units::ParamUnit::Db
                    } else {
                        units::ParamUnit::Scalar
                    };
                    return Some((ParamIdx(i as u16), p.clone(), unit));
                }
                let dev = branch.devices.get(usize::from(*d))?;
                let idx = resolve_param_idx(&dev.spec, p)?;
                // A parameter fixed when the device is built cannot be modulated.
                let ps = dev
                    .spec
                    .params
                    .iter()
                    .find(|x| x.index == idx && x.automatable)?;
                Some((idx, ps.id.clone(), ps.domain.storage))
            });
            let (Some((branch_index, device_index, _)), Some((param, param_id, target_unit))) =
                (target, resolved)
            else {
                let valid = branches
                    .iter()
                    .enumerate()
                    .flat_map(|(b, br)| {
                        br.devices.iter().enumerate().flat_map(move |(d, dev)| {
                            dev.spec
                                .params
                                .iter()
                                .filter(|p| p.automatable)
                                .map(move |p| format!("{b}.{d}.{}", p.id))
                        })
                    })
                    .collect();
                let found = match r.get("target") {
                    Some(Value::Str(s)) => format!("\"{s}\""),
                    Some(other) => format!("a {}", other.type_name()),
                    None => "nothing".to_owned(),
                };
                return self.fail(EvalErrorKind::ParameterValue {
                    device: callee,
                    name: "target".to_owned(),
                    found,
                    valid,
                });
            };
            let scalar = units::ParamUnit::Scalar;
            let read = |me: &mut Self,
                        names: [&str; 2],
                        unit: units::ParamUnit,
                        default: f64|
             -> Result<f32, String> {
                match r.get(names[0]).or_else(|| r.get(names[1])) {
                    Some(v) => Ok(me
                        .option_in_unit(&callee, names[0], unit, v)?
                        .unwrap_or(default) as f32),
                    None => Ok(default as f32),
                }
            };
            let base_value = read(self, ["base", "base_value"], target_unit, 0.0)?;
            let rate_hz = read(self, ["rate_hz", "rate"], units::ParamUnit::Hz, 1.0)?;
            let depth = read(self, ["depth", "depth"], target_unit, 0.5)?;
            let phase = read(self, ["phase", "phase"], scalar, 0.0)?;
            let attack_ms = read(
                self,
                ["attack_ms", "attack"],
                units::ParamUnit::Millis,
                10.0,
            )?;
            let release_ms = read(
                self,
                ["release_ms", "release"],
                units::ParamUnit::Millis,
                80.0,
            )?;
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

        base.extra
            .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
            .rack = Some(RackSpec {
            branches,
            modulations,
        });
        Ok(base)
    }

    /// The `pan` and `pan_bias` of a kit pad record, each checked like a track's.
    fn check_kit_pad_pan(&mut self, pad: &str, val: &Value) -> Result<(), String> {
        if let Value::Record(r) = val {
            for name in ["pan", "pan_bias"] {
                if let Some(pan) = r.get(name) {
                    self.pan_value(&format!("kit pad {pad}"), name, pan)?;
                }
            }
        }
        Ok(())
    }

    fn build_kit_device(
        &mut self,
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
                    self.check_kit_pad_pan(name, val)?;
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
                        self.check_kit_pad_pan(&vname, val)?;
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
        &mut self,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        let mut merged = named;
        let mut opts_rec = BTreeMap::new();
        let mut path_str = None;
        for (i, v) in pos.into_iter().enumerate() {
            match v {
                Value::Str(s) if path_str.is_none() => path_str = Some(s),
                Value::Record(r) => {
                    for (k, rv) in r.iter() {
                        opts_rec.insert(k.clone(), rv.clone());
                    }
                }
                // A second path or a number used to be dropped silently.
                other => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: "sampler.sfz".to_owned(),
                        name: format!("argument {}", i + 1),
                        expected: "a single `.sfz` path string or an options record",
                        found: other.type_name(),
                    });
                }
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
                sfz_opts.defines.insert(k.clone(), sfz_define_text(v));
            }
        }
        if let Some(Value::Record(ovs)) = merged
            .get("source_overlays")
            .or_else(|| merged.get("overlays"))
        {
            has_opts = true;
            for (k, v) in ovs.iter() {
                sfz_opts
                    .source_overlays
                    .insert(k.clone(), sfz_define_text(v));
            }
        }
        if let Some(Value::Record(arts)) = merged.get("articulations") {
            has_opts = true;
            for (k, v) in arts.iter() {
                match v {
                    Value::Num { value, .. } => {
                        sfz_opts.articulations.insert(
                            k.clone(),
                            (Some(value.round().clamp(0.0, 127.0) as u8), Vec::new()),
                        );
                    }
                    Value::Record(ar) => {
                        let key = ar
                            .get("key")
                            .and_then(Value::as_pitch_midi)
                            .map(|m| m.round().clamp(0.0, 127.0) as u8);
                        let mut ccs = Vec::new();
                        if let Some(Value::List(xs)) = ar.get("cc") {
                            for x in xs.iter() {
                                if let Value::List(pair) = x
                                    && pair.len() >= 2
                                    && let (Some(c), Some(val)) =
                                        (pair[0].as_f64(), pair[1].as_f64())
                                {
                                    ccs.push((
                                        c.clamp(0.0, 127.0) as u8,
                                        val.clamp(0.0, 127.0) as u8,
                                    ));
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
        &mut self,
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
        let Value::List(xs) = zones_val else {
            return self.fail(EvalErrorKind::ArgumentType {
                callee: "sampler.zones".to_owned(),
                name: "zones".to_owned(),
                expected: "a list of zone records",
                found: zones_val.type_name(),
            });
        };
        // An entry that is not a zone, a misspelled zone field or a zone
        // without a sample would silence its keys (or the whole instrument).
        for (index, x) in xs.iter().enumerate() {
            let Value::Record(r) = x else {
                return self.fail(EvalErrorKind::ArgumentType {
                    callee: "sampler.zones".to_owned(),
                    name: format!("zones[{index}]"),
                    expected: "a zone record",
                    found: x.type_name(),
                });
            };
            if let Some(key) = r.keys().find(|k| !ZONE_FIELDS.contains(&k.as_str())) {
                return self.fail(EvalErrorKind::UnknownArgument {
                    callee: format!("sampler.zones zone {index}"),
                    name: key.clone(),
                    accepted: ZONE_FIELDS.iter().map(|s| (*s).to_owned()).collect(),
                });
            }
            match r.get("path") {
                Some(Value::Str(s)) if !s.trim().is_empty() => {}
                None | Some(Value::Null | Value::Str(_)) => {
                    return self.fail(EvalErrorKind::ZoneWithoutPath { index });
                }
                Some(other) => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: format!("sampler.zones zone {index}"),
                        name: "path".to_owned(),
                        expected: "a sample path string",
                        found: other.type_name(),
                    });
                }
            }
            if let Some(pan) = r.get("pan")
                && !matches!(pan, Value::Null)
            {
                self.pan_value(&format!("sampler.zones zone {index}"), "pan", pan)?;
            }
            zones.push(record_to_sample_zone(r));
        }
        base.extra
            .get_or_insert_with(|| Box::new(DeviceExtraSpec::default()))
            .zones = zones;
        Ok(base)
    }

    /// A hosted plugin: `plugin("<bundle id>", { ... })`. Every option is
    /// checked for its name and kind; a misspelled option, a value of the
    /// wrong kind or a stray positional argument is an error, not ignored.
    fn build_plugin_device(
        &mut self,
        callee: &str,
        pos: Vec<Value>,
        named: BTreeMap<String, Value>,
    ) -> Result<DeviceVal, String> {
        const OPTIONS: &[&str] = &[
            "id",
            "alias",
            "state",
            "state_nih_json",
            "offline",
            "legato_notes",
            "glide_mode",
            "bend_range",
            "keyswitch_mode",
            "params",
            "voice_mode",
            "sidechain",
        ];
        let mut merged = named;
        let mut bundle_id = None;
        for (i, v) in pos.into_iter().enumerate() {
            match v {
                Value::Str(s) if bundle_id.is_none() && i == 0 => bundle_id = Some(s),
                Value::Record(r) => {
                    for (k, rv) in r.iter() {
                        merged.entry(k.clone()).or_insert_with(|| rv.clone());
                    }
                }
                other => {
                    return self.fail(EvalErrorKind::ArgumentType {
                        callee: callee.to_owned(),
                        name: format!("argument {}", i + 1),
                        expected: "a bundle id followed by an options record",
                        found: other.type_name(),
                    });
                }
            }
        }
        // `p<id>` keys set CLAP parameters by number.
        let is_clap_param = |k: &str| {
            k.strip_prefix('p')
                .is_some_and(|s| s.parse::<u32>().is_ok())
        };
        if let Some(unknown) = merged
            .keys()
            .find(|k| !OPTIONS.contains(&k.as_str()) && !is_clap_param(k))
        {
            return self.fail(EvalErrorKind::UnknownArgument {
                callee: callee.to_owned(),
                name: unknown.clone(),
                accepted: OPTIONS.iter().map(|o| (*o).to_owned()).collect(),
            });
        }
        let wrong = |name: &str, expected: &'static str, v: &Value| EvalErrorKind::ArgumentType {
            callee: callee.to_owned(),
            name: name.to_owned(),
            expected,
            found: v.type_name(),
        };
        // `null` and "" leave an option unset.
        let text = |this: &mut Self, key: &str| -> Result<Option<String>, String> {
            match merged.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Str(s)) => Ok(Some(s.clone()).filter(|s| !s.is_empty())),
                Some(other) => this.fail(wrong(key, "a string", other)),
            }
        };
        let id_opt = text(self, "id")?;
        let alias = text(self, "alias")?;
        let state = text(self, "state")?;
        let state_nih_json = text(self, "state_nih_json")?;
        let glide_mode = text(self, "glide_mode")?;
        let keyswitch_mode = text(self, "keyswitch_mode")?;
        let flag = |this: &mut Self, key: &str| -> Result<Option<bool>, String> {
            match merged.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Bool(b)) => Ok(Some(*b)),
                Some(other) => this.fail(wrong(key, "`true` or `false`", other)),
            }
        };
        let offline = flag(self, "offline")?;
        let legato_notes = flag(self, "legato_notes")?;

        let has_positional_bundle = bundle_id.is_some();
        let Some(id) = bundle_id.or_else(|| id_opt.clone()) else {
            return self.fail(EvalErrorKind::MissingArgument {
                callee: callee.to_owned(),
                name: "bundle id".to_owned(),
            });
        };
        let short_name = if has_positional_bundle {
            id_opt
                .or_else(|| alias.clone())
                .unwrap_or_else(|| id.clone())
        } else {
            alias.unwrap_or_else(|| id.clone())
        };

        let mut extra = DeviceExtraSpec {
            plugin_state_path: state,
            plugin_state_nih_json: state_nih_json,
            ..DeviceExtraSpec::default()
        };
        if let Some(b) = offline {
            extra.offline_render = b;
        }
        if let Some(b) = legato_notes {
            extra.plugin_legato_notes = b;
        } else if let Some(mode) = glide_mode {
            extra.plugin_legato_notes = matches!(
                mode.to_ascii_lowercase().as_str(),
                "legato" | "note" | "note_on" | "retrigger"
            );
        }
        match merged.get("bend_range") {
            None | Some(Value::Null) => {}
            Some(Value::Num { value, .. }) if value.is_finite() => {
                let s = *value as f32;
                extra.plugin_bend_range = Some((s, s));
            }
            Some(Value::Record(r)) => {
                if let Some(k) = r.keys().find(|k| !matches!(k.as_str(), "up" | "down")) {
                    return self.fail(EvalErrorKind::UnknownArgument {
                        callee: format!("{callee} bend_range"),
                        name: k.clone(),
                        accepted: vec!["up".to_owned(), "down".to_owned()],
                    });
                }
                let semitones = |key: &str| match r.get(key) {
                    None | Some(Value::Null) => Ok(None),
                    Some(Value::Num { value, .. }) if value.is_finite() => Ok(Some(*value as f32)),
                    Some(other) => Err(wrong(key, "a number of semitones", other)),
                };
                let (up, down) = (semitones("up"), semitones("down"));
                let up = match up {
                    Ok(v) => v.unwrap_or(2.0),
                    Err(kind) => return self.fail(kind),
                };
                let down = match down {
                    Ok(v) => v.unwrap_or(up),
                    Err(kind) => return self.fail(kind),
                };
                extra.plugin_bend_range = Some((up, down));
            }
            Some(other) => {
                let kind = wrong(
                    "bend_range",
                    "a number of semitones or `{ up, down }`",
                    other,
                );
                return self.fail(kind);
            }
        }
        extra.plugin_keyswitch_mode = keyswitch_mode.map(|ks| ks.to_ascii_lowercase());
        let param_value = |this: &mut Self, key: &str, v: &Value| -> Result<f64, String> {
            match v {
                Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
                Value::Num { value, .. } if value.is_finite() => Ok(*value),
                other => this.fail(wrong(key, "a number or `true`/`false`", other)),
            }
        };
        match merged.get("params") {
            None | Some(Value::Null) => {}
            Some(Value::Record(params)) => {
                for (k, v) in params.iter() {
                    let f = param_value(self, k, v)?;
                    if let Some(pid) = k.strip_prefix('p').and_then(|s| s.parse::<u32>().ok()) {
                        extra.clap_param_values.push((pid, f));
                    } else {
                        extra.plugin_named_params.push((k.clone(), f));
                    }
                }
            }
            Some(other) => {
                return self.fail(wrong("params", "a record of parameter values", other));
            }
        }
        // Also accept direct `p<u32>` named keys in top-level record
        for (k, v) in &merged {
            if let Some(pid) = k.strip_prefix('p').and_then(|s| s.parse::<u32>().ok()) {
                let f = param_value(self, k, v)?;
                extra.clap_param_values.push((pid, f));
            }
        }
        let voice_mode = match merged.get("voice_mode") {
            None | Some(Value::Null) => None,
            Some(v) => match parse_voice_mode(v) {
                Some(m) => Some(m),
                None => {
                    return self.fail(wrong(
                        "voice_mode",
                        "`Poly`, `Mono`, `MonoLegato` or `PolyLegato`",
                        v,
                    ));
                }
            },
        };
        let sidechain = match merged.get("sidechain") {
            None | Some(Value::Null) => None,
            Some(Value::SendAt { target, gain_db }) => Some((target.clone(), *gain_db)),
            Some(Value::Str(s)) if !s.is_empty() => Some((s.clone(), 0.0)),
            Some(other) => {
                return self.fail(wrong("sidechain", "a track, bus or part name", other));
            }
        };

        let spec = DeviceSpec {
            type_id: format!("plugin.{id}"),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 2,
            audio_out_channels: 2,
            sidechain_in_channels: if sidechain.is_some() { 2 } else { 0 },
            params: Vec::new(),
            supports_exact_checkpoint: false,
        };
        Ok(DeviceVal {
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
        })
    }

    /// Evaluates a first-class `score { ... }` expression into a `Value::Pattern`.
    pub fn eval_score_block(
        &mut self,
        score: &ScoreBlock,
        locals: &Scope,
    ) -> Result<Value, String> {
        let mut frame = ScoreFrame::value();
        let mut pat = self.eval_score_block_framed(score, locals, &mut frame)?;
        pat.notation = NotationSource::score(std::mem::take(&mut frame.bars), &pat);
        Ok(Value::pattern(pat))
    }

    /// Reads `score { ... }` notation into a pattern. This is the one lowering
    /// of score notation, shared by part blocks and pattern values; `frame`
    /// says which (see [`crate::score_lower`]).
    pub fn eval_score_block_framed(
        &mut self,
        score: &ScoreBlock,
        locals: &Scope,
        frame: &mut ScoreFrame,
    ) -> Result<PatternVal, String> {
        let mut cursor: i64 = 0;
        let mut durations = Durations::default();
        let mut current_vel: f32 = 0.80;
        let mut notes: Vec<PatternNote> = Vec::new();
        let mut gestures: Vec<ScoreGesture> = Vec::new();
        // A spliced pattern's modifiers stay with its own notes.
        let mut scopes = Vec::new();
        let mut in_slur = false;

        let mut bar_number = 0usize;
        // Grace notes waiting for the note or chord they lead into.
        let mut graces: Vec<(&[GlidingPitch], Vec<EvalNoteAnn>, bool)> = Vec::new();
        // An open `@<` / `@>`: where it starts, its starting level, and the first
        // note it reaches.
        let mut hairpin: Option<(i64, f32, usize)> = None;
        for seg in &score.segments {
            for pass in 1..=seg.repeat.max(1) {
                // The ending in force: from its marker to the next one or the
                // end of the segment, its bars play only on its passes.
                let mut ending: Option<&muz_syntax::Ending> = None;
                for bar in &seg.bars {
                    if let Some(e) = &bar.ending {
                        ending = Some(e);
                    }
                    if ending.is_some_and(|e| !e.passes.contains(&pass)) {
                        continue;
                    }
                    bar_number += 1;
                    let bar_start = cursor;
                    let (meter, bar_ticks) = frame.grid.bar_at(bar_start, self.default_meter);
                    durations.restart();
                    let mut literal_bar = true;
                    for item in &bar.items {
                        let (pitches, duration, annotations, slur_start, slur_end, grace) =
                            match item {
                                ScoreItem::Note {
                                    pitch,
                                    duration,
                                    annotations,
                                    slur_start,
                                    slur_end,
                                    grace,
                                    ..
                                } => (
                                    std::slice::from_ref(pitch),
                                    duration,
                                    annotations,
                                    *slur_start,
                                    *slur_end,
                                    *grace,
                                ),
                                ScoreItem::Chord {
                                    pitches,
                                    duration,
                                    annotations,
                                    slur_start,
                                    slur_end,
                                    grace,
                                    ..
                                } => (
                                    pitches.as_slice(),
                                    duration,
                                    annotations,
                                    *slur_start,
                                    *slur_end,
                                    *grace,
                                ),
                                ScoreItem::Rest { duration, .. } => {
                                    self.flush_graces(&mut graces, cursor, None, &mut notes);
                                    cursor += self.rhythm_result(durations.next(*duration))?;
                                    in_slur = false;
                                    continue;
                                }
                                ScoreItem::Interpolation { .. } => {
                                    self.flush_graces(&mut graces, cursor, None, &mut notes);
                                    (&[][..], &None, &Vec::new(), false, false, false)
                                }
                            };
                        match item {
                            ScoreItem::Note { .. } | ScoreItem::Chord { .. } => {
                                let ann = self.eval_note_annotations(
                                    annotations,
                                    current_vel,
                                    locals,
                                    frame,
                                )?;
                                let mut tone_anns = Vec::with_capacity(pitches.len());
                                for gp in pitches {
                                    let mut per = ann.clone();
                                    if !gp.annotations.is_empty() {
                                        self.apply_note_annotations(
                                            &mut per,
                                            &gp.annotations,
                                            locals,
                                            frame,
                                        )?;
                                    }
                                    tone_anns.push(per);
                                }
                                if grace {
                                    // A grace note takes no time and leaves the
                                    // running duration and level alone.
                                    graces.push((pitches, tone_anns, in_slur || slur_start));
                                    if slur_start {
                                        in_slur = true;
                                    }
                                    if slur_end {
                                        in_slur = false;
                                    }
                                    continue;
                                }
                                let current_dur = self.rhythm_result(durations.next(*duration))?;
                                if ann.level_set
                                    && let Some((start_at, start_vel, first)) = hairpin.take()
                                {
                                    apply_hairpin(
                                        &mut notes[first..],
                                        (start_at, start_vel),
                                        (cursor, ann.vel),
                                    );
                                }
                                current_vel = ann.vel;
                                let stolen = self.flush_graces(
                                    &mut graces,
                                    cursor,
                                    Some(current_dur),
                                    &mut notes,
                                );
                                self.push_gliding_pattern_notes(
                                    pitches,
                                    cursor + stolen,
                                    current_dur - stolen,
                                    &tone_anns,
                                    in_slur,
                                    &mut notes,
                                );
                                if ann.hairpin.is_some() {
                                    hairpin = Some((cursor, ann.vel, notes.len()));
                                }
                                if slur_start {
                                    in_slur = true;
                                }
                                if slur_end {
                                    in_slur = false;
                                }
                                cursor += current_dur;
                            }
                            ScoreItem::Rest { .. } => {}
                            ScoreItem::Interpolation { expr, .. } => {
                                literal_bar = false;
                                let val = match self.eval_expr(expr, locals) {
                                    Ok(val) => val,
                                    Err(msg) => {
                                        self.score_eval_issue(frame, expr.span, msg)?;
                                        continue;
                                    }
                                };
                                let pitches: Option<Vec<_>> = match &val {
                                    Value::Num { value, .. } => {
                                        Some(vec![(*value, val.number_source())])
                                    }
                                    Value::List(xs) => xs
                                        .iter()
                                        .map(|x| Some((x.as_pitch_midi()?, x.number_source())))
                                        .collect(),
                                    _ => None,
                                };
                                if let Value::Pattern(p) = val {
                                    let base_vg = self.alloc_group();
                                    for mut n in p.notes_scoped_into(&mut scopes, None) {
                                        n.record_call(&self.current_module, expr.span);
                                        n.at_ticks += cursor;
                                        n.voicing_group = base_vg.wrapping_add(n.voicing_group);
                                        notes.push(n);
                                    }
                                    for mut g in p.gestures.iter().cloned() {
                                        shift_gesture_mut(&mut g, cursor);
                                        gestures.push(g);
                                    }
                                    cursor += p.span_ticks;
                                    durations.restart();
                                } else if let Some(pitches) = pitches {
                                    let current_dur = self.rhythm_result(durations.next(None))?;
                                    let vg = self.alloc_group();
                                    for (m, pitch_source) in pitches {
                                        notes.push(PatternNote {
                                            calls: CallSites {
                                                pitch_source,
                                                ..Default::default()
                                            },
                                            source: Some(NoteSource {
                                                file: self.current_module.clone(),
                                                span: expr.span,
                                            }),
                                            at_ticks: cursor,
                                            dur_ticks: current_dur,
                                            pitch: PitchSpec::Midi(m),
                                            velocity: current_vel,
                                            gate: DEFAULT_GATE,
                                            vocal: VocalNoteMeta::default(),
                                            tags: Vec::new(),
                                            articulation: String::new(),
                                            articulation_span: None,
                                            glide_s: 0.0,
                                            slur: in_slur,
                                            tie: false,
                                            express: BTreeMap::new(),
                                            meta: BTreeMap::new(),
                                            cc: Vec::new(),
                                            bend: None,
                                            ks: None,
                                            voicing_group: vg,
                                            scope: None,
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
                    let length = cursor - bar_start;
                    let literal = literal_bar.then_some(length);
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
                    frame.bars.push((bar_start, cursor - bar_start));
                    let expected_end = bar_start + bar_ticks;
                    if cursor < expected_end && !other_meter {
                        cursor = expected_end;
                    }
                }
            }
        }
        self.flush_graces(&mut graces, cursor, None, &mut notes);

        Ok(PatternVal {
            notes,
            span_ticks: cursor,
            gestures,
            modifiers: Vec::new(),
            scopes,
            notation: Default::default(),
        })
    }

    /// Sounds the grace notes waiting in `graces` from `at` on, each
    /// [`GRACE_TICKS`] long, and returns the time they take from the note they
    /// lead into (`room` long; `None` when nothing follows them). Together they
    /// take at most half of that note.
    fn flush_graces(
        &mut self,
        graces: &mut Vec<(&[GlidingPitch], Vec<EvalNoteAnn>, bool)>,
        at: i64,
        room: Option<i64>,
        notes: &mut Vec<PatternNote>,
    ) -> i64 {
        if graces.is_empty() {
            return 0;
        }
        let k = graces.len() as i64;
        let each = match room {
            Some(room) => GRACE_TICKS.min(room / (2 * k)).max(1),
            None => GRACE_TICKS,
        };
        for (i, (pitches, tone_anns, slur)) in graces.drain(..).enumerate() {
            let first = notes.len();
            self.push_gliding_pattern_notes(
                pitches,
                at + i as i64 * each,
                each,
                &tone_anns,
                slur,
                notes,
            );
            for n in &mut notes[first..] {
                n.tags.push(GRACE_TAG.to_owned());
            }
        }
        if room.is_some() { each * k } else { 0 }
    }

    /// Evaluates a first-class `drums { ... }` expression into a pattern. Its
    /// bars have the default meter until it is placed (see [`NotationSource`]).
    pub fn eval_drums_block(
        &mut self,
        drums: &DrumsBlock,
        locals: &Scope,
    ) -> Result<PatternVal, String> {
        let mut frame = ScoreFrame::value();
        let mut pat = self.eval_drums_block_framed(drums, locals, &mut frame)?;
        let blocks = vec![(
            Rc::new(drums.clone()),
            self.current_module.clone(),
            locals.clone(),
        )];
        pat.notation = NotationSource::drums(blocks, std::mem::take(&mut frame.bars), &pat);
        Ok(pat)
    }

    /// `pat` laid out in the bars `part` has from `start` on (see
    /// [`NotationSource`]). Keeps the value's modifiers.
    pub fn relayout_at(
        &mut self,
        pat: &PatternVal,
        spine: &FormSpine,
        part: &str,
        start: ScoreTick,
    ) -> Relayout {
        let Some(bars) = pat.notation.bars() else {
            return Relayout::Same;
        };
        let grid = BarGrid::Placed {
            spine,
            part,
            start,
            fallback: self.default_meter,
        };
        let drums = pat
            .notation
            .0
            .as_ref()
            .is_some_and(|n| !n.blocks.is_empty());
        // Where each bar starts in the place: a score bar keeps its music and is
        // padded to the bar it starts in; a drum bar takes that bar's length.
        let mut placed = Vec::with_capacity(bars.len());
        let mut at = 0;
        let mut first_moved = None;
        // A bar already too long for the meter it was written in was reported
        // where the value was written.
        const TOLERANCE: i64 = 64;
        let written_bar = self.default_meter.bar_ticks().0;
        let mut overfull = None;
        for (k, &(default_start, len)) in bars.iter().enumerate() {
            let (meter, bar_ticks) = grid.bar_at(at, self.default_meter);
            let moved = if drums {
                bar_ticks != len
            } else {
                at != default_start
            };
            if moved && first_moved.is_none() {
                first_moved = Some(k);
            }
            if !drums
                && overfull.is_none()
                && len > bar_ticks + TOLERANCE
                && len <= written_bar + TOLERANCE
            {
                overfull = Some(OverfullBar {
                    bar: k as u32 + 1,
                    length: len,
                    meter,
                    holds: bar_ticks,
                });
            }
            placed.push(at);
            at += if drums { bar_ticks } else { len.max(bar_ticks) };
        }
        let written_span = pat
            .notation
            .0
            .as_ref()
            .map_or(pat.span_ticks, |n| n.span_ticks);
        let end_moved = !bars.is_empty() && at != written_span;
        let Some(first) = first_moved.or(end_moved.then_some(bars.len().saturating_sub(1))) else {
            // Every bar starts where it was written, but one runs over its bar.
            return match overfull {
                Some(_) => Relayout::Relaid {
                    pattern: pat.clone(),
                    overfull,
                },
                None => Relayout::Same,
            };
        };
        let misaligned = Relayout::Misaligned {
            bar: first as u32 + 1,
        };
        let Some(source) = pat.notation.intact(pat) else {
            return misaligned;
        };
        if !drums {
            // Each note and control moves with the bar it starts in.
            let delta = |tick: i64| {
                let k = bars.partition_point(|b| b.0 <= tick).saturating_sub(1);
                placed[k] - bars[k].0
            };
            let mut out = pat.clone();
            for n in &mut out.notes {
                n.at_ticks += delta(n.at_ticks);
            }
            for g in &mut out.gestures {
                g.shift(delta(g.start().0));
            }
            out.span_ticks = at;
            out.notation = NotationSource::default();
            return Relayout::Relaid {
                pattern: out,
                overfull,
            };
        }
        // The blocks are read again without the modifier scopes of combined values.
        if !pat.scopes.is_empty() {
            return misaligned;
        }
        let blocks = source.blocks.clone();
        let mut notes = Vec::new();
        let mut offset = 0;
        for (block, module, locals) in &blocks {
            let grid = BarGrid::Placed {
                spine,
                part,
                start: ScoreTick(start.0 + offset),
                fallback: self.default_meter,
            };
            let mut frame = ScoreFrame::placed(grid);
            let prev = std::mem::replace(&mut self.current_module, module.clone());
            let read = self.eval_drums_block_framed(block, locals, &mut frame);
            self.current_module = prev;
            // The value was read once already, so its lanes are known; a block
            // that now fails cannot be laid out again.
            let Some(read) = read.ok().filter(|_| frame.issues.is_empty()) else {
                return misaligned;
            };
            notes.extend(read.notes.into_iter().map(|mut n| {
                n.at_ticks += offset;
                n
            }));
            offset += read.span_ticks;
        }
        // Reading the same drum steps in a new meter changes their ticks
        // but retains their order, including flams and repeated steps.
        for (hit, written) in notes.iter_mut().zip(&pat.notes) {
            hit.calls.clone_from(&written.calls);
        }
        Relayout::Relaid {
            pattern: PatternVal {
                notes,
                span_ticks: offset,
                gestures: pat.gestures.clone(),
                modifiers: pat.modifiers.clone(),
                scopes: Vec::new(),
                notation: NotationSource::default(),
            },
            overfull: None,
        }
    }

    /// Reads `drums { ... }` notation into a pattern; the drum counterpart of
    /// [`Self::eval_score_block_framed`]. Each lane divides its bar into its
    /// steps; hits of one bar that land together with the same step length
    /// form one voicing, and every hit is tagged with its lane name.
    pub fn eval_drums_block_framed(
        &mut self,
        drums: &DrumsBlock,
        locals: &Scope,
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
            let group_bars = group.bar_count();
            for _ in 0..group.repeat.max(1) {
                for bar_index in 0..group_bars {
                    let (meter, bar_ticks) = frame.grid.bar_at(cursor, self.default_meter);
                    // Hits that land together form one voicing per step length,
                    // so each keeps the step of its own lane.
                    let mut voicings: BTreeMap<(i64, i64), u64> = BTreeMap::new();
                    for lane in &group.lanes {
                        let name = &lane.name.name;
                        let Some(base_midi) = drum_lane_midi(name) else {
                            if !frame.issues.iter().any(|i| i.span == lane.name.span) {
                                frame.bind(lane.name.span, unknown_drum_lane(name))?;
                            }
                            continue;
                        };
                        let lane_bars = lane.bars();
                        // Every lane of a group has the same bars (E0148).
                        let Some(steps) = lane_bars.get(bar_index) else {
                            continue;
                        };
                        let first_step: usize =
                            lane_bars[..bar_index].iter().map(|b| b.len()).sum();
                        let n_steps = steps.len().max(1);
                        // A value is laid out again in the meter where it is placed,
                        // so it is checked there unless no meter of the piece fits.
                        let fits_a_declared_meter = !frame.grid.is_placed()
                            && self
                                .declared_meters
                                .iter()
                                .any(|&m| drum_steps_fit(n_steps, m));
                        if !drum_steps_fit(n_steps, meter) && !fits_a_declared_meter {
                            let issue = BindIssue::UnevenDrumSteps {
                                lane: name.clone(),
                                steps: n_steps as u32,
                                meter,
                            };
                            self.score_warning(issue, lane.span);
                        }
                        let cells = self.rhythm_result(grid(bar_ticks, n_steps))?;
                        for (idx, (cell, &(step_kind, span))) in cells.zip(steps.iter()).enumerate()
                        {
                            let (midi, mut vel) = match step_kind {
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
                            let anns = lane.annotations_of(first_step + idx);
                            let mut flam = false;
                            if !anns.is_empty() {
                                let step =
                                    self.eval_drum_step_annotations(anns, vel, locals, frame)?;
                                vel = step.0;
                                flam = step.1;
                            }
                            let step_ticks = cell.end.0 - cell.start.0;
                            let mut at = cursor + cell.start.0;
                            let file = self.current_module.clone();
                            let is_ghost = step_kind == DrumStepKind::Ghost;
                            let hit = |at: i64, dur: i64, velocity: f32, vg: u64| {
                                let mut tags = vec![name.clone()];
                                if is_ghost {
                                    tags.push(GHOST_TAG.to_owned());
                                }
                                PatternNote {
                                    calls: Default::default(),
                                    source: Some(NoteSource {
                                        file: file.clone(),
                                        span,
                                    }),
                                    at_ticks: at,
                                    dur_ticks: dur,
                                    pitch: PitchSpec::Midi(midi),
                                    velocity,
                                    gate: 0.9,
                                    vocal: VocalNoteMeta::default(),
                                    tags,
                                    articulation: String::new(),
                                    articulation_span: None,
                                    glide_s: 0.0,
                                    slur: false,
                                    tie: false,
                                    express: BTreeMap::new(),
                                    meta: BTreeMap::new(),
                                    cc: Vec::new(),
                                    bend: None,
                                    ks: None,
                                    voicing_group: vg,
                                    scope: None,
                                }
                            };
                            if flam {
                                // The grace stroke sounds a flam gap before the
                                // hit; at the very start of the block the hit
                                // moves a gap later instead.
                                let gap = FLAM_GAP_TICKS.min(step_ticks / 2).max(1);
                                let grace_at = (at - gap).max(0);
                                at = grace_at + gap;
                                let level = (vel * FLAM_GRACE_LEVEL).clamp(0.0, 1.0);
                                let mut grace = hit(grace_at, gap, level, self.alloc_group());
                                grace.tags.push(GRACE_TAG.to_owned());
                                notes.push(grace);
                            }
                            let vg = *voicings
                                .entry((at, step_ticks))
                                .or_insert_with(|| self.alloc_group());
                            notes.push(hit(at, step_ticks, vel, vg));
                        }
                    }
                    frame.bars.push((cursor, bar_ticks));
                    cursor += bar_ticks;
                }
            }
        }
        notes.sort_by_key(|n| n.at_ticks);
        Ok(PatternVal {
            notes,
            span_ticks: cursor,
            gestures: Vec::new(),
            modifiers: Vec::new(),
            scopes: Vec::new(),
            notation: Default::default(),
        })
    }

    /// The level of a drum step written with annotations (`x@pp`, `x@vel(70%)`)
    /// and whether it is a flam (`x@flam`). `level` is the step's own level.
    fn eval_drum_step_annotations(
        &mut self,
        anns: &[NoteAnnotation],
        mut level: f32,
        locals: &Scope,
        frame: &mut ScoreFrame,
    ) -> Result<(f32, bool), String> {
        let mut flam = false;
        for ann in anns {
            match ann {
                NoteAnnotation::Dynamic { velocity, .. } => level = *velocity,
                NoteAnnotation::Velocity { expr, .. } => {
                    let Some(v) = self.annotation_arg(expr, locals, frame)? else {
                        continue;
                    };
                    match v.as_f64() {
                        Some(f) if (0.0..=1.0).contains(&f) => level = f as f32,
                        Some(found) => {
                            frame.bind(expr.span, BindIssue::VelocityOutOfRange { found })?
                        }
                        None => frame.bind(
                            expr.span,
                            BindIssue::AnnotationType {
                                annotation: "vel",
                                expected: "a number",
                                found: value_kind(&v),
                            },
                        )?,
                    }
                }
                NoteAnnotation::Articulation { name, args, span } if name == "flam" => {
                    if args.is_empty() {
                        flam = true;
                    } else {
                        let issue = BindIssue::AnnotationType {
                            annotation: "flam",
                            expected: "no arguments on a drum step",
                            found: "arguments",
                        };
                        frame.bind(*span, issue)?;
                    }
                }
                NoteAnnotation::Articulation { name, span, .. } => {
                    let issue = BindIssue::UnknownAnnotation {
                        name: name.clone(),
                        candidates: crate::binding::nearest(
                            name,
                            DRUM_STEP_ANNOTATIONS.iter().copied(),
                        ),
                    };
                    frame.bind(*span, issue)?;
                }
                NoteAnnotation::Glide { span, .. } | NoteAnnotation::Hairpin { span, .. } => {
                    let name = match ann {
                        NoteAnnotation::Glide { .. } => "glide",
                        NoteAnnotation::Hairpin {
                            kind: HairpinKind::Crescendo,
                            ..
                        } => "<",
                        _ => ">",
                    };
                    let issue = BindIssue::UnknownAnnotation {
                        name: name.to_owned(),
                        candidates: Vec::new(),
                    };
                    frame.bind(*span, issue)?;
                }
            }
        }
        Ok((level, flam))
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
        locals: &Scope,
        frame: &mut ScoreFrame,
    ) -> Result<EvalNoteAnn, String> {
        let mut out = EvalNoteAnn {
            vel: default_vel,
            glide_s: 0.0,
            glide_align: None,
            gate_scale: 1.0,
            articulations: Vec::new(),
            articulation_span: None,
            slur: false,
            cc: Vec::new(),
            bend: None,
            ks: None,
            level_set: false,
            hairpin: None,
        };
        self.apply_note_annotations(&mut out, anns, locals, frame)?;
        Ok(out)
    }

    fn apply_note_annotations(
        &mut self,
        out: &mut EvalNoteAnn,
        anns: &[NoteAnnotation],
        locals: &Scope,
        frame: &mut ScoreFrame,
    ) -> Result<(), String> {
        let wrong = |annotation: &'static str, expected: &'static str, found: &'static str| {
            BindIssue::AnnotationType {
                annotation,
                expected,
                found,
            }
        };
        for ann in anns {
            match ann {
                NoteAnnotation::Dynamic { velocity, .. } => {
                    out.vel = *velocity;
                    out.level_set = true;
                }
                NoteAnnotation::Hairpin { kind, .. } => out.hairpin = Some(*kind),
                NoteAnnotation::Velocity { expr, .. } => {
                    let Some(v) = self.annotation_arg(expr, locals, frame)? else {
                        continue;
                    };
                    match v.as_f64() {
                        Some(f) if (0.0..=1.0).contains(&f) => {
                            out.vel = f as f32;
                            out.level_set = true;
                        }
                        Some(found) => {
                            frame.bind(expr.span, BindIssue::VelocityOutOfRange { found })?
                        }
                        None => frame.bind(expr.span, wrong("vel", "a number", value_kind(&v)))?,
                    }
                }
                NoteAnnotation::Glide { expr, align, .. } => {
                    if let Some(a) = align {
                        out.glide_align = Some(*a);
                    }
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
                    "fermata" => {
                        let factor = match args.first() {
                            None => Some(DEFAULT_FERMATA),
                            Some(a) => {
                                let Some(v) = self.annotation_arg(&a.value, locals, frame)? else {
                                    continue;
                                };
                                match v.as_f64() {
                                    Some(f) if f.is_finite() && f >= 1.0 && args.len() == 1 => {
                                        Some(f)
                                    }
                                    _ => {
                                        let found = if args.len() > 1 {
                                            "more than one argument"
                                        } else if v.as_f64().is_some() {
                                            "a number below 1"
                                        } else {
                                            value_kind(&v)
                                        };
                                        frame.bind(
                                            a.value.span,
                                            wrong("fermata", "one number >= 1", found),
                                        )?;
                                        None
                                    }
                                }
                            }
                        };
                        if let Some(f) = factor {
                            out.articulations.retain(|a| fermata_factor(a).is_none());
                            out.articulations.push(fermata_articulation(f));
                        }
                    }
                    other if is_articulation(other) => {
                        let lower = other.to_ascii_lowercase();
                        let (gscale, vscale, _) = articulation_effect(&lower);
                        out.gate_scale *= gscale;
                        out.vel = (out.vel * vscale).clamp(0.0, 1.0);
                        if matches!(lower.as_str(), "slur" | "legato") {
                            out.slur = true;
                        }
                        let token = if let Some(a) = args.first() {
                            let Some(v) = self.annotation_arg(&a.value, locals, frame)? else {
                                continue;
                            };
                            match (lower.as_str(), &v) {
                                (
                                    "harm" | "harmonic",
                                    Value::Num {
                                        value,
                                        dim: DimHint::Semitones,
                                        ..
                                    },
                                ) if value.is_finite() => {
                                    format!("harm({}st)", value.round() as i32)
                                }
                                (
                                    "harm" | "harmonic",
                                    Value::Num {
                                        value,
                                        dim: DimHint::None,
                                        ..
                                    },
                                ) if value.is_finite() => {
                                    format!("harm({})", value.round() as i32)
                                }
                                ("ricochet", Value::Num { value, .. }) if value.is_finite() => {
                                    format!("ricochet({})", value.round() as i32)
                                }
                                ("tremolo", Value::Num { value, .. }) if value.is_finite() => {
                                    format!("tremolo({})", value.round() as i32)
                                }
                                ("sordino" | "con_sordino", Value::Num { value, .. })
                                    if value.is_finite() =>
                                {
                                    if value.fract() == 0.0 {
                                        format!("sordino({})", *value as i32)
                                    } else {
                                        format!("sordino({value})")
                                    }
                                }
                                (
                                    _,
                                    Value::Num {
                                        value,
                                        dim: DimHint::Semitones,
                                        ..
                                    },
                                ) if value.is_finite() => {
                                    format!("{lower}({}st)", value.round() as i32)
                                }
                                (_, Value::Num { value, .. }) if value.is_finite() => {
                                    if value.fract() == 0.0 {
                                        format!("{lower}({})", *value as i32)
                                    } else {
                                        format!("{lower}({value})")
                                    }
                                }
                                (_, Value::Str(s)) => format!("{lower}({s})"),
                                _ => {
                                    let canon = crate::score_lower::ARTICULATIONS
                                        .iter()
                                        .copied()
                                        .find(|a| a.eq_ignore_ascii_case(other))
                                        .unwrap_or("articulation");
                                    frame.bind(
                                        a.value.span,
                                        wrong(
                                            canon,
                                            "a numeric or string argument",
                                            value_kind(&v),
                                        ),
                                    )?;
                                    continue;
                                }
                            }
                        } else {
                            other.to_owned()
                        };
                        if !out.articulations.iter().any(|a| a == &token) {
                            let range = out.articulation_span.get_or_insert(*span);
                            range.start = range.start.min(span.start);
                            range.end = range.end.max(span.end);
                            out.articulations.push(token);
                        }
                    }
                    other => frame.bind(*span, unknown_annotation(other))?,
                },
            }
        }
        Ok(())
    }

    /// Evaluates a note annotation argument; `None` when the failure was collected.
    fn annotation_arg(
        &mut self,
        expr: &Expr,
        locals: &Scope,
        frame: &mut ScoreFrame,
    ) -> Result<Option<Value>, String> {
        match self.eval_expr(expr, locals) {
            Ok(v) => Ok(Some(v)),
            Err(msg) => {
                self.score_eval_issue(frame, expr.span, msg)?;
                Ok(None)
            }
        }
    }

    /// Records an expression inside a score block that failed with `message`.
    /// A part block keeps the evaluator's structured error (its code and the
    /// failing expression's span) and goes on; a pattern value fails with it.
    fn score_eval_issue(
        &mut self,
        frame: &mut ScoreFrame,
        span: ByteSpan,
        message: String,
    ) -> Result<(), String> {
        if !frame.collects() {
            return Err(message);
        }
        let error = match self.take_error() {
            Some(error) if error.message == message => error,
            _ => EvalError {
                kind: EvalErrorKind::Other,
                message,
                file: self.current_module.to_string(),
                span: Some(span),
                entry_file: self.current_module.to_string(),
                entry_span: Some(span),
            },
        };
        frame.issue(span, ScoreIssueKind::Eval(Box::new(error)))
    }

    /// Adds the notes of one note or chord. A pitch written `a~>b` glides: the
    /// first half holds `a` and the second half slurs to `b`.
    #[allow(clippy::too_many_arguments)]
    fn push_gliding_pattern_notes(
        &mut self,
        pitches: &[GlidingPitch],
        at: i64,
        dur: i64,
        tone_anns: &[EvalNoteAnn],
        in_slur: bool,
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
                shift_st: 0.0,
                voicing: None,
            },
        };
        let file = self.current_module.clone();
        let note =
            |pitch: PitchSpec, at: i64, dur: i64, vg: u64, ann: &EvalNoteAnn, span| PatternNote {
                calls: Default::default(),
                source: Some(NoteSource {
                    file: file.clone(),
                    span,
                }),
                at_ticks: at,
                dur_ticks: dur,
                pitch,
                velocity: ann.vel,
                gate: (DEFAULT_GATE * ann.gate_scale).clamp(0.05, 1.0),
                vocal: VocalNoteMeta::default(),
                tags: Vec::new(),
                articulation: ann.articulations.join("+"),
                articulation_span: ann.articulation_span,
                glide_s: ann.glide_s,
                slur: in_slur || ann.slur,
                tie: false,
                express: BTreeMap::new(),
                meta: BTreeMap::new(),
                cc: ann.cc.clone(),
                bend: ann.bend,
                ks: ann.ks,
                voicing_group: vg,
                scope: None,
            };
        if pitches.iter().any(|p| p.to.is_some()) {
            let onset_aligned = pitches.iter().zip(tone_anns).any(|(gp, ann)| {
                gp.align == muz_syntax::ast::GlideAlign::Onset
                    || ann.glide_align == Some(muz_syntax::ast::GlideAlign::Onset)
            });
            let lead = if onset_aligned { 1 } else { (dur / 2).max(1) };
            let first_vg = self.alloc_group();
            let second_vg = self.alloc_group();
            for (gp, ann) in pitches.iter().zip(tone_anns) {
                out.push(PatternNote {
                    gate: 1.0,
                    tie: true,
                    ..note(spec(&gp.from), at, lead, first_vg, ann, gp.span)
                });
            }
            for (gp, ann) in pitches.iter().zip(tone_anns) {
                let target = gp.to.as_ref().unwrap_or(&gp.from);
                let glide = if ann.glide_s > 0.0 {
                    ann.glide_s
                } else {
                    0.035
                };
                out.push(PatternNote {
                    glide_s: glide,
                    slur: true,
                    tie: gp.tie_next,
                    cc: Vec::new(),
                    bend: None,
                    ks: None,
                    ..note(
                        spec(target),
                        at + lead,
                        (dur - lead).max(1),
                        second_vg,
                        ann,
                        gp.span,
                    )
                });
            }
            return;
        }
        let vg = self.alloc_group();
        let is_mute = pitches.len() == 1 && matches!(pitches[0].from, PitchAtom::Mute(_));
        for (gp, ann) in pitches.iter().zip(tone_anns) {
            let mut n = note(spec(&gp.from), at, dur, vg, ann, gp.span);
            n.tie = gp.tie_next;
            if is_mute || matches!(gp.from, PitchAtom::Mute(_)) {
                n.velocity *= 0.3;
                n.gate = 0.15;
                n.tags.push(MUTE_TAG.to_owned());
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

#[derive(Clone)]
struct EvalNoteAnn {
    vel: f32,
    glide_s: f64,
    glide_align: Option<muz_syntax::ast::GlideAlign>,
    gate_scale: f32,
    /// Every articulation written on the note, in order.
    articulations: Vec<String>,
    articulation_span: Option<ByteSpan>,
    slur: bool,
    cc: Vec<(u8, f32)>,
    bend: Option<f32>,
    ks: Option<u8>,
    /// A dynamic or `@vel(...)` was written on the note.
    level_set: bool,
    /// `@<` or `@>` starts a hairpin at the note.
    hairpin: Option<muz_syntax::HairpinKind>,
}

/// Length of one grace note (`c4:g`): a thirty-second note.
pub const GRACE_TICKS: i64 = CANONICAL_PPQ / 8;

/// Tag carried by every grace note, written (`c4:g`) or added by a drum `@flam`.
pub const GRACE_TAG: &str = "grace";

/// Tag carried by every percussive mute (`[:x]` or `x`) written in a `score` block.
pub const MUTE_TAG: &str = "mute";

/// Tag carried by every ghost hit (`g` / `G`) written in a `drums` block or `drums(...)`.
pub const GHOST_TAG: &str = "ghost";

/// How far before its hit the grace stroke of a drum `x@flam` sounds: 0.04
/// beats, the default of `std/perform.mz`'s `flam` (at most half a step).
pub const FLAM_GAP_TICKS: i64 = CANONICAL_PPQ / 25;

/// Level of a flam's grace stroke relative to its hit.
pub const FLAM_GRACE_LEVEL: f32 = 0.5;

/// Annotations a drum step may carry.
const DRUM_STEP_ANNOTATIONS: &[&str] = &[
    "flam", "vel", "velocity", "ppp", "pp", "p", "mp", "mf", "f", "ff", "fff",
];

/// Moves the level of `notes` (those inside a hairpin) along the line from
/// `start` to `end` (each a tick and a level), by their onsets. A note keeps
/// its own accent relative to the line: its level is scaled by the line's level
/// at its onset over the level the hairpin started from.
fn apply_hairpin(notes: &mut [PatternNote], start: (i64, f32), end: (i64, f32)) {
    let (t0, v0) = start;
    let (t1, v1) = end;
    let span = (t1 - t0).max(1) as f64;
    for n in notes {
        let u = ((n.at_ticks - t0) as f64 / span).clamp(0.0, 1.0);
        let line = v0 as f64 + (v1 as f64 - v0 as f64) * u;
        let v = if v0 > 0.0 {
            n.velocity as f64 * line / v0 as f64
        } else {
            line
        };
        n.velocity = v.clamp(0.0, 1.0) as f32;
    }
}

/// One step of the SplitMix64 generator: a fixed, platform-independent mixer.
fn splitmix64(state: u64) -> u64 {
    let mut z = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A curve's breakpoints as `[[x, y], ...]`, the value of `curve.points`.
fn curve_points_value(c: &CurveVal) -> Value {
    Value::list(
        c.points
            .iter()
            .map(|(x, y)| {
                Value::list(vec![
                    Value::quantity(*x, c.x_dim),
                    Value::quantity(*y, c.y_dim),
                ])
            })
            .collect(),
    )
}

/// `value.field` when the value has that field, for the lenient `has` and
/// `get`: records, imported modules, a curve's `points` and a pattern's
/// `span` and `notes`. Any other value has no fields.
fn lenient_field(
    value: &Value,
    field: &str,
    key: Option<muz_types::KeySignature>,
) -> Option<Value> {
    match value {
        Value::Record(m) | Value::Module(m) => m.get(field).cloned(),
        Value::Curve(c) if field == "points" => Some(curve_points_value(c)),
        Value::Pattern(p) => match field {
            "span" => Some(Value::ticks(p.span_ticks)),
            "notes" => Some(Value::list(
                p.notes.iter().map(|n| n.to_record_in_key(key)).collect(),
            )),
            _ => None,
        },
        _ => None,
    }
}

/// Fills `{}` and `{:.N}` placeholders of `template` with `args`, in order.
/// `{{` and `}}` are literal braces.
fn format_template(template: &str, args: &[Value]) -> Result<String, EvalErrorKind> {
    let malformed = |found: &'static str| EvalErrorKind::ArgumentType {
        callee: "format".to_owned(),
        name: "template".to_owned(),
        expected: "`{}` or `{:.N}` placeholders",
        found,
    };
    let mut out = String::with_capacity(template.len());
    let mut used = 0usize;
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '}' => return Err(malformed("an unmatched `}`")),
            '{' => {
                let mut spec = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(ch) => spec.push(ch),
                        None => return Err(malformed("an unclosed `{`")),
                    }
                }
                let Some(arg) = args.get(used) else {
                    return Err(EvalErrorKind::MissingArgument {
                        callee: "format".to_owned(),
                        name: format!("placeholder {}", used + 1),
                    });
                };
                used += 1;
                if spec.is_empty() {
                    out.push_str(&value_text(arg));
                } else {
                    let digits = spec
                        .strip_prefix(":.")
                        .and_then(|d| d.parse::<usize>().ok())
                        .ok_or_else(|| malformed("an unsupported placeholder"))?;
                    let Value::Num { value, dim, .. } = *arg else {
                        return Err(EvalErrorKind::ArgumentType {
                            callee: "format".to_owned(),
                            name: format!("placeholder {used}"),
                            expected: "a number",
                            found: arg.type_name(),
                        });
                    };
                    let (number, unit) = written_number(value, dim);
                    out.push_str(&format!("{number:.digits$}{unit}"));
                }
            }
            other => out.push(other),
        }
    }
    if used < args.len() {
        return Err(EvalErrorKind::TooManyArguments {
            callee: "format".to_owned(),
            max: used + 1,
            found: args.len() + 1,
        });
    }
    Ok(out)
}

/// Applies a modifier, or a list of them, to `p`. Anything else is rejected
/// with the name of the offending value's kind, and a modifier the performance
/// layer cannot honour as written is rejected by its own check.
fn apply_modifier_to_pattern(p: &mut PatternVal, v: Value) -> Result<(), ModifierError> {
    match v {
        Value::Modifier(m) => {
            m.check()?;
            p.modifiers.push(m);
            Ok(())
        }
        Value::List(xs) => {
            for x in xs.iter() {
                apply_modifier_to_pattern(p, x.clone())?;
            }
            Ok(())
        }
        other => Err(ModifierError::NotAModifier {
            found: other.type_name(),
        }),
    }
}

fn shift_gesture_mut(g: &mut ScoreGesture, delta: i64) {
    g.shift(delta);
}

fn shift_gesture_in_slice(g: ScoreGesture, start: i64, end: i64) -> Option<ScoreGesture> {
    g.window(start, end)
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
                    if let Value::List(xy) = p
                        && xy.len() >= 2
                    {
                        pairs.push((
                            xy[0].as_f64().unwrap_or(0.0) as f32,
                            xy[1].as_f64().unwrap_or(0.0) as f32,
                        ));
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

/// Option keys `vocal.synth` reads besides its catalogue parameters (see
/// `compiler::apply_vocal_synth_kv`), for "valid parameters" lists.
const VOCAL_SYNTH_OPTIONS: &[&str] = &[
    "voice",
    "prompt_wav",
    "prompt_text",
    "control_mode",
    "cfg",
    "steps",
    "seed",
    "take",
    "depends",
    "phrase_gap_s",
    "scoop_cents",
    "fall_cents",
    "vibrato_rate_hz",
    "vibrato_depth_cents",
    "vibrato_delay_s",
];

fn parse_voice_mode(v: &Value) -> Option<VoiceMode> {
    match v.as_str()? {
        "Poly" => Some(VoiceMode::Poly),
        "Mono" => Some(VoiceMode::Mono),
        "MonoLegato" => Some(VoiceMode::MonoLegato),
        "PolyLegato" => Some(VoiceMode::PolyLegato),
        _ => None,
    }
}

/// The devices of a rack branch chain in order, nested lists flattened and a
/// bare patch taken with its defaults. Other values are kept for the caller
/// to reject.
fn flatten_rack_chain(items: &[Value], out: &mut Vec<Value>) {
    for item in items {
        match item {
            Value::List(nested) => flatten_rack_chain(nested, out),
            Value::PatchRef { name, compiled, .. } => out.push(Value::device(
                DeviceVal::from_compiled_patch(name.clone(), (**compiled).clone()),
            )),
            other => out.push(other.clone()),
        }
    }
}

pub fn collect_fx_device_vals(val: &Value, out: &mut Vec<DeviceVal>) -> Result<(), String> {
    match val {
        Value::Null => Ok(()),
        Value::Device(d) => {
            out.push((**d).clone());
            Ok(())
        }
        Value::PatchRef { name, compiled, .. } => {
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
                if let Value::Record(r) = x
                    && let Some(bus_id) = r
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
            ..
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
            // Checked by `Evaluator::check_kit_pad_pan`.
            let pan = r
                .get("pan")
                .or_else(|| r.get("pan_bias"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32;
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
                        ..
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

/// Fields a `sampler.zones` zone record may carry (aliases included).
const ZONE_FIELDS: &[&str] = &[
    "path",
    "gain_db",
    "gain",
    "pan",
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
    "choke_group",
    "stretch",
    "warp",
    "song_seconds",
];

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
    if let Some(p) = r.get("pan").and_then(Value::as_f64) {
        z.pan = p.clamp(-1.0, 1.0) as f32;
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
        && lb.len() >= 2
    {
        z.loop_bounds_s = Some((lb[0].as_f64().unwrap_or(0.0), lb[1].as_f64().unwrap_or(0.0)));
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
            if let Value::List(row) = x
                && row.len() >= 4
            {
                out.push([
                    row[0].as_f64().unwrap_or(0.0) as f32,
                    row[1].as_f64().unwrap_or(0.0) as f32,
                    row[2].as_f64().unwrap_or(0.0) as f32,
                    row[3].as_f64().unwrap_or(0.0) as f32,
                ]);
            }
        }
    }
    out
}

fn extract_vec_f32_2(val: Option<&Value>) -> Vec<[f32; 2]> {
    let mut out = Vec::new();
    if let Some(Value::List(xs)) = val {
        for x in xs.iter() {
            if let Value::List(row) = x
                && row.len() >= 2
            {
                out.push([
                    row[0].as_f64().unwrap_or(0.0) as f32,
                    row[1].as_f64().unwrap_or(0.0) as f32,
                ]);
            }
        }
    }
    out
}

/// A number in the unit it is written in, and that unit's suffix: score
/// time reads in beats.
fn written_number(value: f64, dim: DimHint) -> (f64, &'static str) {
    match dim {
        DimHint::Ticks => (value / CANONICAL_PPQ as f64, "beats"),
        DimHint::Seconds => (value, "s"),
        DimHint::Hz => (value, "Hz"),
        DimHint::Db => (value, "dB"),
        DimHint::Bpm => (value, "bpm"),
        DimHint::Semitones => (value, "st"),
        DimHint::None | DimHint::Ratio | DimHint::Pitch => (value, ""),
    }
}

/// A number as text: whole numbers without a fraction.
fn number_text(value: f64) -> String {
    if value.fract().abs() < 1e-9 && value.abs() < 9e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// The text of `v` as the keys of `group_by`/`index_by` show it: see
/// [`value_text`]. A value with no data form keeps its full description, so
/// that two different devices or functions never share one key.
fn value_to_key(v: &Value) -> String {
    match v {
        Value::Null
        | Value::Bool(_)
        | Value::Num { .. }
        | Value::Str(_)
        | Value::List(_)
        | Value::Record(_)
        | Value::Range { .. } => value_text(v),
        other => format!("{other:?}"),
    }
}

/// The text of `v` as `str`, `format`, `join` and string `+` show it: a
/// quantity carries its unit and score time reads in beats (`1beats`), never
/// raw ticks, inside lists and records too.
fn value_text(v: &Value) -> String {
    let mut out = String::new();
    write_value_text(v, false, &mut out);
    out
}

/// Writes the text of `v`: a string as written at the top and quoted inside a
/// list or record, numbers with their unit, and a short `<kind>` for a value
/// with no data form.
fn write_value_text(v: &Value, nested: bool, out: &mut String) {
    match v {
        Value::Str(s) if nested => out.push_str(&format!("{s:?}")),
        Value::Str(s) => out.push_str(s),
        Value::Num { value, dim, .. } => {
            let (value, unit) = written_number(*value, *dim);
            out.push_str(&number_text(value));
            out.push_str(unit);
        }
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Null => out.push_str("null"),
        Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value_text(item, true, out);
            }
            out.push(']');
        }
        Value::Record(fields) => {
            out.push('{');
            for (i, (key, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(key);
                out.push_str(": ");
                write_value_text(item, true, out);
            }
            out.push('}');
        }
        Value::Range { start, end, dim } => {
            let (start, unit) = written_number(*start, *dim);
            let (end, _) = written_number(*end, *dim);
            out.push_str(&format!(
                "{}{unit} .. {}{unit}",
                number_text(start),
                number_text(end)
            ));
        }
        Value::Pattern(p) => out.push_str(&format!(
            "<pattern: {} notes over {}beats>",
            p.notes.len(),
            number_text(p.span_ticks as f64 / CANONICAL_PPQ as f64)
        )),
        Value::Device(d) => out.push_str(&format!("<device {}>", d.spec.type_id)),
        Value::PatchRef { name, .. } => out.push_str(&format!("<patch {name}>")),
        other => out.push_str(&format!("<{}>", other.type_name())),
    }
}

/// An SFZ `#define` value: the plain magnitude of a number, a string as written.
fn sfz_define_text(v: &Value) -> String {
    match v {
        Value::Num { value, .. } => number_text(*value),
        other => value_text(other),
    }
}

pub fn default_drum_midi(name: &str) -> f64 {
    crate::score_lower::drum_lane_midi(name).unwrap_or(60.0)
}

/// A parameter that `automate` may name in another unit than its own, with
/// the conversion to the parameter's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutomationAlias {
    /// Written in dB, applied as linear gain: `fx.drive`'s `drive_db` sets
    /// its linear `drive` to `10^(dB/20)`, as it does when the device is built.
    DbToLinear,
    /// `fx.reverb`'s `decay` / `decay_s`, a decay time in seconds, applied as
    /// its `feedback`.
    ReverbDecay,
    /// `fx.reverb`'s `damping_hz`, a frequency, applied as its `damping` pole.
    ReverbDamping,
    /// `sampler.zones`' `release_ms`, applied as `release_s`.
    MillisToSeconds,
}

impl AutomationAlias {
    /// The unit the alias is written in.
    pub(crate) fn unit(self) -> units::ParamUnit {
        match self {
            Self::DbToLinear => units::ParamUnit::Db,
            Self::ReverbDecay => units::ParamUnit::Seconds,
            Self::ReverbDamping => units::ParamUnit::Hz,
            Self::MillisToSeconds => units::ParamUnit::Millis,
        }
    }

    /// The parameter value for `value` written in the alias's unit; the same
    /// conversion the device applies when it is built.
    pub fn apply(self, value: f64) -> f64 {
        match self {
            Self::DbToLinear => 10_f64.powf(value / 20.0),
            Self::ReverbDecay => (-6.9078 * 1423. / (value.max(0.01) * 48000.)).exp(),
            Self::ReverbDamping => (-std::f64::consts::TAU * value.max(0.) / 48000.).exp(),
            Self::MillisToSeconds => value * 0.001,
        }
    }
}

/// The parameter an automation `name` written in another unit stands for:
/// every option a device accepts in its declaration in a unit of its own is
/// automatable under the same name.
pub fn automation_alias(spec: &DeviceSpec, name: &str) -> Option<(ParamIdx, AutomationAlias)> {
    let (param, alias) = match (spec.type_id.as_str(), name) {
        ("fx.drive", "drive_db") => ("drive", AutomationAlias::DbToLinear),
        ("fx.reverb", "decay" | "decay_s") => ("feedback", AutomationAlias::ReverbDecay),
        ("fx.reverb", "damping_hz") => ("damping", AutomationAlias::ReverbDamping),
        ("sampler.zones", "release_ms") => ("release_s", AutomationAlias::MillisToSeconds),
        _ => return None,
    };
    resolve_param_idx(spec, param).map(|idx| (idx, alias))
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
    spec.params
        .iter()
        .find(|p| p.id == canonical)
        .map(|p| p.index)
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
        Value::Num { value, dim, .. } => {
            let n = if *dim == DimHint::Ticks {
                *value / CANONICAL_PPQ as f64
            } else {
                *value
            };
            if !n.is_finite() {
                return Err("`json_encode`: non-finite numeric value".to_owned());
            }
            if n.fract() == 0.0
                && n >= (i64::MIN as f64)
                && n <= (i64::MAX as f64)
                && n.abs() < 9_007_199_254_740_992.0
            {
                // Keep integer literals clean (e.g. `version: 1`, `startSyllable: 0`) when exact,
                // while preserving fractional values as JSON floats.
                if *dim == DimHint::None && n == (n as i64) as f64 {
                    return Ok(serde_json::Value::Number(serde_json::Number::from(
                        n as i64,
                    )));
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
        _ => Err(
            "`json_encode` only supports null, bool, number, string, list, and record values"
                .to_owned(),
        ),
    }
}

/// Extracts an ordered whitespace-separated lyric string from a `PatternVal`'s chronological
/// note events for sequential-syllable vocal synthesizers:
/// - Rejoins hyphenated multi-syllable words (`"be-"` + `"yond"` -> `"beyond"`).
/// - Emits `"~"` for explicit melisma / tie / slur continuations.
/// - Strips surrounding punctuation (preserving internal apostrophes) and skips notes
///   without a lyric and keyswitch events.
pub fn extract_part_lyrics(pat: &PatternVal) -> String {
    let mut indexed: Vec<(usize, &PatternNote)> = pat.notes.iter().enumerate().collect();
    indexed.sort_by_key(|&(idx, n)| (n.at_ticks, idx));

    let mut tokens: Vec<String> = Vec::new();
    let mut in_hyphen_word = false;
    let mut last_voicing: Option<(i64, u64)> = None;

    let is_strip_punct = |c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ';' | ':' | '"' | '(' | ')' | '[' | ']' | '{' | '}'
        )
    };

    for (_, n) in indexed {
        if n.voicing_group != 0 && last_voicing == Some((n.at_ticks, n.voicing_group)) {
            continue;
        }
        if n.ks.is_some() {
            continue;
        }
        let raw = n.vocal.lyric.as_deref().unwrap_or("").trim();
        if n.voicing_group != 0 {
            last_voicing = Some((n.at_ticks, n.voicing_group));
        }

        let is_melisma =
            matches!(raw, "~" | "-" | "_" | "+") || (raw.is_empty() && (n.slur || n.tie));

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
