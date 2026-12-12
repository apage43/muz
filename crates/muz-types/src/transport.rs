//! A bar map built from a particular form or part. Song positions are
//! half-open. The pickup is bar zero, beats and section bars start at one.
use crate::{Bar, CANONICAL_PPQ, FormSpine, ScoreTick, TickSpan};
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumberedBar {
    pub number: u32,
    pub section_index: usize,
    pub section_bar: u32,
    pub bar: Bar,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BarMap(Vec<NumberedBar>);

impl FormSpine {
    /// A part's numbering follows its own meter through the whole form.
    pub fn bar_map(&self, part: Option<&str>) -> BarMap {
        let mut bars = Vec::new();
        let mut number = u32::from(self.pickup_section().is_none());
        for (section_index, section) in self.sections.iter().enumerate() {
            let entries = part.map_or_else(|| section.bars(), |name| self.part_bars(name, section));
            for (index, bar) in entries.into_iter().enumerate() {
                bars.push(NumberedBar {
                    number,
                    section_index,
                    section_bar: index as u32 + 1,
                    bar,
                });
                number += 1;
            }
        }
        BarMap(bars)
    }

    pub fn export_tail_seconds(&self) -> f64 {
        self.tail_s
            .filter(|t| t.is_finite() && *t >= 0.0)
            .unwrap_or(crate::DEFAULT_TAIL_SECONDS)
    }
}

impl Bar {
    /// Tick spans of the meter's denominator beats. A pickup or a local
    /// meter may have an incomplete last beat.
    pub fn beats(self) -> impl Iterator<Item = TickSpan> {
        let unit = i64::from(self.meter.unit.max(1));
        let boundary = move |n: i64| {
            ScoreTick(self.start.0.saturating_add(n * CANONICAL_PPQ * 4 / unit)).min(self.end)
        };
        (0..i64::from(self.meter.beats))
            .map(move |n| TickSpan {
                start: boundary(n),
                end: boundary(n + 1),
            })
            .take_while(|beat| beat.start < beat.end)
    }

    pub fn beat_at(self, tick: ScoreTick) -> Option<(u32, TickSpan)> {
        self.beats()
            .enumerate()
            .find(|(_, span)| tick >= span.start && tick < span.end)
            .map(|(i, span)| (i as u32 + 1, span))
    }
}

impl BarMap {
    pub fn entries(&self) -> &[NumberedBar] {
        &self.0
    }

    pub fn at(&self, tick: ScoreTick) -> Option<NumberedBar> {
        let i = self.0.partition_point(|b| b.bar.end <= tick);
        self.0.get(i).copied().filter(|b| tick >= b.bar.start)
    }

    pub fn first_number(&self) -> u32 {
        self.0.first().map_or(1, |b| b.number)
    }
    pub fn last_number(&self) -> u32 {
        self.0.last().map_or(1, |b| b.number)
    }

    /// Clamp outside ticks to the nearest bar for selection controls.
    pub fn number_at(&self, tick: ScoreTick) -> u32 {
        self.at(tick).map_or_else(
            || {
                if tick < ScoreTick::ZERO {
                    self.first_number()
                } else {
                    self.last_number()
                }
            },
            |b| b.number,
        )
    }

    /// Include both numbered bars, exclude the tick at the right edge.
    pub fn span(&self, from: u32, through: u32) -> Option<TickSpan> {
        let first = self.first_number();
        let last = self.last_number();
        let a = from.clamp(first, last);
        let b = through.clamp(a, last);
        Some(TickSpan {
            start: self.0.get((a - first) as usize)?.bar.start,
            end: self.0.get((b - first) as usize)?.bar.end,
        })
    }

    pub fn covering(&self, span: TickSpan) -> (u32, u32) {
        let last = ScoreTick(span.end.0.saturating_sub(1)).max(span.start);
        (self.number_at(span.start), self.number_at(last))
    }

    pub fn nearest_boundary(&self, tick: ScoreTick) -> ScoreTick {
        if let Some(entry) = self.at(tick) {
            let bar = entry.bar;
            if tick.0 - bar.start.0 < bar.end.0 - tick.0 {
                bar.start
            } else {
                bar.end
            }
        } else if tick < ScoreTick::ZERO {
            ScoreTick::ZERO
        } else {
            self.0.last().map_or(ScoreTick::ZERO, |b| b.bar.end)
        }
    }
}
