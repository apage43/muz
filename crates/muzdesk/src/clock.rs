//! Zero-rebuild 60fps `rune::Live` / `LiveText` bindings for playheads, clocks,
//! and stereo peak meters.

use crate::theme;
use muz_proto::ShmTelemetrySnapshot;
use rune::{Color, El, Live, LiveText, el};
use std::fmt;

/// Convert linear amplitude to dBFS.
#[inline]
pub fn linear_to_db(x: f32) -> f32 {
    20.0 * x.max(1e-6).log10()
}

/// Meter bar color following studio headroom rules (green -> amber > -10dB -> red > -1dB).
#[inline]
pub fn meter_color(db: f32) -> Color {
    if db > -1.0 {
        theme::bad()
    } else if db > -10.0 {
        theme::warn()
    } else {
        theme::ok()
    }
}

/// Status-bar CPU readout text color based on current load, held 2 s peak, and underruns.
#[inline]
pub fn cpu_load_color(snap: &ShmTelemetrySnapshot) -> Color {
    let load_pct = snap.cpu_load_permille.max(snap.peak_load_permille) as f32 / 10.0;
    if snap.underrun_count > 0 || load_pct > 85.0 {
        theme::bad()
    } else if load_pct > 65.0 {
        theme::warn()
    } else {
        theme::dim()
    }
}

/// Status-bar CPU indicator dot color based on playback state, load/peak, and underruns.
#[inline]
pub fn cpu_dot_color(snap: &ShmTelemetrySnapshot, playing: bool) -> Color {
    let load_pct = snap.cpu_load_permille.max(snap.peak_load_permille) as f32 / 10.0;
    if snap.underrun_count > 0 || load_pct > 85.0 {
        theme::bad()
    } else if load_pct > 65.0 {
        theme::warn()
    } else if playing {
        theme::ok()
    } else {
        theme::faint()
    }
}

/// Convert linear amplitude to normalized meter fraction `0..=1` over `-60..=0 dBFS`.
#[inline]
pub fn meter_frac(linear: f32) -> f32 {
    if linear <= 1e-5 {
        0.0
    } else {
        ((linear_to_db(linear) + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

/// Horizontal or vertical meter bar driven directly by Rune `Live` values without
/// rebuilding the element tree.
#[derive(Clone)]
pub struct LiveBar {
    pub rect: Live<[f32; 4]>,
    pub color: Live<Color>,
}

impl fmt::Debug for LiveBar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveBar").finish_non_exhaustive()
    }
}

impl Default for LiveBar {
    fn default() -> Self {
        Self {
            rect: Live::new([0.0, 0.0, 0.0, 4.0]),
            color: Live::new(theme::ok()),
        }
    }
}

impl LiveBar {
    /// Update a horizontal meter bar of dimensions `(w, h)` from linear peak level.
    pub fn set_horizontal(&self, peak: f32, w: f32, h: f32) {
        let frac = meter_frac(peak);
        let fill_w = (w * frac).clamp(0.0, w);
        self.rect.set([0.0, 0.0, fill_w, h]);
        self.color.set(meter_color(linear_to_db(peak)));
    }

    /// Update a vertical meter bar (bottom-anchored) of dimensions `(w, h)` from linear peak level.
    pub fn set_vertical(&self, peak: f32, w: f32, h: f32) {
        let frac = meter_frac(peak);
        let fill_h = (h * frac).clamp(0.0, h);
        self.rect.set([0.0, (h - fill_h).max(0.0), w, fill_h]);
        self.color.set(meter_color(linear_to_db(peak)));
    }

    /// Build a horizontal `El` bound to this `LiveBar`.
    pub fn horizontal_el(&self, w: f32, h: f32, bg: Color) -> El {
        el().size(w, h)
            .radius(1.5)
            .fill(bg)
            .clip_rounded(1.5)
            .child(
                el().absolute(0.0, 0.0)
                    .size(0.0, h)
                    .radius(1.5)
                    .live_rect(&self.rect)
                    .live_fill(&self.color),
            )
    }

    /// Build a vertical `El` bound to this `LiveBar`.
    pub fn vertical_el(&self, w: f32, h: f32, bg: Color) -> El {
        el().size(w, h)
            .radius(2.0)
            .fill(bg)
            .clip_rounded(2.0)
            .child(
                el().absolute(0.0, 0.0)
                    .size(w, 0.0)
                    .radius(2.0)
                    .live_rect(&self.rect)
                    .live_fill(&self.color),
            )
    }
}

/// All live-bound 60fps presentation channels owned by `DeskState`.
#[derive(Clone)]
pub struct LiveBindings {
    pub arr_playhead: Live<[f32; 2]>,
    pub overview_playhead: Live<[f32; 2]>,
    pub sketch_playhead: Live<[f32; 2]>,
    pub clock_text: LiveText,
    pub secs_text: LiveText,
    pub lyric_text: LiveText,
    pub cpu_text: LiveText,
    pub cpu_color: Live<Color>,
    pub cpu_dot_color: Live<Color>,
    pub master_text: LiveText,
    pub master_l: LiveBar,
    pub master_r: LiveBar,
    pub master_bar_l: LiveBar,
    pub master_bar_r: LiveBar,
    pub strip_l: Vec<LiveBar>,
    pub strip_r: Vec<LiveBar>,
    pub lane_l: Vec<LiveBar>,
    pub lane_r: Vec<LiveBar>,
}

impl fmt::Debug for LiveBindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveBindings")
            .field("strips", &self.strip_l.len())
            .finish_non_exhaustive()
    }
}

