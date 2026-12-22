//! Deterministic static and acoustic verification gates (`muz-gates`):
//! embedded CMUdict prosody/slur alignment, variable-speed `sample.overrun`
//! pitch-integral checks, sampler zone coverage, BS.1770 LUFS/LRA, 4x true-peak,
//! 1/3-octave LTAS, M/S correlation, and stem-null verification. [`strings`]
//! measures bowed and plucked string renders against solo-grade targets, and
//! [`string_oracle`] is the offline stiff-string reference they are checked
//! with.
//!
//! Every declared rule yields a metric: a measurement judged against the bound
//! that was written, or a record of why it could not be measured. Nothing is
//! skipped silently, and a measurement that is not a finite number fails.
//!
//! Emits structured `muz_types::GateMetric` records; human presentation lives
//! in `muz-cli` and `docs/`.

pub mod acoustic;
mod baseline;
mod capture;
mod null;
mod streaming;
pub use capture::AcousticCapture;
pub use streaming::StreamingChecks;
pub mod phys_lint;
pub mod presentation;
pub mod prosody;
mod samples;
pub mod string_oracle;
pub mod strings;
mod zones;

pub use acoustic::{AudioMeasurements, DB_FLOOR, FrameCountMismatch, stem_null_diff_db};
pub use baseline::{ComparisonError, ScopeChange, attach_baseline_deltas};
pub use presentation::{GateUnit, metric_label, metric_unit};
pub use prosody::{check_part_prosody, check_pitch_range, lookup_word_phones, word_syllables};
pub use samples::sample_seconds;

use muz_perform::{PerformedTone, allocate_voices};
use muz_score::CheckAssertionResult;
#[cfg(test)]
use muz_score::PartScore;
use muz_types::{
    AnalysisSettings, FormSpine, GateAnalysis, GateBound, GateDecl, GateDetail, GateMetric,
    GateRule, GateSeverity, GateUnevaluated, Seconds, SessionTopology, SourceLocation,
    TrackBinding,
};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

/// A part's performed tones with the voice each is allocated to
/// (`muz_perform::allocate_voices`).
pub type PerformedPart = (Vec<PerformedTone>, Vec<(u16, bool)>);

/// Borrow the tones and allocations directly from the performance plan.
pub type GatePerformance<'a> = (&'a [PerformedTone], &'a [(u16, bool)]);

fn views(parts: &BTreeMap<String, PerformedPart>) -> BTreeMap<String, GatePerformance<'_>> {
    parts
        .iter()
        .map(|(id, (tones, voices))| (id.clone(), (tones.as_slice(), voices.as_slice())))
        .collect()
}

/// Left and right channels of one rendered target.
pub type StereoSignal = (Vec<f32>, Vec<f32>);

/// A recording a voice plays: its root pitch and the seconds it lasts at that pitch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SampleExtent {
    pub root_midi: f64,
    pub seconds: Seconds,
}

/// A note may end this close past the end of its recording without counting.
const OVERRUN_TOLERANCE_S: f64 = 1e-3;

pub(crate) struct OverrunHit {
    pub(crate) index: usize,
    pub(crate) voice: u16,
    pub(crate) consumed_s: f64,
    pub(crate) available_s: f64,
}

/// Exact variable-speed sample consumption integrating `2^((p(t) - root)/12) dt`
/// per allocated voice across glides and ties. `extent_of` names the recording
/// a tone triggers; a tone that glides on from a sounding voice keeps that
/// voice's recording, and a tone with no recording is not judged.
pub(crate) fn overrunning_tones(
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    mut extent_of: impl FnMut(&PerformedTone) -> Option<SampleExtent>,
) -> Vec<OverrunHit> {
    // Per voice: recording, seconds of it consumed so far, last pitch.
    let mut voice_state: BTreeMap<u16, (SampleExtent, f64, f64)> = BTreeMap::new();
    let mut hits = Vec::new();

    for (index, (t, &(vid, is_glide))) in tones.iter().zip(allocations).enumerate() {
        let dur = (t.release.0 - t.onset.0).max(0.0);
        let continued = voice_state.get(&vid).copied().filter(|_| is_glide);
        let Some(extent) = continued
            .map(|(extent, ..)| extent)
            .or_else(|| extent_of(t))
        else {
            voice_state.remove(&vid);
            continue;
        };
        let root_midi = extent.root_midi;
        let rate_target = 2.0_f64.powf((t.pitch_midi - root_midi) / 12.0);
        let consumed = if is_glide {
            let (prev_consumed, prev_pitch) = continued
                .map_or((0.0, t.pitch_midi), |(_, consumed, pitch)| {
                    (consumed, pitch)
                });
            let glide_s = t.tie_from.map_or(0.0, |tf| tf.glide.0).clamp(0.0, dur);
            let steady_s = dur - glide_s;
            let rate_start = 2.0_f64.powf((prev_pitch - root_midi) / 12.0);
            // Pitch is linear in semitones, so playback rate is exponential.
            let log_ratio = (t.pitch_midi - prev_pitch).abs() * std::f64::consts::LN_2 / 12.0;
            let glide_rate = if log_ratio == 0.0 {
                rate_target
            } else {
                rate_start.max(rate_target) * (-(-log_ratio).exp_m1() / log_ratio)
            };
            let glide_consumed = glide_rate * glide_s;
            prev_consumed + glide_consumed + rate_target * steady_s
        } else {
            rate_target * dur
        };
        voice_state.insert(vid, (extent, consumed, t.pitch_midi));
        if consumed > extent.seconds.0 + OVERRUN_TOLERANCE_S {
            hits.push(OverrunHit {
                index,
                voice: vid,
                consumed_s: consumed,
                available_s: extent.seconds.0,
            });
        }
    }
    hits
}

