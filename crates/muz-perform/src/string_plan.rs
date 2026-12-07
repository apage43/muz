//! Deterministic phrase-bounded string performance planner.
//!
//! Runs after local `PerformProgram` modifiers (`MAX_RADIUS = 8`) and voice
//! allocation, before gesture lowering, when a part targets
//! `synth.string_instrument`.
//!
//! Responsibilities:
//! 1. Parse `TonePerformanceMeta.articulation` token strings (e.g.
//!    `"spiccato+down+sul_g+harm(2)"`) into typed [`StringTechnique`] values.
//! 2. Solve ergonomic string & hand-position assignments over phrase windows
//!    using a bounded Viterbi DP over each family's physical open strings,
//!    avoiding impossible same-string double stops and honoring `@open`,
//!    `@stopped`, and `@sul_*` constraints.
//! 3. Plan `BowSpan` IDs across slurred/tied groups (`TieFrom`) and alternate
//!    `Down`/`Up` bow directions across detached strokes, honoring explicit
//!    `@down`/`@up`/`@retake` overrides and mid-hold bow reversals (`d3~ d3@up`).
//! 4. Unify `with vibrato(...)` onto per-string `StringLaneRamp` gestures
//!    (`VIBRATO_RATE` / `VIBRATO_DEPTH`) instead of global `PitchBend` LFOs.

use crate::{PerformedPart, PerformedTone};
use muz_score::{PartPerformanceData, PerformModifier, TonePerformanceMeta};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, DefId, DeviceInstanceSpec, GestureKind, ParamIdx, Seconds, StringConstraint,
    StringContactZone, StringHarmonic, StringLaneTarget, StringMuteState, StringStroke,
    StringTechnique, StringVibratoMode,
};
use std::collections::BTreeMap;

/// Calibrated orchestral string family for physical string-layout planning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StringFamilyId {
    Violin = 0,
    Viola = 1,
    Cello = 2,
    Contrabass = 3,
}

impl StringFamilyId {
    pub fn from_param(value: f32) -> Self {
        match (value.round() as i32).clamp(0, 3) {
            0 => Self::Violin,
            1 => Self::Viola,
            2 => Self::Cello,
            _ => Self::Contrabass,
        }
    }

    /// Physical open-string MIDI pitches from lowest string (`0`) to highest.
    pub fn open_strings(self, low_extension: bool) -> &'static [u8] {
        match self {
            Self::Violin => &[55, 62, 69, 76], // G3, D4, A4, E5
            Self::Viola => &[48, 55, 62, 69],  // C3, G3, D4, A4
            Self::Cello => &[36, 43, 50, 57],  // C2, G2, D3, A3
            Self::Contrabass if low_extension => &[24, 28, 33, 38, 43], // C1, E1, A1, D2, G2
            Self::Contrabass => &[28, 33, 38, 43], // E1, A1, D2, G2
        }
    }

    /// Pitch-class names for each open string from lowest to highest (`sul_*`).
    pub fn string_pitch_classes(self, low_extension: bool) -> &'static [u8] {
        match self {
            Self::Violin => &[7, 2, 9, 4],       // G, D, A, E
            Self::Viola => &[0, 7, 2, 9],        // C, G, D, A
            Self::Cello => &[0, 7, 2, 9],        // C, G, D, A
            Self::Contrabass if low_extension => &[0, 4, 9, 2, 7], // C, E, A, D, G
            Self::Contrabass => &[4, 9, 2, 7],   // E, A, D, G
        }
    }

    /// Comfortable maximum semitones above open string on this family.
    pub fn max_reach_semitones(self) -> f64 {
        match self {
            Self::Violin => 31.0,
            Self::Viola => 28.0,
            Self::Cello => 30.0,
            Self::Contrabass => 26.0,
        }
    }
}

/// Target instrument configuration passed from the track/device graph into the
/// phrase-bounded string planner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StringPlanTarget {
    pub family: StringFamilyId,
    pub players: u16,
    pub low_extension: bool,
}

impl Default for StringPlanTarget {
    fn default() -> Self {
        Self {
            family: StringFamilyId::Violin,
            players: 1,
            low_extension: false,
        }
    }
}

/// Extracts a [`StringPlanTarget`] when `device` is a `synth.string_instrument`.
pub fn string_target_for_device(device: &DeviceInstanceSpec) -> Option<StringPlanTarget> {
    if device.spec.type_id != p::TYPE_ID {
        return None;
    }
    let param = |idx: usize, default: f32| {
        device
            .param_values
            .iter()
            .find(|(i, _)| i.0 as usize == idx)
            .map_or(default, |(_, v)| *v)
    };
    let family = StringFamilyId::from_param(param(p::FAMILY, 0.0));
    let players = (param(p::PLAYERS, 1.0).round() as i32).clamp(1, 16) as u16;
    Some(StringPlanTarget {
        family,
        players,
        low_extension: family == StringFamilyId::Contrabass,
    })
}

