//! The `mz eval --json` report: the compiled piece, its timeline, the
//! performed tones of every part, and the checks that fail.

use crate::check_report::MetricRow;
use crate::errors::compile_failed;
use anyhow::Result;
use muz_perform::{
    PerformancePlan, PerformedTone, Realization, StolenVoice, StringPlanReport, TimedStringLaneRamp,
};
use muz_score::{
    PartPerformanceData, PartScore,
    perf_meta::{ExpressCurve, TonePerformanceMeta, VocalNoteMeta},
};
use muz_types::{
    AutomationSegment, ChordSpec, FormSpine, GateMetric, GestureKind, Meter, PitchClass, ScoreTick,
    SectionSpine, SessionTopology, TempoCurve, TieFrom,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The whole `mz eval --json` document.
#[derive(Serialize)]
pub(crate) struct EvalReport<'a> {
    recording_identity: muz_proto::RecordingIdentity,
    piece: &'a str,
    loaded_files: &'a [PathBuf],
    membership: &'a muz_score::LoadReport,
    topology: &'a SessionTopology,
    parts: BTreeMap<&'a str, &'a PartScore>,
    part_performance: BTreeMap<&'a str, &'a PartPerformanceData>,
    timeline: Timeline<'a>,
    /// The generic projection used by score checks, keyed by part id.
    performed: BTreeMap<&'a str, PerformedJson<'a>>,
    target_performances: BTreeMap<String, PerformedJson<'a>>,
    track_performances: BTreeMap<&'a str, String>,
    ambiguous_parts: BTreeMap<&'a str, Vec<String>>,
    /// The checks that fail, as `mz check --json` rows. `mz eval` shows them
    /// and still succeeds: `mz check` is the gate.
    failing_checks: Vec<MetricRow<'a>>,
}

/// The form in seconds: sections with their harmony, and automation.
#[derive(Serialize)]
struct Timeline<'a> {
    /// End of the last section.
    total_s: f64,
    tail_s: Option<f64>,
    ppq: i64,
    bars: Vec<BarJson<'a>>,
    local_bars: BTreeMap<&'a str, Vec<BarJson<'a>>>,
    export_tail: Option<TailJson>,
    sections: Vec<SectionJson<'a>>,
    automations: Vec<AutomationJson<'a>>,
}

#[derive(Serialize)]
struct IntervalJson {
    start_tick: ScoreTick,
    end_tick: ScoreTick,
    start_s: f64,
    end_s: f64,
}

#[derive(Serialize)]
struct BarJson<'a> {
    section: &'a str,
    bar: u32,
    section_bar: u32,
    meter: Meter,
    #[serde(flatten)]
    interval: IntervalJson,
    beats: Vec<IntervalJson>,
}

#[derive(Serialize)]
struct TailJson {
    #[serde(flatten)]
    interval: IntervalJson,
    bpm: f64,
    meter: Meter,
    until_silent: bool,
}

fn bars_json<'a>(spine: &'a FormSpine, part: Option<&str>) -> Vec<BarJson<'a>> {
    let interval = |start_tick, end_tick| IntervalJson {
        start_tick,
        end_tick,
        start_s: spine.ticks_to_seconds(start_tick).0,
        end_s: spine.ticks_to_seconds(end_tick).0,
    };
    spine
        .bar_map(part)
        .entries()
        .iter()
        .map(|entry| {
            let bar = entry.bar;
            BarJson {
                section: &spine.sections[entry.section_index].id,
                bar: entry.number,
                section_bar: entry.section_bar,
                meter: bar.meter,
                interval: interval(bar.start, bar.end),
                beats: bar
                    .beats()
                    .map(|span| interval(span.start, span.end))
                    .collect(),
            }
        })
        .collect()
}

#[derive(Serialize)]
struct SectionJson<'a> {
    id: &'a str,
    start_tick: i64,
    end_tick: i64,
    start_s: f64,
    end_s: f64,
    meter: &'a Meter,
    meter_changes: &'a [(ScoreTick, Meter)],
    tempo: &'a TempoCurve,
    harmony: Vec<HarmonyJson<'a>>,
}