/// Sample consumption of every voice against one recording of `sample_seconds`
/// rooted at `root_midi`: a failing metric per tone that outlasts it.
///
/// [`evaluate_static_checks`] runs the same integral against the zones of the
/// target's `sampler.zones` instrument for the `overrun` rule.
pub fn check_voice_sample_overruns(
    part_id: &str,
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    root_midi: f64,
    sample_seconds: Seconds,
) -> Vec<GateMetric> {
    let extent = SampleExtent {
        root_midi,
        seconds: sample_seconds,
    };
    overrunning_tones(tones, allocations, |_| Some(extent))
        .into_iter()
        .map(|hit| {
            metric(
                "sample.overrun",
                &format!("{part_id}:voice#{}", hit.voice),
                None,
                hit.consumed_s,
                Some(hit.available_s),
                GateSeverity::Fail,
            )
        })
        .collect()
}

fn metric(
    gate_id: &str,
    target: &str,
    section: Option<&str>,
    value: f64,
    threshold: Option<f64>,
    severity: GateSeverity,
) -> GateMetric {
    GateMetric {
        gate_id: gate_id.to_owned(),
        target: target.to_owned(),
        section: section.map(str::to_owned),
        value,
        baseline_delta: None,
        analysis: None,
        threshold,
        severity,
        location: None,
        detail: None,
    }
}

/// Judges `value` against the bound that was written. The threshold reported
/// is the limit the value is closest to violating. A value that is not a
/// finite number fails whatever the bound.
pub(crate) fn bound_metric(
    gate_id: &str,
    target: &str,
    section: Option<&str>,
    value: f64,
    bound: &GateBound,
) -> GateMetric {
    let threshold = Some(bound.nearest_limit(value));
    if !value.is_finite() {
        let mut failed = metric(
            gate_id,
            target,
            section,
            value,
            threshold,
            GateSeverity::Fail,
        );
        failed.detail = Some(GateDetail::Unevaluated(GateUnevaluated::NotFinite));
        return failed;
    }
    let severity = if bound.admits(value) {
        GateSeverity::Pass
    } else {
        GateSeverity::Fail
    };
    metric(gate_id, target, section, value, threshold, severity)
}

/// A rule that produced no measurement, with the reason.
fn unevaluated(
    gate_id: &str,
    target: &str,
    section: Option<&str>,
    severity: GateSeverity,
    reason: GateUnevaluated,
) -> GateMetric {
    let mut m = metric(gate_id, target, section, 0.0, None, severity);
    m.detail = Some(GateDetail::Unevaluated(reason));
    m
}

/// A declaration none of whose rules could be evaluated: one failing
/// `target.unresolved` metric whose value counts the rules it stands for.
fn unresolved(
    decl: &GateDecl,
    section: Option<&str>,
    rules: usize,
    reason: GateUnevaluated,
) -> GateMetric {
    let mut m = unevaluated(
        "target.unresolved",
        &decl.target,
        section,
        GateSeverity::Fail,
        reason,
    );
    m.value = rules as f64;
    m.location = decl.location.clone();
    m
}

