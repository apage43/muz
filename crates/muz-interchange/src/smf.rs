//! Standard MIDI File adapter. SMF carries notes, tempo and meter only; every
//! other loss is recorded so `--strict` can reject it.

use crate::{
    FidelityReport, InterchangeError,
    notes::{PerformedNote, perform_part},
    write_atomic,
};
use midly::{
    Format, Header, MetaMessage, MidiMessage, Smf, Timing, TrackEvent, TrackEventKind,
    num::{u4, u7, u15, u24, u28},
};
use muz_score::PartScore;
use muz_types::{
    CANONICAL_PPQ, DeviceCategory, ScoreTick, SessionTopology, TempoCurve, TrackBinding,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
};

const TICKS_PER_BEAT: u16 = 960;
const TICK_DIVISOR: i64 = CANONICAL_PPQ / TICKS_PER_BEAT as i64;
const MAX_DELTA: u64 = (1 << 28) - 1;
const DRUM_CHANNEL: u8 = 9;

/// Rounds a canonical tick to SMF resolution, reporting whether it moved.
fn quantize(tick: ScoreTick) -> (u64, bool) {
    let tick = tick.0.max(0);
    let rounded = tick.saturating_add(TICK_DIVISOR / 2) / TICK_DIVISOR;
    (rounded as u64, tick % TICK_DIVISOR != 0)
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
        0,
        TrackEventKind::Meta(MetaMessage::TrackName(topology.piece_name.as_bytes())),
    );
    let mut tempo_now = None;
    let mut meter_now = None;
    for section in &spine.sections {
        let (start, moved) = quantize(section.span.start);
        if moved {
            report.approximated("timing.quantized", &section.id);
        }
        if meter_now != Some(section.meter) {
            meter_now = Some(section.meter);
            let unit = section.meter.unit;
            if unit.is_power_of_two() {
                timeline.push(
                    start,
                    0,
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
                    0,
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
                    tempo(quantize(from).0, seconds * 1e6 / quarters, report);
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

/// Records everything about the audio graph that a MIDI file cannot hold.
fn report_graph_losses(topology: &SessionTopology, report: &mut FidelityReport) {
    for device in &topology.devices {
        if matches!(
            device.spec.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        ) {
            // Notes survive; the sound that renders them does not.
            report.approximated("graph.instrument_not_midi", &device.path);
        } else {
            report.dropped("graph.device_not_midi", &device.path);
        }
    }
    for edge in &topology.edges {
        let path = format!("node{}->node{}", edge.from.0, edge.to.0);
        report.dropped("graph.edge_not_midi", &path);
    }
    for automation in &topology.automations {
        report.dropped("automation.not_midi", &automation.node_path);
    }
    for track in &topology.tracks {
        if track.send_gain_db != 0.0 || track.pan != 0.0 {
            report.dropped("channel.mix_not_midi", &track.track_id);
        }
        if track.mute || track.solo {
            report.dropped("channel.mute_solo_not_midi", &track.track_id);
        }
    }
    for bus in &topology.buses {
        if bus.gain_db != 0.0 {
            report.dropped("channel.mix_not_midi", &bus.bus_id);
        }
    }
}

struct MidiNote {
    on: u64,
    off: u64,
    key: u8,
    velocity: u8,
}

/// Splits each voice at every audible tie into discrete MIDI notes.
fn midi_notes(
    notes: &[PerformedNote],
    part_id: &str,
    report: &mut FidelityReport,
) -> Vec<MidiNote> {
    let mut out = Vec::new();
    for note in notes {
        let mut open: Option<(MidiNote, f64, f32)> = None;
        for segment in &note.segments {
            let (on, on_moved) = quantize(segment.onset);
            if on_moved {
                report.approximated("timing.quantized", part_id);
            }
            let rounded = segment.pitch_midi.round();
            if (segment.pitch_midi - rounded).abs() > 1e-6 {
                report.approximated("note.microtonal", part_id);
            }
            let key = rounded.clamp(0.0, 127.0);
            if key != rounded {
                report.approximated("note.pitch_out_of_range", part_id);
            }
            let scaled = f64::from(segment.velocity) * 127.0;
            // A zero velocity would read as note-off.
            let velocity = scaled.round().clamp(1.0, 127.0);
            if (scaled - velocity).abs() > 1e-4 {
                report.approximated("note.velocity_quantized", part_id);
            }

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
                    velocity: velocity as u8,
                },
                segment.pitch_midi,
                segment.velocity,
            ));
        }
        if let Some((mut last, _, _)) = open {
            let (off, moved) = quantize(note.end());
            if moved {
                report.approximated("timing.quantized", part_id);
            }
            last.off = off;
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

/// Exports notes, tempo and meter as a format-1 SMF at 960 ticks per beat. With
/// `strict`, any non-`Exact` record rejects the export before writing.
pub fn export_smf(
    topology: &SessionTopology,
    parts: &BTreeMap<String, PartScore>,
    out_mid_path: &Path,
    strict: bool,
) -> Result<FidelityReport, InterchangeError> {
    let mut report = FidelityReport::default();
    report_graph_losses(topology, &mut report);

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
        Timing::Metrical(u15::new(TICKS_PER_BEAT)),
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
            0,
            TrackEventKind::Meta(MetaMessage::TrackName(name.as_bytes())),
        );
        let performed = perform_part(part, &topology.spine)?;
        for note in midi_notes(&performed, part_id, &mut report) {
            let event = |message| TrackEventKind::Midi {
                channel: u4::new(channel),
                message,
            };
            // Releases precede attacks that share a tick.
            timeline.push(
                note.off,
                1,
                event(MidiMessage::NoteOff {
                    key: u7::new(note.key),
                    vel: u7::new(0),
                }),
            );
            timeline.push(
                note.on,
                2,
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