/// One chord change. Every chord field is `null` inside an `NC` span.
#[derive(Serialize)]
struct HarmonyJson<'a> {
    at_tick: i64,
    at_s: f64,
    symbol: Option<&'a str>,
    root: Option<&'a PitchClass>,
    bass: Option<&'a PitchClass>,
    intervals_semitones: Option<&'a [u8]>,
}

/// One automation segment. Automation runs on through the export tail, so
/// its times do not stop at the end of the form.
#[derive(Serialize)]
struct AutomationJson<'a> {
    target_node: u32,
    node_path: &'a str,
    param: u16,
    start_tick: i64,
    end_tick: i64,
    start_s: f64,
    end_s: f64,
    from_value: f32,
    to_value: f32,
    smooth: bool,
    waypoints: Vec<WaypointJson>,
}

#[derive(Serialize)]
struct WaypointJson {
    tick: i64,
    time_s: f64,
    value: f32,
    smooth: bool,
}

/// One part as performed.
#[derive(Serialize)]
struct PerformedJson<'a> {
    name: String,
    part: &'a str,
    max_voices: u16,
    release_tail_s: Option<f64>,
    allocations: &'a [(u16, bool)],
    stolen: &'a [StolenVoice],
    string_plan: Option<&'a StringPlanReport>,
    string_ramps: &'a [TimedStringLaneRamp],
    tones: Vec<ToneJson<'a>>,
    /// Score-level gestures, in time order.
    gestures: Vec<GestureJson>,
}

#[derive(Serialize)]
struct ToneJson<'a> {
    tone_id: u64,
    score_tone_id: u64,
    voicing_id: u64,
    start_tick: i64,
    end_tick: i64,
    onset_s: f64,
    release_s: f64,
    dur_s: f64,
    pitch_midi: f64,
    velocity: f32,
    tie_from: Option<TieFrom>,
    /// The syllable a `lyrics` line gives the tone, else the note's own
    /// `lyric` field; tags never become lyrics.
    lyric: String,
    vocal: Option<&'a VocalNoteMeta>,
    phones: &'a [String],
    tags: &'a [String],
    articulation: Option<&'a str>,
    /// Tagged or articulated `slur` / `legato`.
    slur: bool,
    bend_semitones: Option<f32>,
    cc: &'a [(u8, f32)],
    express: Option<&'a BTreeMap<String, ExpressCurve>>,
}