/// Checks that no two performed notes of `target` sound at once for longer than the
/// tolerance of `max_overlap_ticks`, measured in performed seconds: the overlap of two
/// notes is the time both sound (after every `with` modifier), and the tolerance is the
/// length of `max_overlap_ticks` at the later note's written position. A note tied from
/// the one still sounding continues it and does not count.
///
/// The metric reports the overlap that most exceeds its tolerance (or the longest within
/// it), with that tolerance as the threshold, both in seconds; a failure names the later
/// note.
pub fn check_monophonic(
    target: &str,
    tones: &[PerformedTone],
    spine: &FormSpine,
    max_overlap_ticks: u64,
) -> GateMetric {
    let tolerance_at = |tick: muz_types::ScoreTick| {
        let end = muz_types::ScoreTick(
            tick.0
                .saturating_add(i64::try_from(max_overlap_ticks).unwrap_or(i64::MAX)),
        );
        spine.ticks_to_seconds(end).0 - spine.ticks_to_seconds(tick).0
    };
    let mut order: Vec<&PerformedTone> = tones.iter().collect();
    order.sort_by(|a, b| {
        a.onset
            .0
            .total_cmp(&b.onset.0)
            .then(a.release.0.total_cmp(&b.release.0))
    });
    // The note sounding longest so far, and the worst overlap: (excess over the
    // tolerance, overlap, tolerance, the later note).
    let mut sounding: Option<&PerformedTone> = None;
    let mut worst: Option<(f64, f64, f64, &PerformedTone)> = None;
    for tone in order {
        let Some(held) = sounding else {
            sounding = Some(tone);
            continue;
        };
        let continues = tone
            .tie_from
            .is_some_and(|tie| tie.prev_tone == held.tone_id);
        let overlap = held.release.0.min(tone.release.0) - tone.onset.0;
        if !continues && overlap > 0.0 {
            let tolerance = tolerance_at(tone.tick_span.start);
            let excess = overlap - tolerance;
            if worst.is_none_or(|(worst_excess, ..)| excess > worst_excess) {
                worst = Some((excess, overlap, tolerance, tone));
            }
        }
        if tone.release.0 > held.release.0 {
            sounding = Some(tone);
        }
    }
    let (value, threshold, failed) = match worst {
        Some((excess, overlap, tolerance, tone)) if excess > OVERLAP_EPSILON_S => {
            (overlap, tolerance, Some(tone))
        }
        Some((_, overlap, tolerance, _)) => (overlap, tolerance, None),
        None => (0.0, tolerance_at(muz_types::ScoreTick::ZERO), None),
    };
    let severity = if failed.is_some() {
        GateSeverity::Fail
    } else {
        GateSeverity::Pass
    };
    let mut m = metric("monophonic", target, None, value, Some(threshold), severity);
    if let Some(tone) = failed {
        m.detail = Some(GateDetail::Notes(vec![muz_types::GateNote {
            tick: tone.tick_span.start,
            pitch_midi: tone.pitch_midi,
            velocity: tone.velocity,
        }]));
    }
    m
}

/// Overlaps this much beyond their tolerance are rounding, not two notes at once.
const OVERLAP_EPSILON_S: f64 = 1e-9;

/// Why the parts of a workspace could not be performed for the score rules. `at` is the
/// file and span of the `with` item that raised `error`, when that is known.
#[derive(Debug, thiserror::Error)]
#[error("part `{part_id}`: {error}")]
pub struct PartNotPerformed {
    pub part_id: String,
    pub error: muz_perform::PerformError,
    pub at: Option<(String, muz_types::ByteSpan)>,
}

impl PartNotPerformed {
    pub fn code(&self) -> muz_types::DiagCode {
        self.error.code()
    }
}

/// Score rules judge each generic performance once, with its local modifiers.
/// A physical fingering or bow choice on a particular track cannot change the
/// score's range, voice or prosody verdict.
pub fn performed_parts<'p>(
    plan: &'p muz_perform::PerformancePlan<'_>,
) -> Result<BTreeMap<String, GatePerformance<'p>>, PartNotPerformed> {
    plan.workspace()
        .parts
        .iter()
        .map(|(part_id, part)| {
            let generic = plan
                .generic(part_id)
                .expect("every written part has a generic performance");
            generic
                .performed()
                .map(|p| {
                    (
                        part_id.clone(),
                        (p.tones.as_slice(), p.allocations.as_slice()),
                    )
                })
                .map_err(|error| PartNotPerformed {
                    part_id: part_id.clone(),
                    at: error.written_at(&part.performance),
                    error: error.clone(),
                })
        })
        .collect()
}

/// Everything the score and performance checks read.
pub struct StaticCheckInput<'a> {
    /// The topology that will be rendered; its `gates` are the declarations
    /// evaluated, and its tracks, buses and devices resolve their targets.
    pub topology: &'a SessionTopology,
    pub parts: &'a muz_score::CompiledParts,
    /// The parts as performed, after their `with` modifiers ([`performed_parts`]): the
    /// score rules judge these tones.
    pub performed: &'a BTreeMap<String, GatePerformance<'a>>,
    /// `check <expr>` results from compilation.
    pub assertions: &'a [CheckAssertionResult],
    /// Directory that relative sample paths resolve against.
    pub root_dir: &'a Path,
}

