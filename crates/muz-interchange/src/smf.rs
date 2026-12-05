//! Standard MIDI File adapter. SMF carries the performance: notes, velocities,
//! controllers, pitch bend, tempo and meter. Every performance loss is recorded
//! so `--strict` can reject it; the audio graph, which the format does not model
//! by design, is listed in [`FidelityReport::outside_format`].
//!
//! Precision: positions are written at [`SMF_TICKS_PER_BEAT`] and count as
//! exact when they land within one sample period at 48 kHz of the performed
//! time; velocities use the High Resolution Velocity Prefix (CC 88) for 14-bit
//! precision; pitch bends are 14-bit against a range declared with RPN 0.

use crate::{
    FidelityReport, InterchangeError,
    notes::{PartTimeline, PerformedNote, TimedGesture, perform_part, seconds_at_tick},
    write_atomic,
};
use midly::{
    Format, Header, MetaMessage, MidiMessage, PitchBend, Smf, Timing, TrackEvent, TrackEventKind,
    num::{u4, u7, u14, u15, u24, u28},
};
use muz_score::{PartPerformanceData, PartScore, expression_lane_slot};
use muz_types::{
    CANONICAL_PPQ, DeviceCategory, DeviceInstanceSpec, FidelitySeverity, FormSpine, GestureKind,
    ScoreTick, Seconds, SessionTopology, TempoCurve, TrackBinding,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

/// Metrical resolution of exported files. Divides the canonical 960,000 PPQ
/// and every common tuplet grid, so written positions stay exact.
pub const SMF_TICKS_PER_BEAT: u16 = 30_000;
const TICK_DIVISOR: i64 = CANONICAL_PPQ / SMF_TICKS_PER_BEAT as i64;
const MAX_DELTA: u64 = (1 << 28) - 1;
const DRUM_CHANNEL: u8 = 9;
/// One sample period at the 48 kHz render rate.
const TIMING_TOLERANCE_S: f64 = 1.0 / 48_000.0;
/// High Resolution Velocity Prefix: the LSB of the next note-on's velocity.
pub(crate) const HIRES_VELOCITY_CC: u8 = 88;
const VELOCITY_STEPS: f64 = 16_383.0;
/// Largest velocity error accepted as exact (about 1.5 steps of 14 bits).
const VELOCITY_TOLERANCE: f64 = 1e-4;
/// Largest controller error accepted as exact, in 7-bit steps.
const CC_TOLERANCE_STEPS: f64 = 1e-3;
/// Largest pitch-bend error accepted as exact, in semitones (0.1 cent).
const BEND_TOLERANCE_ST: f64 = 1e-3;
const DEFAULT_BEND_RANGE: u8 = 2;
const MAX_BEND_RANGE: u8 = 96;

// Same-tick ordering, matching the renderer: meta, controllers, note-offs,
// then note-ons (each preceded by its velocity prefix).
const PRIORITY_META: u8 = 0;
const PRIORITY_CONTROL: u8 = 1;
const PRIORITY_NOTE_OFF: u8 = 2;
const PRIORITY_NOTE_ON: u8 = 3;

/// Rounds a canonical tick to SMF resolution.
fn quantize(tick: ScoreTick) -> u64 {
    let tick = tick.0.max(0);
    (tick.saturating_add(TICK_DIVISOR / 2) / TICK_DIVISOR) as u64
}

fn smf_tick_seconds(spine: &FormSpine, tick: u64) -> Seconds {
    seconds_at_tick(spine, ScoreTick((tick as i64).saturating_mul(TICK_DIVISOR)))
}

/// Quantises a performed time, recording `timing.quantized` when the written
/// position misses it by more than one sample period.
fn place(
    spine: &FormSpine,
    tick: ScoreTick,
    performed: Seconds,
    report: &mut FidelityReport,
    path: &str,
) -> u64 {
    let smf = quantize(tick);
    if (smf_tick_seconds(spine, smf).0 - performed.0).abs() > TIMING_TOLERANCE_S {
        report.approximated("timing.quantized", path);
    }
    smf
}

/// Absolute-time events, serialised to delta form once complete.
#[derive(Default)]
struct Timeline<'a> {
    /// `(tick, same-tick priority, event)`.
    events: Vec<(u64, u8, TrackEventKind<'a>)>,
}

impl<'a> Timeline<'a> {
    fn push(&mut self, tick: u64, priority: u8, kind: TrackEventKind<'a>) {
        self.events.push((tick, priority, kind));
    }

    fn finish(mut self, report: &mut FidelityReport, path: &str) -> Vec<TrackEvent<'a>> {
        // Stable: equal keys keep push order (a prefix stays before its note).
        self.events
            .sort_by_key(|&(tick, priority, _)| (tick, priority));
        let mut now = 0;
        let mut track = Vec::with_capacity(self.events.len() + 1);
        for (tick, _, kind) in self.events {
            let mut delta = tick - now;
            if delta > MAX_DELTA {
                report.approximated("timing.delta_overflow", path);
                delta = MAX_DELTA;
            }
            now += delta;
            track.push(TrackEvent {
                delta: u28::new(delta as u32),
                kind,
            });
        }
        track.push(TrackEvent {
            delta: u28::new(0),
            kind: TrackEventKind::Meta(MetaMessage::EndOfTrack),
        });
        track
    }
}

