//! Static checks of a part against sampler zones and SFZ regions:
//! notes no zone answers, and held notes that outlast their recording.

use crate::samples::SampleLengths;
use crate::{SampleExtent, overrunning_tones};
use muz_perform::PerformedTone;
use muz_types::{
    DeviceInstanceSpec, GateNote, SampleZoneSpec, Seconds, SessionTopology, TrackBinding,
};

/// How many offending notes a metric names.
pub(crate) const MAX_DETAIL_NOTES: usize = 8;

pub(crate) fn instrument<'a>(
    topology: &'a SessionTopology,
    track: &TrackBinding,
) -> Option<&'a DeviceInstanceSpec> {
    let node = track.instrument_node?;
    topology.devices.iter().find(|d| d.node_id == node)
}

pub(crate) fn zone_sampler(device: &DeviceInstanceSpec) -> Option<&[SampleZoneSpec]> {
    if device.spec.type_id != "sampler.zones" {
        return None;
    }
    Some(device.extra.as_ref().map_or(&[][..], |extra| &extra.zones))
}

/// The engine's note-on zone match: key and velocity inside the zone's ranges.
/// Zones placed on the song timeline do not answer notes.
fn zone_answers(zone: &SampleZoneSpec, tone: &PerformedTone) -> bool {
    let key = tone.pitch_midi.round().clamp(0.0, 127.0) as u8;
    let velocity = (tone.velocity * 127.0).round() as u8;
    zone.song_seconds.is_none()
        && (zone.lokey..=zone.hikey).contains(&key)
        && (zone.lovel..=zone.hivel).contains(&velocity)
}

fn note(tone: &PerformedTone) -> GateNote {
    GateNote {
        tick: tone.tick_span.start,
        pitch_midi: tone.pitch_midi,
        velocity: tone.velocity,
    }
}

/// Notes that start a voice and that no zone answers, in score order. A note
/// that glides on from a sounding voice keeps that voice's zone.
fn unanswered(
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    answers: impl Fn(&PerformedTone) -> bool,
) -> Vec<GateNote> {
    tones
        .iter()
        .zip(allocations)
        .filter(|(tone, (_, glides))| !glides && !answers(tone))
        .map(|(tone, _)| note(tone))
        .collect()
}

pub(crate) fn uncovered_notes(
    zones: &[SampleZoneSpec],
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
) -> Vec<GateNote> {
    unanswered(tones, allocations, |tone| {
        zones.iter().any(|z| zone_answers(z, tone))
    })
}

/// Use the same static upper bound as the renderer's W0353 check. Articulation,
/// controller and sequencing conditions still depend on actual playback.
pub(crate) fn uncovered_sfz_notes(
    device: &DeviceInstanceSpec,
    root_dir: &std::path::Path,
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
) -> Option<Vec<GateNote>> {
    let resolved = muz_score::resolve_device_paths(device, root_dir);
    let map = muz_kernels::instrument_profile(&resolved).ok()?.coverage?;
    Some(unanswered(tones, allocations, |tone| {
        map.answers(tone.pitch_midi, tone.velocity)
    }))
}

pub(crate) struct Overruns {
    /// Held notes that reach the end of their recording before release.
    pub(crate) notes: Vec<GateNote>,
    /// A sustaining zone's sample length could not be read.
    pub(crate) unreadable: bool,
}

/// Held notes that outlast the shortest unlooped, sustaining recording they can
/// trigger. One-shot and looped zones never run out.
pub(crate) fn zone_overruns(
    zones: &[SampleZoneSpec],
    tones: &[PerformedTone],
    allocations: &[(u16, bool)],
    lengths: &mut SampleLengths<'_>,
) -> Overruns {
    let mut unreadable = false;
    let hits = overrunning_tones(tones, allocations, |tone| {
        let mut shortest: Option<(f64, SampleExtent)> = None;
        for zone in zones.iter().filter(|z| zone_answers(z, tone)) {
            if zone.one_shot || zone.loop_bounds_s.is_some() {
                continue;
            }
            let Some(file_seconds) = lengths.seconds(&zone.path) else {
                unreadable = true;
                continue;
            };
            let end = zone.end_s.map_or(file_seconds, |end| end.min(file_seconds));
            // Stretch lengthens the recording whether it is resampled or warped.
            let available = (end - zone.offset_s).max(0.0) * zone.stretch;
            let lasts = available / 2.0_f64.powf((tone.pitch_midi - zone.root_midi) / 12.0);
            if shortest.is_none_or(|(best, _)| lasts < best) {
                shortest = Some((
                    lasts,
                    SampleExtent {
                        root_midi: zone.root_midi,
                        seconds: Seconds(available),
                    },
                ));
            }
        }
        shortest.map(|(_, extent)| extent)
    });
    Overruns {
        notes: hits.iter().map(|hit| note(&tones[hit.index])).collect(),
        unreadable,
    }
}
