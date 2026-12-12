use super::*;
use muz_types::SourceLocation;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ActiveSourceLocation {
    pub file: PathBuf,
    pub line: usize,
    pub track_id: String,
    pub exact_tone: bool,
}

#[derive(Clone, Debug, Default)]
pub(in crate::state) struct PreparedAudioSource {
    pub(super) key: String,
    provenance: Vec<TrackProvenance>,
}

impl PreparedAudioSource {
    pub(in crate::state) fn new(plan: &muz_perform::PerformancePlan<'_>) -> Self {
        Self {
            key: audio_cache::workspace_key(plan.workspace()),
            provenance: provenance_index(plan),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct TrackProvenance {
    pub(super) notes: Vec<SourceNote>,
}

#[derive(Clone, Debug)]
pub(super) struct SourceNote {
    tone: muz_types::DefId,
    start: f64,
    end: f64,
    pub(super) location: ActiveSourceLocation,
    max_end: f64,
}

fn locate_note(
    ws: &CompiledWorkspace,
    line_starts: &BTreeMap<&Path, Vec<usize>>,
    track: &TrackBinding,
    source: &SourceLocation,
    exact_tone: bool,
) -> Option<ActiveSourceLocation> {
    let path = Path::new(&source.file);
    let (file, text) = ws.source.files.get_key_value(path).or_else(|| {
        ws.source
            .files
            .get_key_value(&ws.source.root_dir.join(path))
    })?;
    let byte = source.span.start as usize;
    if !text.is_char_boundary(byte) {
        return None;
    }
    let line = 1 + line_starts
        .get(file.as_path())?
        .partition_point(|&start| start <= byte);
    Some(ActiveSourceLocation {
        file: file.clone(),
        line,
        track_id: track.track_id.clone(),
        exact_tone,
    })
}

pub(super) fn provenance_index(plan: &muz_perform::PerformancePlan<'_>) -> Vec<TrackProvenance> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let line_starts = ws
        .source
        .files
        .iter()
        .map(|(file, text)| {
            let starts = text.match_indices('\n').map(|(at, _)| at + 1).collect();
            (file.as_path(), starts)
        })
        .collect();
    topo.tracks
        .iter()
        .map(|track| {
            let Some(realization) = plan.track(&track.track_id) else {
                return TrackProvenance::default();
            };
            let part = realization.written();
            let perf = &part.performance;
            let Ok(performed) = realization.performed() else {
                return TrackProvenance::default();
            };
            let declarations: BTreeMap<_, _> = perf
                .sources
                .iter()
                .filter_map(|source| {
                    let location = locate_note(
                        ws,
                        &line_starts,
                        track,
                        &SourceLocation {
                            file: source.file.clone(),
                            span: source.span,
                        },
                        false,
                    )?;
                    Some(source.tones.iter().map(move |id| (*id, location.clone())))
                })
                .flatten()
                .collect();
            let places: Vec<_> = part
                .score
                .events
                .iter()
                .filter_map(|event| {
                    let ScoreEvent::Voicing { at, tones, .. } = event;
                    let location = tones.iter().find_map(|tone| declarations.get(&tone.id))?;
                    Some((*at, location))
                })
                .collect();
            let fallback = |tick: ScoreTick| {
                let next = places.partition_point(|(at, _)| *at < tick);
                let adjacent = next.saturating_sub(1)..(next + 1).min(places.len());
                places[adjacent]
                    .iter()
                    .min_by_key(|(at, _)| at.0.abs_diff(tick.0))
                    .map(|(_, location)| (*location).clone())
            };
            let sustained: BTreeSet<_> = performed
                .tones
                .iter()
                .zip(&performed.allocations)
                .filter_map(|(tone, &(_, glide))| {
                    if glide {
                        tone.tie_from.map(|tie| tie.prev_tone)
                    } else {
                        None
                    }
                })
                .collect();
            let mut next_onset = BTreeMap::new();
            let mut notes: Vec<_> = performed
                .tones
                .iter()
                .zip(&performed.allocations)
                .rev()
                .filter_map(|(tone, &(voice, _))| {
                    let start = tone.onset.0;
                    let next = next_onset.insert(voice, start);
                    let end = next.map_or(tone.release.0, |next| {
                        if sustained.contains(&tone.tone_id) {
                            next
                        } else {
                            next.min(tone.release.0)
                        }
                    });
                    if tone.velocity <= 0.0 || start >= end {
                        return None;
                    }
                    let location = perf
                        .tone_sources
                        .get(&tone.tone_id)
                        .and_then(|source| locate_note(ws, &line_starts, track, source, true))
                        .or_else(|| declarations.get(&tone.tone_id).cloned())
                        .or_else(|| fallback(tone.tick_span.start))?;
                    Some(SourceNote {
                        tone: tone.tone_id,
                        start,
                        end,
                        location,
                        max_end: 0.0,
                    })
                })
                .collect();
            notes.sort_by(|a, b| a.start.total_cmp(&b.start));
            let mut end = 0.0_f64;
            for note in &mut notes {
                end = end.max(note.end);
                note.max_end = end;
            }
            TrackProvenance { notes }
        })
        .collect()
}

impl DeskState {
    pub(in crate::state) fn sounding_tones(
        &self,
        index: usize,
        tick: ScoreTick,
    ) -> Vec<muz_types::DefId> {
        let now = self.document.topology.spine.ticks_to_seconds(tick).0;
        let Some(track) = self.audio_backend.source.provenance.get(index) else {
            return Vec::new();
        };
        let end = track.notes.partition_point(|n| n.start <= now);
        track.notes[..end]
            .iter()
            .rev()
            .take_while(|n| n.max_end > now)
            .filter(|n| n.end > now)
            .map(|n| n.tone)
            .collect()
    }

    pub fn active_source_locations(&self, tick: ScoreTick) -> Vec<ActiveSourceLocation> {
        let now = self.document.topology.spine.ticks_to_seconds(tick).0;
        let audible = self.track_audibilities();
        let bounce = self
            .audio_backend
            .bounce
            .as_ref()
            .filter(|_| !self.abx.compare_active);
        let mut locations = Vec::new();
        for (index, track) in self.document.topology.tracks.iter().enumerate() {
            let hears_track = bounce.map_or_else(
                || audible.get(index).copied().unwrap_or(true) && !self.is_track_score_muted(index),
                |bounce| bounce.audible_tracks.contains(&track.track_id),
            );
            if !hears_track {
                continue;
            }
            let Some(provenance) = self.audio_backend.source.provenance.get(index) else {
                continue;
            };
            let end = provenance.notes.partition_point(|note| note.start <= now);
            for note in provenance.notes[..end]
                .iter()
                .rev()
                .take_while(|note| note.max_end > now)
            {
                if note.end > now {
                    locations.push(note.location.clone());
                }
            }
        }
        locations.sort();
        locations.dedup();
        locations
    }

    pub(in crate::state) fn refresh_provenance(&mut self, now: Instant, immediate: bool) -> bool {
        if self.transport.playing
            && !immediate
            && self.audio_backend.provenance_at.is_some_and(|then| {
                now.saturating_duration_since(then) < Duration::from_millis(250)
            })
        {
            return false;
        }
        self.audio_backend.provenance_at = self.transport.playing.then_some(now);
        let locations = if self.transport.playing {
            self.active_source_locations(self.playhead_tick())
        } else {
            Vec::new()
        };
        let exact = !locations.is_empty() && locations.iter().all(|location| location.exact_tone);
        let mut lines = BTreeMap::<_, Vec<_>>::new();
        for location in locations {
            let file_lines = lines.entry(location.file).or_default();
            if file_lines.last() != Some(&location.line) {
                file_lines.push(location.line);
            }
        }
        let lines_changed = self.active_provenance_lines != lines;
        if lines_changed {
            self.active_provenance_lines = lines;
            self.provenance_version = self.provenance_version.saturating_add(1);
        }
        let exact_changed = self.provenance_exact != exact;
        self.provenance_exact = exact;
        lines_changed || exact_changed
    }
}

#[test]
fn rolled_stops_leave_the_active_source_before_the_synth_releases() {
    let ws = muz_score::compile_source_str(
        "layers.mz",
        r#"piece layers
meter 4/4
tempo 120bpm
form a:1
part lead in a : Poly {
 score { | [g3 d4 a4]:h e5:h | }
 with strum(down 10ms)
}
track keys = lead -> synth.studio() -> master
track bow = lead -> synth.string_instrument() -> master
"#,
    )
    .unwrap();
    let plan = muz_perform::PerformancePlan::new(&ws, &ws.topology);
    let index = provenance_index(&plan);
    assert_eq!(plan.lowering_count(), 2);
    for (tr, row) in ws.topology.tracks.iter().zip(&index) {
        let active = row
            .notes
            .iter()
            .filter(|n| n.start <= 0.1 && n.end > 0.1)
            .count();
        assert_eq!(active, if tr.track_id == "bow" { 2 } else { 3 });
        assert!(row.notes.iter().all(|n| n.location.exact_tone));
    }
}