fn conductor<'a>(topology: &'a SessionTopology, report: &mut FidelityReport) -> Timeline<'a> {
    let spine = &topology.spine;
    let mut timeline = Timeline::default();
    timeline.push(
        0,
        PRIORITY_META,
        TrackEventKind::Meta(MetaMessage::TrackName(topology.piece_name.as_bytes())),
    );
    let mut tempo_now = None;
    let mut meter_now = None;
    for section in &spine.sections {
        let start = place(
            spine,
            section.span.start,
            spine.ticks_to_seconds(section.span.start),
            report,
            &section.id,
        );
        if meter_now != Some(section.meter) {
            meter_now = Some(section.meter);
            let unit = section.meter.unit;
            if unit.is_power_of_two() {
                timeline.push(
                    start,
                    PRIORITY_META,
                    TrackEventKind::Meta(MetaMessage::TimeSignature(
                        section.meter.beats,
                        unit.trailing_zeros() as u8,
                        24,
                        8,
                    )),
                );
            } else {
                report.dropped("transport.meter_unrepresentable", &section.id);
            }
        }

        let mut tempo = |tick: u64, micros: f64, report: &mut FidelityReport| {
            if !micros.is_finite() || micros <= 0.0 {
                report.dropped("transport.tempo_invalid", &section.id);
                return;
            }
            let value = micros
                .round()
                .clamp(1.0, f64::from(u24::max_value().as_int()));
            if (value - micros).abs() > 1e-6 {
                report.approximated("transport.tempo_quantized", &section.id);
            }
            if tempo_now != Some(value as u32) {
                tempo_now = Some(value as u32);
                timeline.push(
                    tick,
                    PRIORITY_META,
                    TrackEventKind::Meta(MetaMessage::Tempo(u24::new(value as u32))),
                );
            }
        };
        match &section.tempo {
            TempoCurve::ConstantBpm(bpm) => tempo(start, 60e6 / *bpm, report),
            TempoCurve::LinearRamp { start_bpm, end_bpm } if start_bpm == end_bpm => {
                tempo(start, 60e6 / *start_bpm, report)
            }
            TempoCurve::LinearRamp { .. } | TempoCurve::PiecewisePoints(_) => {
                // One step per beat, each matching the engine's elapsed time.
                report.approximated("transport.tempo_ramp", &section.id);
                let mut from = section.span.start;
                while from < section.span.end {
                    let to = ScoreTick(from.0.saturating_add(CANONICAL_PPQ)).min(section.span.end);
                    let seconds = spine.ticks_to_seconds(to).0 - spine.ticks_to_seconds(from).0;
                    let quarters = (to.0 - from.0) as f64 / CANONICAL_PPQ as f64;
                    tempo(quantize(from), seconds * 1e6 / quarters, report);
                    from = to;
                }
            }
        }
    }
    for ((section, part), scope) in &spine.part_overrides {
        if scope.local_meter.is_some() {
            report.approximated("transport.local_meter", &format!("{section}/{part}"));
        }
    }
    timeline
}