/// Planned realization of one tone, for inspection and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct PlannedStringNote {
    pub tone_id: DefId,
    pub string_idx: u8,
    pub hand_position: f64,
    pub bow_dir: BowDirection,
    pub bow_span_id: u32,
    pub technique: StringTechnique,
    pub warnings: Vec<String>,
}

/// Complete marked-up plan report produced by [`plan_string_performance`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StringPlanReport {
    pub notes: Vec<PlannedStringNote>,
    pub warnings: Vec<String>,
}

/// Parsed articulation payload from a `+`-joined `TonePerformanceMeta.articulation` string.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedStringArticulation {
    pub technique: StringTechnique,
    pub mute_grams: Option<f32>,
    pub warnings: Vec<String>,
}

/// Parses a `+`-joined articulation string (e.g. `"spiccato+down+sul_g+harm(2)"`)
/// into a typed [`StringTechnique`], resolving `@sul_*` against the target family.
pub fn parse_string_technique(
    raw: &str,
    family: StringFamilyId,
    low_extension: bool,
) -> ParsedStringArticulation {
    let mut out = ParsedStringArticulation::default();
    let pcs = family.string_pitch_classes(low_extension);

    let find_string_pc = |pc: u8| -> Option<u8> {
        pcs.iter().position(|&c| c == pc).map(|i| i as u8)
    };

    for tok in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        let (base, arg) = match lower.find('(') {
            Some(i) if lower.ends_with(')') => (&lower[..i], Some(lower[i + 1..lower.len() - 1].trim())),
            _ => (lower.as_str(), None),
        };
        match base {
            // Strokes
            "legato" | "slur" => out.technique.stroke = Some(StringStroke::Legato),
            "detache" => out.technique.stroke = Some(StringStroke::Detache),
            "martele" => out.technique.stroke = Some(StringStroke::Martele),
            "marcato" | "accent" => out.technique.stroke = Some(StringStroke::Marcato),
            "staccato" | "stacc" => out.technique.stroke = Some(StringStroke::Staccato),
            "spiccato" | "spicc" => out.technique.stroke = Some(StringStroke::Spiccato),
            "sautille" => out.technique.stroke = Some(StringStroke::Sautille),
            "ricochet" => {
                let n = arg
                    .and_then(|a| a.parse::<u8>().ok())
                    .unwrap_or(3)
                    .clamp(2, 8);
                out.technique.stroke = Some(StringStroke::Ricochet(n));
            }
            "loure" | "portato" | "tenuto" => out.technique.stroke = Some(StringStroke::Loure),
            "tremolo" => {
                if arg.is_some_and(|a| !a.is_empty() && a != "0") {
                    out.technique.stroke = Some(StringStroke::TremoloMeasured);
                } else {
                    out.technique.stroke = Some(StringStroke::TremoloUnmeasured);
                }
            }
            "col_legno" | "clb" => out.technique.stroke = Some(StringStroke::ColLegnoBattuto),
            "clt" => out.technique.stroke = Some(StringStroke::ColLegnoTratto),
            "pizz" | "pizzicato" => out.technique.stroke = Some(StringStroke::Pizzicato),
            "snap" | "snap_pizz" | "bartok" => {
                out.technique.stroke = Some(StringStroke::SnapPizzicato);
            }
            "lh_pizz" => out.technique.stroke = Some(StringStroke::LeftHandPizzicato),

            // Bow direction
            "down" | "down_bow" => out.technique.bow_dir = BowDirection::Down,
            "up" | "up_bow" => out.technique.bow_dir = BowDirection::Up,
            "retake" => out.technique.bow_dir = BowDirection::Retake,

            // Contact zone
            "ord" | "ordinario" | "nat" => {
                out.technique.contact_zone = StringContactZone::Ordinario;
            }
            "pont" | "sul_pont" | "ponticello" | "sul_ponticello" => {
                out.technique.contact_zone = StringContactZone::SulPonticello;
            }
            "tasto" | "sul_tasto" => {
                out.technique.contact_zone = StringContactZone::SulTasto;
            }
            "flautando" => out.technique.contact_zone = StringContactZone::Flautando,

            // String constraints
            "open" => out.technique.string_constraint = StringConstraint::Open,
            "stopped" => out.technique.string_constraint = StringConstraint::Stopped,
            "sul_c" | "sul_g" | "sul_d" | "sul_a" | "sul_e" => {
                let pc = match base {
                    "sul_c" => 0,
                    "sul_g" => 7,
                    "sul_d" => 2,
                    "sul_a" => 9,
                    _ => 4,
                };
                if let Some(s) = find_string_pc(pc) {
                    out.technique.string_constraint = StringConstraint::Required(s);
                } else {
                    out.warnings.push(format!(
                        "`@{base}` is not an open string on {:?}; ignoring string constraint",
                        family
                    ));
                }
            }

            // Harmonics
            "harm" | "harmonic" => {
                out.technique.harmonic = match arg {
                    None => StringHarmonic::Natural(2),
                    Some(a) => {
                        if let Some(st) = a.strip_suffix("st").and_then(|n| n.trim().parse::<u8>().ok()) {
                            StringHarmonic::Artificial(st.clamp(3, 7))
                        } else if let Some(rest) = a.strip_prefix("artificial,") {
                            let iv = rest.trim().parse::<u8>().unwrap_or(5).clamp(3, 7);
                            StringHarmonic::Artificial(iv)
                        } else if let Ok(n) = a.parse::<u8>() {
                            StringHarmonic::Natural(n.clamp(2, 8))
                        } else {
                            StringHarmonic::Natural(2)
                        }
                    }
                };
            }

            // Vibrato
            "non_vib" | "senza_vib" => out.technique.vibrato_mode = StringVibratoMode::Senza,
            "molto_vib" => out.technique.vibrato_mode = StringVibratoMode::Molto,
            "vib" => out.technique.vibrato_mode = StringVibratoMode::Auto,

            // Mute
            "sordino" | "con_sordino" => {
                out.technique.mute = StringMuteState::On;
                if let Some(g) = arg.and_then(|a| a.parse::<f32>().ok()).filter(|g| g.is_finite() && *g > 0.0) {
                    out.mute_grams = Some(g.clamp(0.0, 15.0));
                }
            }
            "senza_sordino" | "senza_sord" => {
                out.technique.mute = StringMuteState::Off;
            }
            _ => {}
        }
    }
    out
}