/// The tones of `performed` with a voice allocation each, allocating here when
/// the caller passed none.
fn allocations<'a>(performed: &GatePerformance<'a>) -> Cow<'a, [(u16, bool)]> {
    let (tones, given) = *performed;
    if given.len() == tones.len() {
        Cow::Borrowed(given)
    } else {
        Cow::Owned(allocate_voices(tones))
    }
}

/// Tracks a declaration target names: the track of that id, or every track
/// playing the part of that id.
fn target_tracks<'a>(topology: &'a SessionTopology, target: &str) -> Vec<&'a TrackBinding> {
    let by_id: Vec<_> = topology
        .tracks
        .iter()
        .filter(|t| t.track_id == target)
        .collect();
    if !by_id.is_empty() {
        return by_id;
    }
    topology
        .tracks
        .iter()
        .filter(|t| t.part_id.as_deref() == Some(target))
        .collect()
}

fn assertion_metric(assertion: &CheckAssertionResult) -> GateMetric {
    let file = Path::new(&assertion.file).file_name().map_or_else(
        || assertion.file.clone(),
        |n| n.to_string_lossy().into_owned(),
    );
    let target = if assertion.line > 0 {
        format!("{file}:{}", assertion.line)
    } else {
        file
    };
    // A failed numeric comparison reports its sides as value and threshold.
    let (value, threshold) = match assertion.operands {
        Some((lhs, rhs)) => (lhs, Some(rhs)),
        None => (f64::from(u8::from(assertion.passed)), None),
    };
    let severity = if assertion.passed {
        GateSeverity::Pass
    } else {
        GateSeverity::Fail
    };
    let mut m = metric("assert", &target, None, value, threshold, severity);
    m.location = Some(SourceLocation {
        file: assertion.file.clone(),
        span: assertion.span,
    });
    m.detail = Some(GateDetail::Assertion {
        message: assertion.message.clone(),
        comparison: assertion.comparison.clone(),
    });
    m
}

/// Evaluates every score and performance rule of `input.topology.gates`, the
/// `check <expr>` assertions, and sampler zone coverage of every track.
///
/// - A declaration whose target is not a part, track, bus or `master` fails
///   with `target.unresolved`, whatever kinds of rule it holds.
/// - A target that is both a track id and a part id means the track, so its score
///   rules judge the part that track plays.
/// - A score rule on a target with no bound part fails with `target.unresolved`.
/// - `overrun` and `zone_coverage` read `sampler.zones` tables. Declared
///   `zone_coverage` also checks the static region map of `sampler.sfz`.
/// - A track whose part sends notes that no zone of its `sampler.zones`
///   instrument answers gets a `zone_coverage` warning without being declared.
/// - Each assertion becomes an `assert` metric that fails when it is false.
///
/// Acoustic rules are left to [`evaluate_acoustic_checks`].
pub fn evaluate_static_checks(input: &StaticCheckInput<'_>) -> Vec<GateMetric> {
    let mut metrics = evaluate_static(input, true);
    metrics.extend(input.assertions.iter().map(assertion_metric));
    metrics
}