/// A score-level gesture at its performed time.
#[derive(Serialize)]
struct GestureJson {
    time_s: f64,
    #[serde(flatten)]
    kind: GestureKindJson,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum GestureKindJson {
    PitchBend {
        semitones: f32,
    },
    ControlChange {
        cc: u8,
        value: f32,
    },
    Keyswitch {
        key: u8,
    },
    /// Any other gesture, in its engine form.
    Other {
        gesture: GestureKind,
    },
}

impl From<GestureKind> for GestureKindJson {
    fn from(kind: GestureKind) -> Self {
        match kind {
            GestureKind::PitchBend { semitones } => Self::PitchBend { semitones },
            GestureKind::ControlChange { cc, value } => Self::ControlChange { cc, value },
            GestureKind::Keyswitch { key } => Self::Keyswitch { key },
            gesture => Self::Other { gesture },
        }
    }
}

/// The `mz eval --json` document of `ws`, with `failing` as its failing checks.
pub(crate) fn eval_report<'a>(
    plan: &'a PerformancePlan<'_>,
    failing: &'a [GateMetric],
) -> Result<EvalReport<'a>> {
    let ws = plan.workspace();
    let mut performed = BTreeMap::new();
    let mut target_performances = BTreeMap::new();
    let mut ambiguous_parts = BTreeMap::new();
    for id in ws.parts.keys() {
        let generic = plan.generic(id).expect("compiled part");
        performed.insert(id.as_str(), performed_json(generic)?);
        let mut versions = Vec::new();
        for r in plan.audio(id) {
            versions.push(r.name());
            if r.target().is_some() {
                target_performances.insert(r.name(), performed_json(r)?);
            }
        }
        if versions.len() > 1 {
            ambiguous_parts.insert(id.as_str(), versions);
        }
    }
    let track_performances = plan
        .topology()
        .tracks
        .iter()
        .filter_map(|t| {
            plan.track(&t.track_id)
                .map(|r| (t.track_id.as_str(), r.name()))
        })
        .collect();
    let spine = &ws.topology.spine;
    let total_end = spine
        .sections
        .last()
        .map_or(ScoreTick::ZERO, |s| s.span.end);
    Ok(EvalReport {
        recording_identity: muz_render::recording_identity(&ws.source, spine),
        piece: &ws.topology.piece_name,
        loaded_files: &ws.source.loaded_files,
        membership: &ws.source.membership,
        topology: &ws.topology,
        parts: ws
            .parts
            .iter()
            .map(|(id, p)| (id.as_str(), &p.score))
            .collect(),
        part_performance: ws
            .parts
            .iter()
            .map(|(id, p)| (id.as_str(), &p.performance))
            .collect(),
        timeline: Timeline {
            total_s: spine.ticks_to_seconds(total_end).0,
            tail_s: spine.tail_s,
            ppq: muz_types::CANONICAL_PPQ,
            bars: bars_json(spine, None),
            local_bars: spine
                .part_overrides
                .iter()
                .filter(|(_, scope)| scope.local_meter.is_some())
                .map(|((_, part), _)| part.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .map(|part| (part, bars_json(spine, Some(part))))
                .collect(),
            export_tail: spine.sections.last().map(|last| {
                let start_s = spine.ticks_to_seconds(total_end).0;
                TailJson {
                    interval: IntervalJson {
                        start_tick: total_end,
                        end_tick: spine.tail_end_tick(),
                        start_s,
                        end_s: start_s + spine.export_tail_seconds(),
                    },
                    bpm: last.final_bpm(),
                    meter: last.meter_from(ScoreTick(total_end.0.saturating_sub(1))),
                    until_silent: spine.tail_s.is_none(),
                }
            }),
            sections: spine
                .sections
                .iter()
                .map(|sec| section_json(spine, sec))
                .collect(),
            automations: ws
                .topology
                .automations
                .iter()
                .map(|auto| automation_json(spine, auto))
                .collect(),
        },
        performed,
        target_performances,
        track_performances,
        ambiguous_parts,
        failing_checks: failing.iter().map(MetricRow::from).collect(),
    })
}

fn section_json<'a>(spine: &FormSpine, sec: &'a SectionSpine) -> SectionJson<'a> {
    SectionJson {
        id: &sec.id,
        start_tick: sec.span.start.0,
        end_tick: sec.span.end.0,
        start_s: spine.ticks_to_seconds(sec.span.start).0,
        end_s: spine.ticks_to_seconds(sec.span.end).0,
        meter: &sec.meter,
        meter_changes: &sec.meter_changes,
        tempo: &sec.tempo,
        harmony: sec
            .harmony
            .iter()
            .map(|(tick, chord)| harmony_json(spine, *tick, chord.as_ref()))
            .collect(),
    }
}

fn harmony_json<'a>(
    spine: &FormSpine,
    at: ScoreTick,
    chord: Option<&'a ChordSpec>,
) -> HarmonyJson<'a> {
    HarmonyJson {
        at_tick: at.0,
        at_s: spine.ticks_to_seconds(at).0,
        symbol: chord.map(|c| c.symbol.as_str()),
        root: chord.map(|c| &c.root),
        bass: chord.map(|c| &c.bass),
        intervals_semitones: chord.map(|c| c.intervals_semitones.as_slice()),
    }
}