/// Rest gap separating independent phrase windows for the Viterbi solver.
const PHRASE_BREAK_S: f64 = 0.35;
/// Maximum phrase window length for bounded DP.
const MAX_PHRASE_WINDOW: usize = 64;
/// Nominal finite bow duration in seconds at mf before a forced bow reversal note.
const MAX_BOW_SECONDS: f64 = 4.5;

fn string_cost(
    pitch: f64,
    string_idx: usize,
    open_strings: &[u8],
    max_reach: f64,
    constraint: StringConstraint,
    harmonic: StringHarmonic,
) -> (f64, Option<String>) {
    let open = f64::from(open_strings[string_idx]);
    // For natural harmonics, the written sounding pitch sits 12*log2(n) above open.
    let effective_pitch = match harmonic {
        StringHarmonic::None => pitch,
        StringHarmonic::Natural(n) => pitch - 12.0 * f64::from(n.max(2)).log2(),
        StringHarmonic::Artificial(_) => pitch - 24.0,
    };
    let pos = effective_pitch - open;
    let is_open = pos.abs() < 0.05;
    let mut cost = 0.0;
    let mut warn = None;

    if pos < -0.05 {
        // Pitch lies below this string's open pitch!
        cost += 1000.0 + (-pos) * 50.0;
        if matches!(constraint, StringConstraint::Required(s) if usize::from(s) == string_idx) {
            warn = Some(format!(
                "pitch MIDI {pitch:.1} is below required string {string_idx} (open MIDI {open})"
            ));
        }
    } else if pos > max_reach {
        cost += 200.0 + (pos - max_reach) * 20.0;
        if matches!(constraint, StringConstraint::Required(s) if usize::from(s) == string_idx) {
            warn = Some(format!(
                "pitch MIDI {pitch:.1} exceeds comfortable reach on string {string_idx}"
            ));
        }
    } else {
        // Mild preference for lower hand positions (1st-4th position).
        cost += if pos <= 7.0 {
            pos * 0.08
        } else if pos <= 14.0 {
            0.56 + (pos - 7.0) * 0.25
        } else {
            2.31 + (pos - 14.0) * 0.65
        };
    }

    match constraint {
        StringConstraint::Required(req) => {
            if usize::from(req) != string_idx {
                cost += 5000.0;
            }
        }
        StringConstraint::Prefer(pref) => {
            if usize::from(pref) != string_idx {
                cost += 6.0;
            }
        }
        StringConstraint::Open => {
            if is_open {
                cost -= 2.0;
            } else {
                cost += 500.0;
            }
        }
        StringConstraint::Stopped => {
            if is_open {
                cost += 120.0;
            }
        }
        StringConstraint::Auto => {
            // Slight preference for stopped notes on non-lowest strings when vibrato is usual,
            // while keeping open strings cheap when ergonomic.
            if is_open && string_idx > 0 {
                cost += 0.35;
            }
        }
    }
    (cost, warn)
}