/// Effective parameter value: the instance override, else the spec default.
fn param_value(device: &DeviceInstanceSpec, index: u16) -> Option<f32> {
    device
        .param_values
        .iter()
        .rev()
        .find(|(i, _)| i.0 == index)
        .map(|(_, v)| *v)
        .or_else(|| {
            device
                .spec
                .params
                .iter()
                .find(|p| p.index.0 == index)
                .map(|p| p.default_value)
        })
}

/// A stereo bus node at unity gain and centre pan changes nothing.
fn is_identity_bus(device: &DeviceInstanceSpec) -> bool {
    device.spec.type_id == "bus.stereo"
        && device.patch.is_none()
        && device
            .spec
            .params
            .iter()
            .all(|p| param_value(device, p.index.0) == Some(0.0))
}

/// Lists the audio graph, which a MIDI file does not model, and records the
/// mixer states that change which notes sound.
fn report_graph(topology: &SessionTopology, report: &mut FidelityReport) {
    for device in &topology.devices {
        if matches!(
            device.spec.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        ) {
            report.outside("graph.instrument", &device.path, FidelitySeverity::Dropped);
        } else if !is_identity_bus(device) {
            report.outside("graph.device", &device.path, FidelitySeverity::Dropped);
        }
    }
    let path_of = |node: muz_types::NodeId| {
        topology
            .devices
            .iter()
            .find(|d| d.node_id == node)
            .map_or_else(|| format!("node{}", node.0), |d| d.path.clone())
    };
    for edge in &topology.edges {
        let code = if edge.is_sidechain {
            "graph.sidechain"
        } else if edge.gain_db != 0.0 {
            "graph.edge_gain"
        } else {
            continue;
        };
        let path = format!("{}->{}", path_of(edge.from), path_of(edge.to));
        report.outside(code, &path, FidelitySeverity::Dropped);
    }
    for automation in &topology.automations {
        report.outside(
            "automation.not_midi",
            &automation.node_path,
            FidelitySeverity::Dropped,
        );
    }
    for track in &topology.tracks {
        if track.pan != 0.0 {
            report.outside(
                "channel.mix_not_midi",
                &track.track_id,
                FidelitySeverity::Dropped,
            );
        }
        // A muted (or soloed-against) part would sound from the file.
        if track.mute || track.solo {
            report.dropped("channel.mute_solo_not_midi", &track.track_id);
        }
    }
    for bus in &topology.buses {
        if bus.gain_db != 0.0 || bus.pan != 0.0 {
            report.outside(
                "channel.mix_not_midi",
                &bus.bus_id,
                FidelitySeverity::Dropped,
            );
        }
    }
}

struct MidiNote {
    on: u64,
    off: u64,
    key: u8,
    velocity: u8,
    /// High Resolution Velocity Prefix LSB; zero needs no prefix.
    velocity_lsb: u8,
}

/// Velocity as `(msb, lsb)`: a plain 7-bit value (`msb / 127`, `lsb == 0`)
/// when that is exact, else a 14-bit value (`(msb << 7 | lsb) / 16383`) carried
/// with the CC 88 prefix. Never a zero MSB, which would read as note-off.
fn velocity_14bit(velocity: f32, part_id: &str, report: &mut FidelityReport) -> (u8, u8) {
    let source = f64::from(velocity);
    let seven = (source * 127.0).round();
    if source.is_finite() && (1.0..=127.0).contains(&seven) && (source * 127.0 - seven).abs() < 1e-4
    {
        return (seven as u8, 0);
    }
    let value = if source.is_finite() {
        (source * VELOCITY_STEPS)
            .round()
            .clamp(128.0, VELOCITY_STEPS) as u16
    } else {
        128
    };
    // An LSB of zero would read as a plain 7-bit velocity; nudge one step.
    let (msb, lsb) = ((value >> 7) as u8, ((value & 0x7f) as u8).max(1));
    let written = f64::from(u16::from(msb) << 7 | u16::from(lsb)) / VELOCITY_STEPS;
    if !source.is_finite() || (written - source).abs() > VELOCITY_TOLERANCE {
        report.approximated("note.velocity_quantized", part_id);
    }
    (msb, lsb)
}

