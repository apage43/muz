//! Bar lines of a part across the form.

use muz_types::{CANONICAL_PPQ, FormSpine, Meter, ScoreTick, TickSpan};

/// Where a tick sits in its bar and section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarPosition {
    /// Ticks since the start of the bar.
    pub in_bar: i64,
    /// Length of the bar.
    pub bar_ticks: i64,
    /// Whole bars since the meter last changed, or since the section began.
    pub bar_in_run: i64,
    /// Ticks since the start of the section.
    pub in_section: i64,
    /// Index of the section occurrence in the form (0 on a spine with no sections).
    pub section: usize,
}

struct Bar {
    start: i64,
    len: i64,
    index_in_run: i64,
}

struct SectionBars {
    span: TickSpan,
    bars: Vec<Bar>,
}

/// Bar lines of one part across the form, following section meters, meter changes inside a
/// section and the part's own local meter. Swing, groove, rubato and bar accents read their
/// phase from here, so a bar of odd length does not shift them in what follows.
pub struct PartClock<'a> {
    pub(crate) spine: &'a FormSpine,
    sections: Vec<SectionBars>,
}

impl<'a> PartClock<'a> {
    pub fn new(spine: &'a FormSpine, part_id: &str) -> Self {
        let sections = spine
            .sections
            .iter()
            .map(|sec| {
                let local = spine
                    .part_overrides
                    .get(&(sec.id.clone(), part_id.to_owned()))
                    .and_then(|scope| scope.local_meter);
                let meter_at = |tick: i64| {
                    local.unwrap_or_else(|| {
                        let upto = sec.meter_changes.partition_point(|(t, _)| t.0 <= tick);
                        upto.checked_sub(1)
                            .map_or(sec.meter, |i| sec.meter_changes[i].1)
                    })
                };
                let mut bars = Vec::new();
                let mut start = sec.span.start.0;
                let mut run: Option<(Meter, i64)> = None;
                while start < sec.span.end.0 {
                    let meter = meter_at(start);
                    let mut len = meter.bar_ticks().0.max(1);
                    // A meter change that lands inside a bar starts a new bar there.
                    if local.is_none()
                        && let Some((change, _)) =
                            sec.meter_changes.iter().find(|(t, _)| t.0 > start)
                        && change.0 < start + len
                    {
                        len = change.0 - start;
                    }
                    let index_in_run = match run {
                        Some((m, n)) if m == meter => n + 1,
                        _ => 0,
                    };
                    run = Some((meter, index_in_run));
                    bars.push(Bar {
                        start,
                        len,
                        index_in_run,
                    });
                    start += len;
                }
                SectionBars {
                    span: sec.span,
                    bars,
                }
            })
            .collect();
        Self { spine, sections }
    }

    /// Position of `tick` within its bar. A tick past the last section continues that
    /// section's final bar grid; a spine with no sections is read as 4/4 from tick zero.
    pub fn locate(&self, tick: ScoreTick) -> BarPosition {
        // The last section starting at or before `tick` (the first one for a tick before it).
        let upto = self.sections.partition_point(|s| s.span.start <= tick);
        let index = upto.saturating_sub(1);
        let section = self.sections.get(index).filter(|s| !s.bars.is_empty());
        let Some(section) = section else {
            let bar_ticks = 4 * CANONICAL_PPQ;
            return BarPosition {
                in_bar: tick.0.rem_euclid(bar_ticks),
                bar_ticks,
                bar_in_run: tick.0.div_euclid(bar_ticks),
                in_section: tick.0,
                section: index,
            };
        };
        let upto = section.bars.partition_point(|b| b.start <= tick.0);
        let bar = &section.bars[upto.saturating_sub(1)];
        let past = (tick.0 - bar.start).div_euclid(bar.len);
        BarPosition {
            in_bar: (tick.0 - bar.start).rem_euclid(bar.len),
            bar_ticks: bar.len,
            bar_in_run: bar.index_in_run + past,
            in_section: tick.0 - section.span.start.0,
            section: index,
        }
    }
}