/// Solves optimal string assignments over a single phrase slice using Viterbi DP.
fn solve_phrase_strings(
    tones: &[PerformedTone],
    parsed: &[ParsedStringArticulation],
    target: StringPlanTarget,
) -> (Vec<u8>, Vec<Vec<String>>) {
    let open = target.family.open_strings(target.low_extension);
    let max_reach = target.family.max_reach_semitones();
    let n_str = open.len();
    let n = tones.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }

    // DP tables: dp[i][s] = min cost ending on tone i using string s.
    let mut dp = vec![vec![f64::INFINITY; n_str]; n];
    let mut back = vec![vec![0usize; n_str]; n];
    let mut warnings = vec![Vec::new(); n];

    // Check feasibility of @open globally per tone.
    for i in 0..n {
        if parsed[i].technique.string_constraint == StringConstraint::Open
            && !open.iter().any(|&o| (tones[i].pitch_midi - f64::from(o)).abs() < 0.05)
        {
            warnings[i].push(format!(
                "`@open` requested on MIDI {:.1}, which is not an open string on {:?}",
                tones[i].pitch_midi, target.family
            ));
        }
    }

    for (s, cell) in dp[0].iter_mut().enumerate().take(n_str) {
        let (c, w) = string_cost(
            tones[0].pitch_midi,
            s,
            open,
            max_reach,
            parsed[0].technique.string_constraint,
            parsed[0].technique.harmonic,
        );
        *cell = c;
        if let Some(msg) = w {
            warnings[0].push(msg);
        }
    }

    for i in 1..n {
        let same_voicing = tones[i].voicing_id == tones[i - 1].voicing_id
            || (tones[i].onset.0 - tones[i - 1].onset.0).abs() < 0.002;
        let is_tied = tones[i].tie_from.is_some();

        for s in 0..n_str {
            let (unary, w) = string_cost(
                tones[i].pitch_midi,
                s,
                open,
                max_reach,
                parsed[i].technique.string_constraint,
                parsed[i].technique.harmonic,
            );
            if let Some(msg) = w {
                warnings[i].push(msg);
            }
            let pos_cur = (tones[i].pitch_midi - f64::from(open[s])).max(0.0);

            let mut best_cost = f64::INFINITY;
            let mut best_prev = 0usize;
            for ps in 0..n_str {
                let pos_prev = (tones[i - 1].pitch_midi - f64::from(open[ps])).max(0.0);
                let mut trans = 0.0;
                if same_voicing && target.players == 1 {
                    // Soloist cannot stop two different simultaneous pitches on the same string!
                    if s == ps && (tones[i].pitch_midi - tones[i - 1].pitch_midi).abs() > 0.05 {
                        trans += 2000.0;
                    }
                    // Adjacent strings are natural for double stops; skipping strings is harder.
                    let s_diff = s.abs_diff(ps);
                    if s_diff > 1 {
                        trans += 4.0 * (s_diff - 1) as f64;
                    }
                } else {
                    let s_diff = s.abs_diff(ps) as f64;
                    let shift = (pos_cur - pos_prev).abs();
                    // String crossing cost + hand shift cost.
                    trans += s_diff * 0.65 + shift * 0.45;
                    if s_diff > 1.0 {
                        // Skipping across a string costs extra.
                        trans += (s_diff - 1.0) * 1.2;
                    }
                    if is_tied && s == ps && (tones[i].pitch_midi - tones[i - 1].pitch_midi).abs() > 0.05 {
                        // Fingered slurs on the same string feel very natural when within a 4th.
                        trans -= 0.35;
                    }
                }
                let total = dp[i - 1][ps] + trans + unary;
                if total < best_cost {
                    best_cost = total;
                    best_prev = ps;
                }
            }
            dp[i][s] = best_cost;
            back[i][s] = best_prev;
        }
    }

    // Backtrack best terminal state.
    let mut best_s = 0usize;
    let mut best_val = f64::INFINITY;
    for (s, &val) in dp[n - 1].iter().enumerate().take(n_str) {
        if val < best_val {
            best_val = val;
            best_s = s;
        }
    }

    let mut assigned = vec![0u8; n];
    assigned[n - 1] = best_s as u8;
    for i in (1..n).rev() {
        assigned[i - 1] = back[i][assigned[i] as usize] as u8;
    }

    // Warn on impossible solo same-string double stops if DP had no choice.
    if target.players == 1 {
        for i in 1..n {
            let same_voicing = tones[i].voicing_id == tones[i - 1].voicing_id
                || (tones[i].onset.0 - tones[i - 1].onset.0).abs() < 0.002;
            if same_voicing
                && assigned[i] == assigned[i - 1]
                && (tones[i].pitch_midi - tones[i - 1].pitch_midi).abs() > 0.05
            {
                warnings[i].push(format!(
                    "simultaneous tones MIDI {:.1} and {:.1} forced onto same string {}",
                    tones[i - 1].pitch_midi, tones[i].pitch_midi, assigned[i]
                ));
            }
        }
    }

    (assigned, warnings)
}

fn is_plucked(stroke: Option<StringStroke>) -> bool {
    matches!(
        stroke,
        Some(StringStroke::Pizzicato | StringStroke::SnapPizzicato | StringStroke::LeftHandPizzicato)
    )
}