fn automation_json<'a>(spine: &FormSpine, auto: &'a AutomationSegment) -> AutomationJson<'a> {
    let seconds = |tick| spine.ticks_to_seconds(tick).0;
    AutomationJson {
        target_node: auto.target_node.0,
        node_path: &auto.node_path,
        param: auto.param.0,
        start_tick: auto.span.start.0,
        end_tick: auto.span.end.0,
        start_s: seconds(auto.span.start),
        end_s: seconds(auto.span.end),
        from_value: auto.from_value,
        to_value: auto.to_value,
        smooth: auto.smooth,
        waypoints: auto
            .waypoints
            .iter()
            .map(|&(tick, value, smooth)| WaypointJson {
                tick: tick.0,
                time_s: seconds(tick),
                value,
                smooth,
            })
            .collect(),
    }
}

fn performed_json(r: Realization<'_>) -> Result<PerformedJson<'_>> {
    let part = r
        .performed()
        .map_err(|e| compile_failed(format!("failed to perform `{}`: {e}", r.name())))?;
    let tail = r.policy().release_tail.0;
    let mut gestures: Vec<GestureJson> = part
        .extra_gestures
        .iter()
        .map(|&(at, kind)| GestureJson {
            time_s: at.0,
            kind: kind.into(),
        })
        .collect();
    gestures.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));
    Ok(PerformedJson {
        name: r.name(),
        part: &r.written().score.part_id,
        max_voices: r.policy().max_voices,
        release_tail_s: tail.is_finite().then_some(tail),
        allocations: &part.allocations,
        stolen: &part.stolen,
        string_plan: part.string_plan.as_ref(),
        string_ramps: &part.extra_string_ramps,
        tones: part
            .tones
            .iter()
            .map(|t| {
                tone_json(
                    t,
                    part.derived_from.get(&t.tone_id).unwrap_or(&t.tone_id).0,
                    part.tone_meta.get(&t.tone_id),
                )
            })
            .collect(),
        gestures,
    })
}

fn tone_json<'a>(
    t: &'a PerformedTone,
    score_tone_id: u64,
    meta: Option<&'a TonePerformanceMeta>,
) -> ToneJson<'a> {
    let tags: &[String] = meta.map_or(&[], |m| m.tags.as_slice());
    let articulation = meta.and_then(|m| m.articulation.as_deref());
    let slur = tags.iter().any(|tag| tag.eq_ignore_ascii_case("slur"))
        || articulation
            .is_some_and(|a| a.eq_ignore_ascii_case("slur") || a.eq_ignore_ascii_case("legato"));
    let lyric = if t.lyric.is_empty() {
        meta.and_then(|m| m.vocal.lyric.clone()).unwrap_or_default()
    } else {
        t.lyric.clone()
    };
    ToneJson {
        tone_id: t.tone_id.0,
        score_tone_id,
        voicing_id: t.voicing_id.0,
        start_tick: t.tick_span.start.0,
        end_tick: t.tick_span.end.0,
        onset_s: t.onset.0,
        release_s: t.release.0,
        dur_s: (t.release.0 - t.onset.0).max(0.0),
        pitch_midi: t.pitch_midi,
        velocity: t.velocity,
        tie_from: t.tie_from,
        lyric,
        vocal: meta.map(|m| &m.vocal),
        phones: &t.phones,
        tags,
        articulation,
        slur,
        bend_semitones: meta.and_then(|m| m.bend_semitones),
        cc: meta.map_or(&[][..], |m| m.cc.as_slice()),
        express: meta.map(|m| &m.express),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gestures_are_tagged_by_kind_beside_their_time() {
        let json = |kind: GestureKind| {
            serde_json::to_value(GestureJson {
                time_s: 1.5,
                kind: kind.into(),
            })
            .unwrap()
        };
        assert_eq!(
            json(GestureKind::ControlChange { cc: 64, value: 1.0 }),
            serde_json::json!({"time_s": 1.5, "kind": "control_change", "cc": 64, "value": 1.0})
        );
        assert_eq!(
            json(GestureKind::Keyswitch { key: 24 }),
            serde_json::json!({"time_s": 1.5, "kind": "keyswitch", "key": 24})
        );
        let other = json(GestureKind::ParamSet {
            param: muz_types::ParamIdx(3),
            value: 0.5,
        });
        assert_eq!(other["kind"], "other");
        assert!(other["gesture"].is_object(), "{other}");
    }
}