fn evaluate_static(input: &StaticCheckInput<'_>, knows_buses: bool) -> Vec<GateMetric> {
    let topology = input.topology;
    let mut lengths = samples::SampleLengths::new(input.root_dir);
    let mut metrics = Vec::new();
    let mut coverage_declared: Vec<&str> = Vec::new();

    for decl in &topology.gates {
        let target = decl.target.as_str();
        let track = topology.tracks.iter().find(|t| t.track_id == target);
        // A track's id names the track, as it does for acoustic rules, even when a
        // different part has the same id.
        let part_id = match track {
            Some(track) => track.part_id.as_deref(),
            None => Some(target),
        }
        .filter(|part_id| input.performed.contains_key(*part_id));
        let static_rules = decl.rules.iter().filter(|r| r.is_static()).count();
        let known = part_id.is_some()
            || track.is_some()
            || target == "master"
            || topology.buses.iter().any(|b| b.bus_id == target)
            || input.parts.contains_key(target)
            || topology
                .tracks
                .iter()
                .any(|t| t.part_id.as_deref() == Some(target));
        if !known && (knows_buses || static_rules > 0) {
            metrics.push(unresolved(
                decl,
                None,
                decl.rules.len(),
                GateUnevaluated::UnknownTarget,
            ));
            continue;
        }
        if static_rules == 0 {
            continue;
        }
        let Some(part_id) = part_id else {
            metrics.push(unresolved(
                decl,
                None,
                static_rules,
                GateUnevaluated::NoBoundPart,
            ));
            continue;
        };
        let performed = &input.performed[part_id];
        let tones = performed.0;
        let from = metrics.len();
        for (index, rule) in decl.rules.iter().enumerate() {
            let rule_from = metrics.len();
            match rule {
                GateRule::Prosody { max_phrase_s } => {
                    if let Some(part) = input.parts.get(part_id) {
                        let mut prosody =
                            check_part_prosody(&part.score, tones, &topology.spine, *max_phrase_s);
                        for m in &mut prosody {
                            m.target = decl.target.clone();
                        }
                        metrics.extend(prosody);
                    } else {
                        metrics.push(unevaluated(
                            "prosody.max_phrase",
                            target,
                            None,
                            GateSeverity::Fail,
                            GateUnevaluated::NoBoundPart,
                        ));
                    }
                }
                GateRule::PitchRange { bound } => {
                    metrics.push(check_pitch_range(target, tones, bound));
                }
                GateRule::Monophonic { max_overlap_ticks } => {
                    metrics.push(check_monophonic(
                        target,
                        tones,
                        &topology.spine,
                        *max_overlap_ticks,
                    ));
                }
                GateRule::SampleOverrun | GateRule::ZoneCoverage => {
                    let overrun = matches!(rule, GateRule::SampleOverrun);
                    let gate_id = if overrun {
                        "sample.overrun"
                    } else {
                        coverage_declared.push(target);
                        "zone_coverage"
                    };
                    let voices = allocations(performed);
                    let mut notes = Vec::new();
                    let mut samplers = 0;
                    let mut unreadable = None;
                    for device in target_tracks(topology, target)
                        .into_iter()
                        .filter_map(|t| zones::instrument(topology, t))
                    {
                        if !overrun && device.spec.type_id == "sampler.sfz" {
                            samplers += 1;
                            match zones::uncovered_sfz_notes(device, input.root_dir, tones, &voices)
                            {
                                Some(found) => notes.extend(found),
                                None => unreadable = Some(GateUnevaluated::SfzUnreadable),
                            }
                            continue;
                        }
                        let Some(zones) = zones::zone_sampler(device) else {
                            continue;
                        };
                        samplers += 1;
                        if overrun {
                            let found = zones::zone_overruns(zones, tones, &voices, &mut lengths);
                            if found.unreadable {
                                unreadable = Some(GateUnevaluated::SampleUnreadable);
                            }
                            notes.extend(found.notes);
                        } else {
                            notes.extend(zones::uncovered_notes(zones, tones, &voices));
                        }
                    }
                    metrics.push(if samplers == 0 {
                        unevaluated(
                            gate_id,
                            target,
                            None,
                            GateSeverity::Warn,
                            GateUnevaluated::NotZoneSampler,
                        )
                    } else if let Some(reason) = unreadable.filter(|_| notes.is_empty()) {
                        unevaluated(gate_id, target, None, GateSeverity::Warn, reason)
                    } else {
                        note_count_metric(gate_id, target, notes, GateSeverity::Fail)
                    });
                }
                GateRule::Lufs { .. }
                | GateRule::Lra { .. }
                | GateRule::TruePeak { .. }
                | GateRule::CrestFactor { .. }
                | GateRule::LtasBand { .. }
                | GateRule::MidSideRatio { .. }
                | GateRule::SubMonoCorr { .. }
                | GateRule::StemNull { .. } => {}
            }
            for m in &mut metrics[rule_from..] {
                m.location = decl.rule_location(index).cloned();
            }
        }
        debug_assert!(metrics.len() - from >= static_rules);
    }

    // Undeclared zone coverage: a note no zone answers is dropped by the sampler.
    for track in &topology.tracks {
        let (Some(zones), Some(part_id)) = (
            zones::instrument(topology, track).and_then(zones::zone_sampler),
            track.part_id.as_deref(),
        ) else {
            continue;
        };
        if coverage_declared.contains(&track.track_id.as_str())
            || coverage_declared.contains(&part_id)
        {
            continue;
        }
        let Some(performed) = input.performed.get(part_id) else {
            continue;
        };
        let notes = zones::uncovered_notes(zones, performed.0, &allocations(performed));
        if !notes.is_empty() {
            metrics.push(note_count_metric(
                "zone_coverage",
                &track.track_id,
                notes,
                GateSeverity::Warn,
            ));
        }
    }
    metrics
}

/// A count of offending notes against a limit of zero, naming the first few.
fn note_count_metric(
    gate_id: &str,
    target: &str,
    mut notes: Vec<muz_types::GateNote>,
    when_any: GateSeverity,
) -> GateMetric {
    let count = notes.len();
    let severity = if count == 0 {
        GateSeverity::Pass
    } else {
        when_any
    };
    let mut m = metric(gate_id, target, None, count as f64, Some(0.0), severity);
    if count > 0 {
        notes.sort_by_key(|n| n.tick);
        notes.truncate(zones::MAX_DETAIL_NOTES);
        m.detail = Some(GateDetail::Notes(notes));
    }
    m
}