/// Splits each voice at every audible tie into discrete MIDI notes.
fn midi_notes(
    notes: &[PerformedNote],
    spine: &FormSpine,
    part_id: &str,
    report: &mut FidelityReport,
) -> Vec<MidiNote> {
    let mut out = Vec::new();
    for note in notes {
        let mut open: Option<(MidiNote, f64, f32)> = None;
        for segment in &note.segments {
            let on = place(spine, segment.onset, segment.onset_s, report, part_id);
            let rounded = segment.pitch_midi.round();
            if (segment.pitch_midi - rounded).abs() > 1e-6 {
                report.approximated("note.microtonal", part_id);
            }
            let key = rounded.clamp(0.0, 127.0);
            if key != rounded {
                report.approximated("note.pitch_out_of_range", part_id);
            }
            let (velocity, velocity_lsb) = velocity_14bit(segment.velocity, part_id, report);

            if let Some((mut previous, pitch, source_velocity)) = open.take() {
                // An unchanged tone is a plain tie and merges losslessly.
                if pitch == segment.pitch_midi && source_velocity == segment.velocity {
                    open = Some((previous, pitch, source_velocity));
                    continue;
                }
                report.approximated("note.tie_glide", part_id);
                previous.off = on;
                out.push(previous);
            }
            open = Some((
                MidiNote {
                    on,
                    off: on,
                    key: key as u8,
                    velocity,
                    velocity_lsb,
                },
                segment.pitch_midi,
                segment.velocity,
            ));
        }
        if let Some((mut last, _, _)) = open {
            last.off = place(spine, note.end(), note.end_s(), report, part_id);
            out.push(last);
        }
    }
    for note in &mut out {
        if note.off <= note.on {
            report.approximated("timing.quantized", part_id);
            note.off = note.on + 1;
        }
    }
    out.sort_by_key(|n| (n.on, n.key, n.off));
    // MIDI cannot tell overlapping notes of one key apart.
    let mut sounding: BTreeMap<u8, u64> = BTreeMap::new();
    for note in &out {
        let until = sounding.entry(note.key).or_default();
        if note.on < *until {
            report.approximated("note.overlap_same_key", part_id);
        }
        *until = (*until).max(note.off);
    }
    out
}

fn control<'a>(channel: u8, controller: u8, value: u8) -> TrackEventKind<'a> {
    TrackEventKind::Midi {
        channel: u4::new(channel),
        message: MidiMessage::Controller {
            controller: u7::new(controller),
            value: u7::new(value),
        },
    }
}