impl Default for LiveBindings {
    fn default() -> Self {
        Self::new(8)
    }
}

impl LiveBindings {
    pub fn new(strip_count: usize) -> Self {
        let count = strip_count.max(1);
        Self {
            arr_playhead: Live::new([0.0, 0.0]),
            overview_playhead: Live::new([0.0, 0.0]),
            sketch_playhead: Live::new([0.0, 0.0]),
            clock_text: LiveText::new("01:1.0"),
            secs_text: LiveText::new("0.00s"),
            lyric_text: LiveText::new(""),
            cpu_text: LiveText::new("CPU 0.0% (peak 0.0%) · 48000Hz · 0 xruns"),
            cpu_color: Live::new(theme::dim()),
            cpu_dot_color: Live::new(theme::faint()),
            master_text: LiveText::new("Master -inf dBFS"),
            master_l: LiveBar::default(),
            master_r: LiveBar::default(),
            master_bar_l: LiveBar::default(),
            master_bar_r: LiveBar::default(),
            strip_l: (0..count).map(|_| LiveBar::default()).collect(),
            strip_r: (0..count).map(|_| LiveBar::default()).collect(),
            lane_l: (0..count).map(|_| LiveBar::default()).collect(),
            lane_r: (0..count).map(|_| LiveBar::default()).collect(),
        }
    }

    pub fn ensure_strip_count(&mut self, count: usize) {
        while self.strip_l.len() < count {
            self.strip_l.push(LiveBar::default());
            self.strip_r.push(LiveBar::default());
            self.lane_l.push(LiveBar::default());
            self.lane_r.push(LiveBar::default());
        }
    }

    /// Push fresh telemetry and geometry into all `Live` channels without rebuilding views.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_telemetry(
        &self,
        snap: &ShmTelemetrySnapshot,
        bar_beat: &str,
        secs: f64,
        lyric: &str,
        arr_playhead_x: f32,
        overview_playhead_x: f32,
        sketch_playhead_x: Option<f32>,
        lane_meter_w: f32,
        fader_h: f32,
        top_master_w: f32,
        compact_cpu: bool,
    ) {
        self.arr_playhead.set([arr_playhead_x, 0.0]);
        self.overview_playhead.set([overview_playhead_x, 0.0]);
        if let Some(sx) = sketch_playhead_x {
            self.sketch_playhead.set([sx, 0.0]);
        } else {
            self.sketch_playhead.set([-100.0, 0.0]);
        }
        self.clock_text.set(bar_beat.to_owned());
        self.secs_text.set(format!("{secs:.2}s"));
        self.lyric_text.set(lyric.to_owned());

        let cpu_pct = snap.cpu_load_permille as f32 / 10.0;
        let peak_pct = snap.peak_load_permille.max(snap.cpu_load_permille) as f32 / 10.0;
        let sr = snap.sample_rate.max(48_000);
        if compact_cpu {
            let sr_k = if sr.is_multiple_of(1000) {
                format!("{}k", sr / 1000)
            } else {
                format!("{:.1}k", sr as f32 / 1000.0)
            };
            self.cpu_text.set(format!(
                "CPU {cpu_pct:.1}% · {sr_k} · {} xr",
                snap.underrun_count
            ));
        } else {
            self.cpu_text.set(format!(
                "CPU {cpu_pct:.1}% (peak {peak_pct:.1}%) · {sr}Hz · {} xruns",
                snap.underrun_count
            ));
        }
        self.cpu_color.set(cpu_load_color(snap));
        self.cpu_dot_color
            .set(cpu_dot_color(snap, snap.playing != 0));

        let mpeak = snap.master_peak_l.max(snap.master_peak_r);
        let mdb = if mpeak <= 1e-5 {
            "-inf".to_owned()
        } else {
            format!("{:+.1}", linear_to_db(mpeak))
        };
        self.master_text.set(format!("Master {mdb} dBFS"));

        self.master_l.set_vertical(snap.master_peak_l, 6.0, fader_h);
        self.master_r.set_vertical(snap.master_peak_r, 6.0, fader_h);
        self.master_bar_l
            .set_horizontal(snap.master_peak_l, top_master_w, 4.0);
        self.master_bar_r
            .set_horizontal(snap.master_peak_r, top_master_w, 4.0);

        let n = self.strip_l.len().min(snap.strip_peak_l.len());
        for i in 0..n {
            let pl = snap.strip_peak_l[i];
            let pr = snap.strip_peak_r[i];
            self.strip_l[i].set_vertical(pl, 6.0, fader_h);
            self.strip_r[i].set_vertical(pr, 6.0, fader_h);
            self.lane_l[i].set_horizontal(pl, lane_meter_w, 4.0);
            self.lane_r[i].set_horizontal(pr, lane_meter_w, 4.0);
        }
    }
}