/// Evaluate score and performance rules for the declared parts or tracks.
///
/// This entry point sees neither buses, devices nor assertions: `overrun` and
/// `zone_coverage` report that they have no zone sampler, and only
/// declarations holding a score rule are checked for an unknown target.
/// Prefer [`evaluate_static_checks`].
pub fn evaluate_static_gates_with_tracks(
    decls: &[GateDecl],
    tracks: &[TrackBinding],
    parts: &muz_score::CompiledParts,
    performed: &BTreeMap<String, PerformedPart>,
    spine: &FormSpine,
) -> Vec<GateMetric> {
    let topology = SessionTopology {
        spine: spine.clone(),
        tracks: tracks.to_vec(),
        gates: decls.to_vec(),
        ..SessionTopology::default()
    };
    evaluate_static(
        &StaticCheckInput {
            topology: &topology,
            parts,
            performed: &views(performed),
            assertions: &[],
            root_dir: Path::new(""),
        },
        false,
    )
}

/// Evaluate score and performance rules for the declared parts.
/// See [`evaluate_static_gates_with_tracks`].
pub fn evaluate_static_gates(
    decls: &[GateDecl],
    parts: &muz_score::CompiledParts,
    performed: &BTreeMap<String, PerformedPart>,
    spine: &FormSpine,
) -> Vec<GateMetric> {
    evaluate_static_gates_with_tracks(decls, &[], parts, performed, spine)
}

/// Hash decoded samples, independent of the WAV path and header metadata.
fn reference_digest(left: &[f32], right: &[f32]) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    for channel in [left, right] {
        digest.update((channel.len() as u64).to_le_bytes());
        let mut buffer = [0u8; 4096];
        for chunk in channel.chunks(1024) {
            for (bytes, sample) in buffer.as_chunks_mut::<4>().0.iter_mut().zip(chunk) {
                bytes.copy_from_slice(&sample.to_le_bytes());
            }
            digest.update(&buffer[..chunk.len() * 4]);
        }
    }
    format!("{:x}", digest.finalize())
}

/// Measures the acoustic rules of one declaration against one render. Rules
/// outside `section`'s scope and score rules produce nothing; every other rule
/// produces exactly one metric.
fn measure_acoustic_rules(
    decl: &GateDecl,
    section: Option<&str>,
    audio: &AudioMeasurements<'_>,
    start_frame: u64,
    reference: Option<&null::Comparison>,
    metrics: &mut Vec<GateMetric>,
) {
    let target = decl.target.as_str();
    let sample_rate = audio.sample_rate;
    for (index, rule) in decl.rules.iter().enumerate() {
        if !capture::in_scope(rule, section) {
            continue;
        }
        let ltas_id;
        let (id, value, bound) = match rule {
            GateRule::Lufs { bound, .. } => ("lufs", audio.integrated_lufs, bound),
            GateRule::Lra { bound, .. } => ("lra", audio.lra_lu, bound),
            GateRule::TruePeak { bound, .. } => ("true_peak", audio.true_peak_dbtp, bound),
            GateRule::CrestFactor { bound, .. } => ("crest", audio.crest_db, bound),
            GateRule::LtasBand {
                low_hz,
                high_hz,
                bound,
                ..
            } => {
                // Include the frequency interval in the key for baseline matching.
                ltas_id = format!("ltas.{low_hz}-{high_hz}");
                (
                    ltas_id.as_str(),
                    audio.ltas_band_db(*low_hz, *high_hz),
                    bound,
                )
            }
            GateRule::MidSideRatio { bound, .. } => ("ms_ratio", audio.mid_side_db, bound),
            GateRule::SubMonoCorr {
                cutoff_hz, bound, ..
            } => (
                "sub_mono_corr",
                audio.sub_mono_correlation(*cutoff_hz),
                bound,
            ),
            GateRule::StemNull { bound, .. } => {
                let Some(comparison) = reference else {
                    let mut m = unevaluated(
                        "stem_null",
                        target,
                        section,
                        GateSeverity::Warn,
                        GateUnevaluated::NoReference,
                    );
                    m.location = decl.rule_location(index).cloned();
                    metrics.push(m);
                    continue;
                };
                match comparison.value {
                    Ok(diff_db) => ("stem_null", diff_db, bound),
                    // A misaligned reference is named as such, not reported
                    // as a diverged render.
                    Err(FrameCountMismatch {
                        rendered_frames,
                        reference_frames,
                    }) => {
                        let mut m = unevaluated(
                            "stem_null",
                            target,
                            section,
                            GateSeverity::Fail,
                            GateUnevaluated::ReferenceLengthMismatch {
                                rendered_frames,
                                reference_frames,
                            },
                        );
                        m.location = decl.rule_location(index).cloned();
                        metrics.push(m);
                        continue;
                    }
                }
            }
            GateRule::Prosody { .. }
            | GateRule::PitchRange { .. }
            | GateRule::SampleOverrun
            | GateRule::Monophonic { .. }
            | GateRule::ZoneCoverage => continue,
        };
        let settings = match rule {
            GateRule::SubMonoCorr { cutoff_hz, .. } => AnalysisSettings::SubMono {
                cutoff_hz: *cutoff_hz,
            },
            GateRule::LtasBand {
                low_hz, high_hz, ..
            } => AnalysisSettings::Ltas {
                low_hz: *low_hz,
                high_hz: *high_hz,
            },
            GateRule::StemNull { .. } => AnalysisSettings::StemNull {
                reference_sha256: reference.expect("stem null was measured").digest.clone(),
            },
            _ => AnalysisSettings::Standard,
        };
        let mut m = bound_metric(id, target, section, value, bound);
        m.analysis = Some(GateAnalysis {
            sample_rate,
            start_frame,
            frames: audio.frames as u64,
            settings,
        });
        if !audio.is_valid() {
            m.severity = GateSeverity::Fail;
            m.detail = Some(GateDetail::Unevaluated(GateUnevaluated::InvalidAudio));
        }
        m.location = decl.rule_location(index).cloned();
        metrics.push(m);
    }
}