/// Controllers, pitch bend and keyswitches of one part.
fn write_gestures(
    gestures: &[TimedGesture],
    spine: &FormSpine,
    channel: u8,
    part_id: &str,
    timeline: &mut Timeline<'_>,
    report: &mut FidelityReport,
) {
    let max_bend = gestures
        .iter()
        .filter_map(|g| match g.kind {
            GestureKind::PitchBend { semitones } if semitones.is_finite() => {
                Some(f64::from(semitones.abs()))
            }
            _ => None,
        })
        .reduce(f64::max);
    let range = max_bend.map(|max| {
        let needed = max.ceil().max(f64::from(DEFAULT_BEND_RANGE));
        if needed > f64::from(MAX_BEND_RANGE) {
            report.approximated("gesture.pitch_bend_out_of_range", part_id);
        }
        needed.min(f64::from(MAX_BEND_RANGE)) as u8
    });
    if let Some(range) = range {
        // RPN 0 (pitch bend sensitivity), then the null RPN.
        for (controller, value) in [
            (101, 0),
            (100, 0),
            (6, range),
            (38, 0),
            (101, 127),
            (100, 127),
        ] {
            timeline.push(0, PRIORITY_CONTROL, control(channel, controller, value));
        }
    }

    for gesture in gestures {
        match gesture.kind {
            GestureKind::ControlChange { cc, value } => {
                if cc > 127 {
                    report.dropped("gesture.cc_invalid", part_id);
                    continue;
                }
                if cc == HIRES_VELOCITY_CC {
                    // Receivers read it as the next note's velocity LSB.
                    report.approximated("gesture.cc_reserved", part_id);
                }
                let at = place(spine, gesture.at, gesture.at_s, report, part_id);
                let source = f64::from(value);
                if !source.is_finite() || !(0.0..=1.0).contains(&source) {
                    report.approximated("gesture.cc_out_of_range", part_id);
                }
                let scaled = if source.is_finite() {
                    source.clamp(0.0, 1.0) * 127.0
                } else {
                    0.0
                };
                if (scaled - scaled.round()).abs() > CC_TOLERANCE_STEPS {
                    report.approximated("gesture.cc_quantized", part_id);
                }
                timeline.push(
                    at,
                    PRIORITY_CONTROL,
                    control(channel, cc, scaled.round() as u8),
                );
            }
            GestureKind::PitchBend { semitones } => {
                // Without a finite bend there is no range, and nothing to write.
                let (Some(range), true) = (range, semitones.is_finite()) else {
                    report.dropped("gesture.pitch_bend_invalid", part_id);
                    continue;
                };
                let at = place(spine, gesture.at, gesture.at_s, report, part_id);
                let source = f64::from(semitones);
                let range = f64::from(range);
                let value = (8192.0 + source / range * 8192.0)
                    .round()
                    .clamp(0.0, 16_383.0);
                if ((value - 8192.0) / 8192.0 * range - source).abs() > BEND_TOLERANCE_ST {
                    report.approximated("gesture.pitch_bend_quantized", part_id);
                }
                timeline.push(
                    at,
                    PRIORITY_CONTROL,
                    TrackEventKind::Midi {
                        channel: u4::new(channel),
                        message: MidiMessage::PitchBend {
                            bend: PitchBend(u14::new(value as u16)),
                        },
                    },
                );
            }
            GestureKind::Keyswitch { .. } => {
                // The engine switches articulation without sounding a note;
                // a MIDI note would sound on any other receiver.
                report.dropped("gesture.keyswitch", part_id);
            }
            _ => report.dropped("gesture.unsupported", part_id),
        }
    }
}

/// Exports notes, tempo and meter as a format-1 SMF, without performance data.
/// Equivalent to [`export_smf_performed`] with no part carrying `with`
/// modifiers, gestures or expression.
pub fn export_smf(
    topology: &SessionTopology,
    parts: &BTreeMap<String, PartScore>,
    out_mid_path: &Path,
    strict: bool,
) -> Result<FidelityReport, InterchangeError> {
    export_smf_performed(topology, parts, &BTreeMap::new(), out_mid_path, strict)
}

