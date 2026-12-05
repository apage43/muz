//! Columnar tone table the performance program runs over.

use crate::PerformedTone;
use muz_types::{DefId, ScoreTick, TieFrom};

/// A part's tones, one column per field. The performance program reads and writes whole
/// columns; phones and lyrics, which no op touches, stay with the input tones and are
/// rejoined by [`ToneTable::into_tones`] through the `source` column.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToneTable {
    pub tone_id: Vec<DefId>,
    pub voicing_id: Vec<DefId>,
    pub tick_start: Vec<ScoreTick>,
    pub tick_end: Vec<ScoreTick>,
    pub onset: Vec<f64>,
    pub release: Vec<f64>,
    pub pitch: Vec<f64>,
    pub velocity: Vec<f32>,
    pub tie_from: Vec<Option<TieFrom>>,
    /// Index of the input tone whose phones and lyric this row carries. A row a modifier
    /// adds (a grace note, a roll hit, a release) carries its parent's.
    pub source: Vec<u32>,
}

impl ToneTable {
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            tone_id: Vec::with_capacity(rows),
            voicing_id: Vec::with_capacity(rows),
            tick_start: Vec::with_capacity(rows),
            tick_end: Vec::with_capacity(rows),
            onset: Vec::with_capacity(rows),
            release: Vec::with_capacity(rows),
            pitch: Vec::with_capacity(rows),
            velocity: Vec::with_capacity(rows),
            tie_from: Vec::with_capacity(rows),
            source: Vec::with_capacity(rows),
        }
    }

    pub fn from_tones(tones: &[PerformedTone]) -> Self {
        let mut table = Self::with_capacity(tones.len());
        for (i, t) in tones.iter().enumerate() {
            table.tone_id.push(t.tone_id);
            table.voicing_id.push(t.voicing_id);
            table.tick_start.push(t.tick_span.start);
            table.tick_end.push(t.tick_span.end);
            table.onset.push(t.onset.0);
            table.release.push(t.release.0);
            table.pitch.push(t.pitch_midi);
            table.velocity.push(t.velocity);
            table.tie_from.push(t.tie_from);
            table.source.push(i as u32);
        }
        table
    }

    /// Rebuilds tones, taking phones and lyrics from `inputs`, the tones the table was
    /// built from.
    pub fn into_tones(self, inputs: &[PerformedTone]) -> Vec<PerformedTone> {
        (0..self.len())
            .map(|i| {
                let from = &inputs[self.source[i] as usize];
                PerformedTone {
                    tone_id: self.tone_id[i],
                    voicing_id: self.voicing_id[i],
                    tick_span: muz_types::TickSpan {
                        start: self.tick_start[i],
                        end: self.tick_end[i],
                    },
                    onset: muz_types::Seconds(self.onset[i]),
                    release: muz_types::Seconds(self.release[i]),
                    pitch_midi: self.pitch[i],
                    velocity: self.velocity[i],
                    tie_from: self.tie_from[i],
                    phones: from.phones.clone(),
                    lyric: from.lyric.clone(),
                }
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.tone_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tone_id.is_empty()
    }

    /// Appends a copy of `other`'s row `row`.
    pub(crate) fn push_row(&mut self, other: &Self, row: usize) {
        self.tone_id.push(other.tone_id[row]);
        self.voicing_id.push(other.voicing_id[row]);
        self.tick_start.push(other.tick_start[row]);
        self.tick_end.push(other.tick_end[row]);
        self.onset.push(other.onset[row]);
        self.release.push(other.release[row]);
        self.pitch.push(other.pitch[row]);
        self.velocity.push(other.velocity[row]);
        self.tie_from.push(other.tie_from[row]);
        self.source.push(other.source[row]);
    }

    /// Index of the last row.
    pub(crate) fn last(&self) -> usize {
        self.len() - 1
    }

    /// Reorders the rows so that row `i` becomes old row `order[i]`.
    pub(crate) fn permute(&mut self, order: &[usize]) {
        fn take<T: Copy>(col: &mut Vec<T>, order: &[usize]) {
            *col = order.iter().map(|&i| col[i]).collect();
        }
        take(&mut self.tone_id, order);
        take(&mut self.voicing_id, order);
        take(&mut self.tick_start, order);
        take(&mut self.tick_end, order);
        take(&mut self.onset, order);
        take(&mut self.release, order);
        take(&mut self.pitch, order);
        take(&mut self.velocity, order);
        take(&mut self.tie_from, order);
        take(&mut self.source, order);
    }
}