/// Runs the phrase-bounded string performance planner over a [`PerformedPart`],
/// appending `StringTechniqueSet` and `StringLaneRamp` gestures into
/// `performed.extra_gestures` and returning the inspectable [`StringPlanReport`].
pub fn plan_string_performance(
    performed: &mut PerformedPart,
    perf: Option<&PartPerformanceData>,
    target: StringPlanTarget,
) -> StringPlanReport {
    let mut report = StringPlanReport::default();
    let n = performed.tones.len();
    if n == 0 {
        return report;
    }

    // 1. Parse per-tone articulation strings.
    let parsed: Vec<ParsedStringArticulation> = performed
        .tones
        .iter()
        .map(|t| {
            let raw = performed
                .tone_meta
                .get(&t.tone_id)
                .and_then(|m| m.articulation.as_deref())
                .unwrap_or("");
            parse_string_technique(raw, target.family, target.low_extension)
        })
        .collect();

    // 2. Partition tones into phrase windows and solve string assignments via Viterbi DP.
    let mut assigned_strings = vec![0u8; n];
    let mut per_note_warnings: Vec<Vec<String>> = parsed.iter().map(|p| p.warnings.clone()).collect();

    let mut start = 0usize;
    while start < n {
        let mut end = start + 1;
        while end < n && (end - start) < MAX_PHRASE_WINDOW {
            let gap = performed.tones[end].onset.0 - performed.tones[end - 1].release.0;
            if gap > PHRASE_BREAK_S {
                break;
            }
            end += 1;
        }
        let (strings, warns) = solve_phrase_strings(
            &performed.tones[start..end],
            &parsed[start..end],
            target,
        );
        for (k, s) in strings.into_iter().enumerate() {
            assigned_strings[start + k] = s;
        }
        for (k, w) in warns.into_iter().enumerate() {
            per_note_warnings[start + k].extend(w);
        }
        start = end;
    }

    // 3. Plan BowSpans, finite bow-length budget, and alternating Down/Up directions.
    let open = target.family.open_strings(target.low_extension);
    let mut current_bow_dir = BowDirection::Down;
    let mut current_span_id = 0u32;
    let mut span_elapsed_s = 0.0f64;
    let mut last_bowed_voicing: Option<DefId> = None;
    let mut last_bowed_onset: Option<f64> = None;

    // Index tones by DefId so we can check tied predecessors.
    let tone_index: BTreeMap<DefId, usize> = performed
        .tones
        .iter()
        .enumerate()
        .map(|(i, t)| (t.tone_id, i))
        .collect();

    for i in 0..n {
        let tone = &performed.tones[i];
        let mut tech = parsed[i].technique;
        let string_idx = assigned_strings[i];
        let hand_position = (tone.pitch_midi - f64::from(open[usize::from(string_idx)])).max(0.0);
        let dur_s = (tone.release.0 - tone.onset.0).max(0.0);

        // Apply resolved string index when constraint was Auto/Open/Stopped/Prefer.
        if matches!(
            tech.string_constraint,
            StringConstraint::Auto | StringConstraint::Open | StringConstraint::Stopped | StringConstraint::Prefer(_)
        ) {
            tech.string_constraint = StringConstraint::Required(string_idx);
        }

        let explicit_bow_change = tech.bow_dir == BowDirection::Retake
            || (tech.bow_dir != BowDirection::Auto
                && (current_span_id == 0 || tech.bow_dir != current_bow_dir));
        let same_voicing_bowed = current_span_id > 0
            && (last_bowed_voicing == Some(tone.voicing_id)
                || last_bowed_onset.is_some_and(|t0| (tone.onset.0 - t0).abs() < 0.002));

        if tech.stroke == Some(StringStroke::LeftHandPizzicato) {
            // Left-hand pizzicato plucks its string without interrupting an active bow.
            tech.bow_span_id = 0;
            tech.bow_dir = BowDirection::Auto;
        } else if is_plucked(tech.stroke) {
            // Right-hand plucked notes break any active bow span.
            current_span_id = 0;
            span_elapsed_s = 0.0;
            last_bowed_voicing = None;
            last_bowed_onset = None;
            tech.bow_span_id = 0;
            tech.bow_dir = BowDirection::Auto;
        } else if same_voicing_bowed {
            // Simultaneous bowed chord tones share the same bow span & direction.
            tech.bow_span_id = current_span_id;
            tech.bow_dir = current_bow_dir;
        } else {
            let tied_to_prev = tone
                .tie_from
                .and_then(|tf| tone_index.get(&tf.prev_tone).copied())
                .is_some();
            let prev_legato_slur = i > 0
                && !is_plucked(parsed[i - 1].technique.stroke)
                && matches!(tech.stroke, Some(StringStroke::Legato | StringStroke::Loure))
                && (tone.onset.0 - performed.tones[i - 1].release.0) <= 0.025;

            let budget = MAX_BOW_SECONDS / f64::from(tone.velocity.clamp(0.25, 1.0));
            let over_budget = span_elapsed_s + dur_s > budget && current_span_id > 0;

            if (tied_to_prev || prev_legato_slur)
                && !explicit_bow_change
                && !over_budget
                && current_span_id > 0
            {
                // Continue uninterrupted inside the active BowSpan!
                tech.bow_span_id = current_span_id;
                tech.bow_dir = BowDirection::Auto;
                span_elapsed_s += dur_s;
            } else {
                // Start a fresh BowSpan.
                current_span_id = current_span_id.wrapping_add(1).max(1);
                span_elapsed_s = dur_s;
                let dir = match tech.bow_dir {
                    BowDirection::Down => BowDirection::Down,
                    BowDirection::Up => BowDirection::Up,
                    BowDirection::Retake => BowDirection::Retake,
                    BowDirection::Auto => {
                        if last_bowed_onset.is_none() {
                            BowDirection::Down
                        } else {
                            match current_bow_dir {
                                BowDirection::Down | BowDirection::Retake => BowDirection::Up,
                                BowDirection::Up | BowDirection::Auto => BowDirection::Down,
                            }
                        }
                    }
                };
                if over_budget && (tied_to_prev || prev_legato_slur) {
                    per_note_warnings[i].push(format!(
                        "slurred span exceeded finite bow length ({budget:.1}s); inserted bow change"
                    ));
                }
                tech.bow_dir = dir;
                tech.bow_span_id = current_span_id;
                current_bow_dir = match dir {
                    BowDirection::Retake => BowDirection::Down,
                    other => other,
                };
            }
            last_bowed_voicing = Some(tone.voicing_id);
            last_bowed_onset = Some(tone.onset.0);
        }

        // Emit explicit mute_grams ramp if `@sordino(g)` specified a mass.
        if let Some(grams) = parsed[i].mute_grams {
            performed.extra_gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target: StringLaneTarget::AllPlayers,
                    param: ParamIdx(p::MUTE_GRAMS as u16),
                    value: grams,
                    duration_frames: 0,
                },
            ));
        }

        // Emit typed StringTechniqueSet gesture right at tone onset.
        performed.extra_gestures.push((
            tone.onset,
            GestureKind::StringTechniqueSet {
                player_id: u16::MAX,
                string_idx: Some(string_idx),
                technique: tech,
            },
        ));

        for w in &per_note_warnings[i] {
            report.warnings.push(w.clone());
        }
        report.notes.push(PlannedStringNote {
            tone_id: tone.tone_id,
            string_idx,
            hand_position,
            bow_dir: tech.bow_dir,
            bow_span_id: tech.bow_span_id,
            technique: tech,
            warnings: std::mem::take(&mut per_note_warnings[i]),
        });
    }

    // 4. Unify `with vibrato(rate, depth, delay)` onto per-string StringLaneRamp
    //    gestures (rate + delayed depth ramp) instead of global PitchBend LFOs.
    if let Some(perf_data) = perf {
        emit_unified_string_vibrato(performed, perf_data, &report.notes);
    }

    report
}