/// Exports the performed timeline as a format-1 SMF at [`SMF_TICKS_PER_BEAT`].
/// `performance` is the compiled workspace's per-part performance table. With
/// `strict`, any non-`Exact` record rejects the export before writing.
pub fn export_smf_performed(
    topology: &SessionTopology,
    parts: &BTreeMap<String, PartScore>,
    performance: &BTreeMap<String, PartPerformanceData>,
    out_mid_path: &Path,
    strict: bool,
) -> Result<FidelityReport, InterchangeError> {
    let mut report = FidelityReport::default();
    report_graph(topology, &mut report);
    let spine = &topology.spine;

    // A score without track bindings exports every part directly.
    let sources: Vec<(&str, Option<&str>, Option<&TrackBinding>)> = if topology.tracks.is_empty() {
        parts
            .keys()
            .map(|id| (id.as_str(), Some(id.as_str()), None))
            .collect()
    } else {
        topology
            .tracks
            .iter()
            .map(|t| (t.track_id.as_str(), t.part_id.as_deref(), Some(t)))
            .collect()
    };

    let mut smf = Smf::new(Header::new(
        Format::Parallel,
        Timing::Metrical(u15::new(SMF_TICKS_PER_BEAT)),
    ));
    let timeline = conductor(topology, &mut report);
    smf.tracks.push(timeline.finish(&mut report, "conductor"));

    let mut bound: BTreeSet<&str> = BTreeSet::new();
    let mut melodic = 0_usize;
    for (name, part_id, binding) in sources {
        let Some(part_id) = part_id else { continue };
        let Some(part) = parts.get(part_id) else {
            report.dropped("track.part_missing", name);
            continue;
        };
        bound.insert(part_id);
        if !part.syllables.is_empty() {
            report.dropped("note.lyrics", part_id);
        }
        let is_drums = binding
            .and_then(|t| t.instrument_node)
            .and_then(|node| topology.devices.iter().find(|d| d.node_id == node))
            .is_some_and(|d| d.spec.type_id == "synth.drums");
        let channel = if is_drums {
            DRUM_CHANNEL
        } else {
            // Fifteen melodic channels, skipping percussion.
            let slot = (melodic % 15) as u8;
            melodic += 1;
            if melodic > 15 {
                report.approximated("channel.shared_midi_channel", name);
            }
            slot + u8::from(slot >= DRUM_CHANNEL)
        };

        let mut timeline = Timeline::default();
        timeline.push(
            0,
            PRIORITY_META,
            TrackEventKind::Meta(MetaMessage::TrackName(name.as_bytes())),
        );
        let PartTimeline {
            notes,
            gestures,
            tone_meta,
        } = perform_part(part, performance.get(part_id), spine)?;
        let sounding: BTreeSet<_> = notes
            .iter()
            .flat_map(|n| n.segments.iter().map(|s| s.tone_id))
            .collect();
        if tone_meta.iter().any(|(id, meta)| {
            sounding.contains(id)
                && meta
                    .express
                    .keys()
                    .any(|k| expression_lane_slot(k).is_some())
        }) {
            report.dropped("note.expression", part_id);
        }
        write_gestures(
            &gestures,
            spine,
            channel,
            part_id,
            &mut timeline,
            &mut report,
        );
        for note in midi_notes(&notes, spine, part_id, &mut report) {
            let event = |message| TrackEventKind::Midi {
                channel: u4::new(channel),
                message,
            };
            timeline.push(
                note.off,
                PRIORITY_NOTE_OFF,
                event(MidiMessage::NoteOff {
                    key: u7::new(note.key),
                    vel: u7::new(0),
                }),
            );
            if note.velocity_lsb != 0 {
                timeline.push(
                    note.on,
                    PRIORITY_NOTE_ON,
                    control(channel, HIRES_VELOCITY_CC, note.velocity_lsb),
                );
            }
            timeline.push(
                note.on,
                PRIORITY_NOTE_ON,
                event(MidiMessage::NoteOn {
                    key: u7::new(note.key),
                    vel: u7::new(note.velocity),
                }),
            );
        }
        smf.tracks.push(timeline.finish(&mut report, name));
    }
    for (part_id, part) in parts {
        if !bound.contains(part_id.as_str()) && !part.events.is_empty() {
            report.dropped("part.unbound", part_id);
        }
    }

    if strict && !report.passes_strict() {
        return Err(InterchangeError::StrictFidelityRejected(report));
    }
    write_atomic(out_mid_path, |file| {
        let mut bytes = Vec::new();
        smf.write_std(&mut bytes)?;
        file.write_all(&bytes)?;
        Ok(())
    })?;
    Ok(report)
}
