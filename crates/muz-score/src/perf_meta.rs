//! Performance modifiers, per-tone expression/articulation metadata, score-level gestures,
//! and programmatic check assertion records shared between `muz-score` and `muz-perform`.

use muz_types::{DefId, ScoreTick, Seconds, StrumDirection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Scalar or normalized-time (`t_norm` in `[0.0, 1.0]`) piecewise MPE expression curve.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExpressCurve {
    Scalar(f32),
    Piecewise(Vec<(f32, f32)>),
}

impl ExpressCurve {
    pub fn sample(&self, t_norm: f32) -> f32 {
        match self {
            Self::Scalar(v) => *v,
            Self::Piecewise(pts) => {
                if pts.is_empty() {
                    return 0.0;
                }
                let t = t_norm.clamp(0.0, 1.0);
                if t <= pts[0].0 {
                    return pts[0].1;
                }
                for pair in pts.windows(2) {
                    let (t0, v0) = pair[0];
                    let (t1, v1) = pair[1];
                    if t <= t1 {
                        let dt = (t1 - t0).max(1e-6);
                        let f = ((t - t0) / dt).clamp(0.0, 1.0);
                        return v0 + (v1 - v0) * f;
                    }
                }
                pts.last().unwrap().1
            }
        }
    }
}

/// High-level performance modifier declared via `with ...` or `.with(...)` and executed by `muz-perform`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PerformModifier {
    Strum {
        direction: StrumDirection,
        step_s: f64,
    },
    Gate {
        ratio: f64,
    },
    Humanize {
        timing_s: f64,
        velocity: f32,
        seed: u64,
    },
    Swing {
        ratio: f64,
        grid_beats: f64,
    },
    Groove {
        timing_offsets_s: Vec<f64>,
        velocity_scales: Vec<f32>,
        grid_beats: f64,
    },
    Displace {
        offset_s: f64,
    },
    Rubato {
        amount_s: f64,
        period_beats: f64,
    },
    Flam {
        grace_offset_s: f64,
        velocity_scale: f32,
    },
    Roll {
        subdivisions: u32,
        start_vel_scale: f32,
        end_vel_scale: f32,
    },
    Dynamics {
        start_scale: f32,
        end_scale: f32,
    },
    Pedal {
        cc: u8,
        re_pedal_gap_s: f64,
        half_pedal: f32,
    },
    Releases {
        release_pitch_offset: f64,
        velocity_scale: f32,
        duration_s: f64,
    },
    Vibrato {
        rate_hz: f64,
        depth_cents: f64,
        delay_s: f64,
    },
    Slur {
        glide_s: f64,
    },
    AccentBarStart {
        boost: f32,
    },
}

/// Per-tone articulation, expression, CC, pitch-bend, and keyswitch metadata keyed by `DefId`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TonePerformanceMeta {
    pub articulation: Option<String>,
    pub tags: Vec<String>,
    /// Named per-note expression lanes.
    pub express: BTreeMap<String, ExpressCurve>,
    pub cc: Vec<(u8, f32)>,
    pub bend_semitones: Option<f32>,
    pub keyswitch: Option<u8>,
}

/// Score-level non-note gesture attached to a `PartScore` / `Pattern`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ScoreGesture {
    ControlChange {
        at: ScoreTick,
        cc: u8,
        value: f32,
    },
    PitchBend {
        at: ScoreTick,
        semitones: f32,
    },
    Keyswitch {
        at: ScoreTick,
        key: u8,
    },
}

/// Performance side-table stored on `CompiledWorkspace` per part (keeps `PartScore` & `ToneAtom`
/// 100% struct-literal compatible with downstream crates while preserving full v1 expressiveness).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartPerformanceData {
    pub modifiers: Vec<PerformModifier>,
    pub tone_meta: BTreeMap<DefId, TonePerformanceMeta>,
    pub gestures: Vec<ScoreGesture>,
}

/// Result of a programmatic `check <bool_expr>` assertion evaluated during compilation.
///
/// A false assertion is recorded here with `passed == false`; it does not stop
/// compilation. `muz-gates` turns each record into a `GateMetric`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckAssertionResult {
    pub passed: bool,
    /// The message written after the expression, if any.
    pub message: Option<String>,
    pub file: String,
    #[serde(default)]
    pub span: muz_types::ByteSpan,
    /// 1-based source line of the assertion; 0 when the source text is unavailable.
    #[serde(default)]
    pub line: u32,
    /// Both sides of a failed comparison, rendered as `.mz` values.
    #[serde(default)]
    pub comparison: Option<muz_types::GateComparison>,
    /// Left and right operands of a failed comparison when both are numbers,
    /// with tick counts read as quarter-note beats.
    #[serde(default)]
    pub operands: Option<(f64, f64)>,
}

/// Helper for mapping a standard articulation name to default gate scaling, velocity multiplier,
/// and optional GM/library keyswitch hint.
pub fn articulation_effect(name: &str) -> (f32, f32, Option<u8>) {
    match name.to_ascii_lowercase().as_str() {
        "accent" => (1.0, 1.15, None),
        "staccato" | "stacc" => (0.45, 1.0, None),
        "spiccato" | "spicc" => (0.35, 1.05, None),
        "tenuto" => (0.98, 1.02, None),
        "marcato" => (0.75, 1.18, None),
        "palm_mute" | "pm" => (0.55, 0.92, None),
        "pizz" | "pizzicato" => (0.50, 0.95, None),
        "slur" | "legato" => (1.02, 1.0, None),
        _ => (1.0, 1.0, None),
    }
}

/// Convert named MPE expression lane to canonical `PatchOp::NoteExpr` / `VoiceExpression` `ParamIdx`.
pub fn expression_lane_slot(name: &str) -> Option<u16> {
    match name {
        "volume" => Some(0),
        "pan" => Some(1),
        "expression" | "expr" => Some(2),
        "tuning" | "pitch" => Some(3),
        "level" => Some(4),
        "vibrato" => Some(5),
        "brightness" | "timbre" => Some(6),
        "pressure" | "aftertouch" => Some(7),
        _ => None,
    }
}

/// Seconds helper for building `Seconds` cleanly.
pub fn seconds_opt(s: f64) -> Seconds {
    Seconds(s)
}