fn find_vibrato_modifier(modifiers: &[PerformModifier]) -> Option<(f64, f64, f64)> {
    modifiers.iter().rev().find_map(|m| match *m {
        PerformModifier::Vibrato {
            rate_hz,
            depth_cents,
            delay_s,
        } => Some((rate_hz, depth_cents, delay_s)),
        _ => None,
    })
}

fn emit_unified_string_vibrato(
    performed: &mut PerformedPart,
    perf: &PartPerformanceData,
    planned: &[PlannedStringNote],
) {
    let part_vib = find_vibrato_modifier(&perf.modifiers);
    let mut tone_scope_vib: BTreeMap<DefId, (f64, f64, f64)> = BTreeMap::new();
    for scope in &perf.scopes {
        if let Some(vib) = find_vibrato_modifier(&scope.modifiers) {
            for &tid in &scope.tones {
                tone_scope_vib.insert(tid, vib);
            }
        }
    }
    if part_vib.is_none() && tone_scope_vib.is_empty() {
        return;
    }

    for (tone, plan) in performed.tones.iter().zip(planned) {
        let Some((rate_hz, depth_cents, delay_s)) =
            tone_scope_vib.get(&tone.tone_id).copied().or(part_vib)
        else {
            continue;
        };
        if plan.technique.vibrato_mode == StringVibratoMode::Senza {
            continue;
        }
        let target = StringLaneTarget::String {
            player: 0,
            string: plan.string_idx,
        };
        let dur_s = (tone.release.0 - tone.onset.0).max(0.0);
        performed.extra_gestures.push((
            tone.onset,
            GestureKind::StringLaneRamp {
                target,
                param: ParamIdx(p::VIBRATO_RATE as u16),
                value: rate_hz.clamp(2.0, 9.0) as f32,
                duration_frames: 0,
            },
        ));
        if delay_s > 0.005 && dur_s > delay_s {
            performed.extra_gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: 0.0,
                    duration_frames: 0,
                },
            ));
            let swell_s = (dur_s - delay_s).clamp(0.02, 0.15);
            performed
                .extra_string_ramps
                .push(crate::program::TimedStringLaneRamp {
                    at: Seconds(tone.onset.0 + delay_s),
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: depth_cents.clamp(0.0, 60.0) as f32,
                    duration: Seconds(swell_s),
                });
        } else {
            performed.extra_gestures.push((
                tone.onset,
                GestureKind::StringLaneRamp {
                    target,
                    param: ParamIdx(p::VIBRATO_DEPTH as u16),
                    value: depth_cents.clamp(0.0, 60.0) as f32,
                    duration_frames: 0,
                },
            ));
        }
    }
}