/// Evaluate acoustic declarations for one rendered target and optional section.
///
/// `reference_stem` is the signal `stem_null` rules compare the render with;
/// without one they report a warning. Declarations on other targets are not
/// looked at: use [`evaluate_acoustic_checks`] to account for every declaration.
pub fn evaluate_acoustic_gates(
    decls: &[GateDecl],
    target: &str,
    section: Option<&str>,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    reference_stem: Option<(&[f32], &[f32])>,
) -> Vec<GateMetric> {
    let mut metrics = Vec::new();
    let audio = AudioMeasurements::new(left, right, sample_rate);
    let comparison = reference_stem.map(|a| null::Comparison::from_buffers(left, right, a));
    for decl in decls.iter().filter(|decl| decl.target == target) {
        measure_acoustic_rules(decl, section, &audio, 0, comparison.as_ref(), &mut metrics);
    }
    metrics
}

/// One render of a piece or section, for the acoustic rules of its topology.
pub struct AcousticCheckInput<'a> {
    /// The rendered topology; its `gates` are the declarations evaluated.
    pub topology: &'a SessionTopology,
    /// The rendered section occurrence, or `None` for the whole piece.
    pub section: Option<&'a str>,
    pub sample_rate: u32,
    pub start_frame: u64,
    pub master: (&'a [f32], &'a [f32]),
    /// Rendered outputs by track id and by bus id.
    pub stems: &'a BTreeMap<String, StereoSignal>,
    /// Signals that `stem_null` rules compare against, by declaration target
    /// (`master`, a track id, a bus id or a part id).
    pub references: &'a BTreeMap<String, StereoSignal>,
}

/// Evaluates every acoustic rule of `input.topology.gates` whose scope covers
/// the render. Each such rule yields one metric.
///
/// A target resolves to `master`, to the stem of its track or bus id, or, for
/// a part id, to the stem of the one track playing that part. A declaration
/// whose target has no rendered signal fails with `target.unresolved`: an
/// unknown name, a part on no track or on several, or a track or bus that
/// was not captured.
pub fn evaluate_acoustic_checks(input: &AcousticCheckInput<'_>) -> Vec<GateMetric> {
    evaluate_signals(input, false)
}

/// Include the nine master measurements, sharing the analysis of each
/// signal with its rules, even when several declarations name that signal.
pub fn evaluate_acoustic_report(input: &AcousticCheckInput<'_>) -> Vec<GateMetric> {
    evaluate_signals(input, true)
}

fn evaluate_signals(input: &AcousticCheckInput<'_>, telemetry: bool) -> Vec<GateMetric> {
    use capture::Signal;
    let mut metrics = Vec::new();
    let mut measured = BTreeMap::new();
    let master = || AudioMeasurements::new(input.master.0, input.master.1, input.sample_rate);
    for decl in &input.topology.gates {
        let count = decl
            .rules
            .iter()
            .filter(|r| capture::in_scope(r, input.section))
            .count();
        if count == 0 {
            continue;
        }
        let target = decl.target.as_str();
        let signal = Signal::resolve(input.topology, target).and_then(|signal| {
            let samples = match signal {
                Signal::Master => input.master,
                Signal::Track(id) | Signal::Bus(id) => input
                    .stems
                    .get(id)
                    .map(|(l, r)| (l.as_slice(), r.as_slice()))
                    .ok_or(GateUnevaluated::NotRendered)?,
            };
            Ok((signal, samples))
        });
        match signal {
            Ok((signal, (l, r))) => {
                let audio = measured
                    .entry(signal)
                    .or_insert_with(|| AudioMeasurements::new(l, r, input.sample_rate));
                let reference = input
                    .references
                    .get(target)
                    .map(|(a, b)| null::Comparison::from_buffers(l, r, (a, b)));
                measure_acoustic_rules(
                    decl,
                    input.section,
                    audio,
                    input.start_frame,
                    reference.as_ref(),
                    &mut metrics,
                );
            }
            Err(reason) => metrics.push(unresolved(decl, input.section, count, reason)),
        }
    }
    if telemetry {
        let audio = measured.entry(Signal::Master).or_insert_with(master);
        append_telemetry(audio, input.section, input.start_frame, &mut metrics);
    }
    metrics
}

fn append_telemetry(
    audio: &AudioMeasurements<'_>,
    section: Option<&str>,
    start_frame: u64,
    metrics: &mut Vec<GateMetric>,
) {
    for (gate_id, value) in [
        ("telemetry.lufs", audio.integrated_lufs),
        ("telemetry.lra", audio.lra_lu),
        ("telemetry.true_peak_dbtp", audio.true_peak_dbtp),
        ("telemetry.crest_db", audio.crest_db),
        ("telemetry.ltas_2k_4k_db", audio.ltas_band_db(2000., 4000.)),
        ("telemetry.ltas_4k_8k_db", audio.ltas_band_db(4000., 8000.)),
        (
            "telemetry.ltas_8k_16k_db",
            audio.ltas_band_db(8000., 16000.),
        ),
        ("telemetry.mid_side_db", audio.mid_side_db),
        ("telemetry.sub_150hz_corr", audio.sub_mono_correlation(150.)),
    ] {
        let mut row = GateMetric::new(gate_id, "master", value, GateSeverity::Info);
        row.section = section.map(str::to_owned);
        row.analysis = Some(GateAnalysis {
            sample_rate: audio.sample_rate,
            start_frame,
            frames: audio.frames as u64,
            settings: AnalysisSettings::Standard,
        });
        metrics.push(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_perform::{allocate_voices, lower_part};
    use muz_score::{PartScore, PitchSpec, ScoreEvent, SyllableSpan, ToneAtom};
    use muz_types::{
        DefId, FormSpine, Meter, ScoreTick, SectionSpine, TempoCurve, TickSpan, TieFrom,
    };

    #[test]
    fn independent_syllable_coda_and_octave_shifted_sample_overrun() {
        let two_beats = ScoreTick::from_beats_exact(2, 1).unwrap();
        let spine = FormSpine {
            key: None,
            sections: vec![SectionSpine {
                id: "v1".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(two_beats.0 * 2),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            }],
            part_overrides: BTreeMap::new(),
            section_keys: BTreeMap::new(),
            pickup_ticks: ScoreTick::ZERO,
            tail_s: None,
        };
        let part = PartScore {
            part_id: "lead_vox".into(),
            events: vec![
                ScoreEvent::Voicing {
                    voicing_id: DefId(200),
                    at: ScoreTick(0),
                    dur: two_beats,
                    tones: vec![ToneAtom {
                        id: DefId(10),
                        pitch: PitchSpec::Midi(76.0),
                        velocity: 0.85,
                        tie_from: None,
                    }],
                    gate: 1.0,
                },
                ScoreEvent::Voicing {
                    voicing_id: DefId(201),
                    at: two_beats,
                    dur: two_beats,
                    tones: vec![ToneAtom {
                        id: DefId(11),
                        pitch: PitchSpec::Midi(76.0),
                        velocity: 0.80,
                        tie_from: Some(TieFrom {
                            prev_tone: DefId(10),
                            glide: Seconds(0.05),
                        }),
                    }],
                    gate: 1.0,
                },
            ],
            syllables: vec![SyllableSpan {
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(two_beats.0 * 2),
                },
                text: "lied".into(),
                text_at: None,
                onset_consonants: vec!["L".into()],
                nucleus_vowel: "AY1".into(),
                coda_consonants: vec!["D".into()],
                following: Vec::new(),
            }],
        };

        let performed = lower_part(&part, &spine).unwrap();
        assert_eq!(performed[0].phones, vec!["L", "AY1"]);
        assert_eq!(performed[1].phones, vec!["AY1", "D"]);

        let alloc = allocate_voices(&performed);
        let overruns =
            check_voice_sample_overruns("lead_vox", &performed, &alloc, 64.0, Seconds(3.0));
        assert_eq!(overruns.len(), 1);
        assert!((overruns[0].value - 4.0).abs() < 1e-6);
    }
}

#[cfg(test)]
mod verification;

#[cfg(test)]
#[allow(non_snake_case)]
mod S_checks_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod S_checks_verify_tests;