/// Checks if any tone metadata in `tone_meta` carries a non-empty articulation string.
pub fn has_string_articulations(tone_meta: &BTreeMap<DefId, TonePerformanceMeta>) -> bool {
    tone_meta
        .values()
        .any(|m| m.articulation.as_deref().is_some_and(|a| !a.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{ScoreTick, TickSpan, TieFrom};

    fn tone(id: u64, voicing: u64, onset: f64, release: f64, midi: f64, tie: Option<u64>) -> PerformedTone {
        PerformedTone {
            tone_id: DefId(id),
            voicing_id: DefId(voicing),
            tick_span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(960_000),
            },
            onset: Seconds(onset),
            release: Seconds(release),
            pitch_midi: midi,
            velocity: 0.8,
            tie_from: tie.map(|prev| TieFrom {
                prev_tone: DefId(prev),
                glide: Seconds(0.0),
            }),
            phones: Vec::new(),
            lyric: String::new(),
        }
    }

    #[test]
    fn parses_compound_string_articulations() {
        let p = parse_string_technique(
            "spiccato+down+sul_g+harm(2)+pont+non_vib+sordino(3.2)",
            StringFamilyId::Violin,
            false,
        );
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
        assert_eq!(p.technique.stroke, Some(StringStroke::Spiccato));
        assert_eq!(p.technique.bow_dir, BowDirection::Down);
        assert_eq!(p.technique.string_constraint, StringConstraint::Required(0));
        assert_eq!(p.technique.harmonic, StringHarmonic::Natural(2));
        assert_eq!(p.technique.contact_zone, StringContactZone::SulPonticello);
        assert_eq!(p.technique.vibrato_mode, StringVibratoMode::Senza);
        assert_eq!(p.technique.mute, StringMuteState::On);
        assert_eq!(p.mute_grams, Some(3.2));

        let art = parse_string_technique("ricochet(4)+harm(5st)+sul_e", StringFamilyId::Cello, false);
        assert_eq!(art.technique.stroke, Some(StringStroke::Ricochet(4)));
        assert_eq!(art.technique.harmonic, StringHarmonic::Artificial(5));
        assert!(!art.warnings.is_empty(), "cello has no E string");
    }

    #[test]
    fn viterbi_respects_open_stopped_sul_and_avoids_same_string_double_stops() {
        let mut part = PerformedPart {
            tones: vec![
                // Open D3 on cello (string 2 = MIDI 50)
                tone(1, 1, 0.0, 0.5, 50.0, None),
                // Stopped D3 on cello (forced to G string = string 1 = MIDI 43)
                tone(2, 2, 0.6, 1.1, 50.0, None),
                // Double stop A3 (57) + D3 (50) simultaneously on solo cello -> distinct strings!
                tone(3, 3, 1.2, 2.0, 50.0, None),
                tone(4, 3, 1.2, 2.0, 57.0, None),
            ],
            allocations: vec![(0, false), (0, false), (0, false), (1, false)],
            tone_meta: BTreeMap::from([
                (DefId(1), TonePerformanceMeta { articulation: Some("open".into()), ..Default::default() }),
                (DefId(2), TonePerformanceMeta { articulation: Some("stopped".into()), ..Default::default() }),
            ]),
            extra_gestures: Vec::new(),
            extra_string_ramps: Vec::new(),
            warnings: Vec::new(),
        };
        let report = plan_string_performance(
            &mut part,
            None,
            StringPlanTarget {
                family: StringFamilyId::Cello,
                players: 1,
                low_extension: false,
            },
        );
        assert_eq!(report.notes[0].string_idx, 2); // open D3
        assert_eq!(report.notes[1].string_idx, 1); // stopped D3 on G
        assert_ne!(report.notes[2].string_idx, report.notes[3].string_idx); // double stop on distinct strings
    }

    #[test]
    fn bow_span_shares_slurs_and_honors_mid_hold_reversal() {
        let mut part = PerformedPart {
            tones: vec![
                tone(1, 1, 0.0, 0.5, 50.0, None),
                tone(2, 2, 0.5, 1.0, 52.0, Some(1)), // tied slur -> same bow span
                tone(3, 3, 1.0, 1.5, 52.0, Some(2)), // explicit @up -> new bow span reversal!
                tone(4, 4, 1.6, 2.0, 55.0, None),    // detached -> alternates to Down
                tone(5, 5, 2.0, 2.5, 55.0, Some(4)), // tied same-direction @down -> same bow span!
            ],
            allocations: vec![(0, false), (0, true), (0, true), (0, false), (0, true)],
            tone_meta: BTreeMap::from([
                (DefId(1), TonePerformanceMeta { articulation: Some("down".into()), ..Default::default() }),
                (DefId(3), TonePerformanceMeta { articulation: Some("up".into()), ..Default::default() }),
                (DefId(5), TonePerformanceMeta { articulation: Some("down".into()), ..Default::default() }),
            ]),
            extra_gestures: Vec::new(),
            extra_string_ramps: Vec::new(),
            warnings: Vec::new(),
        };
        let report = plan_string_performance(
            &mut part,
            None,
            StringPlanTarget {
                family: StringFamilyId::Cello,
                players: 1,
                low_extension: false,
            },
        );
        assert_eq!(report.notes[0].bow_dir, BowDirection::Down);
        assert_eq!(report.notes[0].bow_span_id, report.notes[1].bow_span_id);
        assert_ne!(report.notes[1].bow_span_id, report.notes[2].bow_span_id);
        assert_eq!(report.notes[2].bow_dir, BowDirection::Up);
        assert_eq!(report.notes[3].bow_dir, BowDirection::Down);
        assert_eq!(report.notes[3].bow_span_id, report.notes[4].bow_span_id);
    }

    #[test]
    fn simultaneous_arco_and_lh_pizz_preserve_bow_span_in_both_orders() {
        for (lower_art, upper_art, bowed_idx, pizz_idx) in [
            ("sul_d", "lh_pizz", 0, 1),
            ("lh_pizz", "sul_a", 1, 0),
        ] {
            let mut part = PerformedPart {
                tones: vec![
                    tone(1, 1, 0.0, 1.0, 62.0, None),
                    tone(2, 1, 0.0, 1.0, 69.0, None),
                ],
                allocations: vec![(0, false), (1, false)],
                tone_meta: BTreeMap::from([
                    (DefId(1), TonePerformanceMeta { articulation: Some(lower_art.into()), ..Default::default() }),
                    (DefId(2), TonePerformanceMeta { articulation: Some(upper_art.into()), ..Default::default() }),
                ]),
                extra_gestures: Vec::new(),
                extra_string_ramps: Vec::new(),
                warnings: Vec::new(),
            };
            let report = plan_string_performance(
                &mut part,
                None,
                StringPlanTarget {
                    family: StringFamilyId::Violin,
                    players: 1,
                    low_extension: false,
                },
            );
            assert_ne!(report.notes[0].string_idx, report.notes[1].string_idx);
            assert!(report.notes[bowed_idx].bow_span_id >= 1);
            assert_eq!(report.notes[pizz_idx].bow_span_id, 0);
            assert_eq!(report.notes[pizz_idx].technique.stroke, Some(StringStroke::LeftHandPizzicato));
        }
    }

    #[test]
    fn vibrato_swell_scales_with_render_sample_rate() {
        let mut part = PerformedPart {
            tones: vec![tone(1, 1, 0.0, 1.0, 55.0, None)],
            allocations: vec![(0, false)],
            tone_meta: BTreeMap::new(),
            extra_gestures: Vec::new(),
            extra_string_ramps: Vec::new(),
            warnings: Vec::new(),
        };
        let perf = PartPerformanceData {
            modifiers: vec![PerformModifier::Vibrato {
                rate_hz: 5.5,
                depth_cents: 35.0,
                delay_s: 0.2,
            }],
            ..Default::default()
        };
        let _ = plan_string_performance(
            &mut part,
            Some(&perf),
            StringPlanTarget {
                family: StringFamilyId::Cello,
                players: 1,
                low_extension: false,
            },
        );
        assert_eq!(part.extra_string_ramps.len(), 1);
        let spine = muz_types::FormSpine::default();
        for sr in [44_100u32, 48_000, 96_000] {
            let evs = crate::lower_performed_to_gestures(&part, &[], None, &spine, sr, 0, sr);
            let swell = evs.iter().find_map(|e| match e.kind {
                GestureKind::StringLaneRamp { duration_frames, .. } if duration_frames > 0 => Some(duration_frames),
                _ => None,
            }).expect("swell ramp");
            let expected = (0.15 * f64::from(sr)).round() as u32;
            assert!((i64::from(swell) - i64::from(expected)).abs() <= 1, "sr={sr}: {swell} vs {expected}");
        }
    }
}
