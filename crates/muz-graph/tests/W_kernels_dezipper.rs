#![allow(non_snake_case)]
//! Live fader, pan and mute moves are click-free in every host: a live mix override and a
//! muted edge glide. Scheduled automation is exact: a stepped `gain_db` or `pan` change lands
//! on its frame (Decision 35).

use muz_graph::{GraphExecutor, LiveMixOverride};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::{devices::param::bus_stereo, *};
use std::collections::{BTreeMap, BTreeSet};

const RATE: u32 = 48_000;
const LEVEL: f32 = 0.5;
/// A DC level of 0.5 moved by a fader in one sample jumps by up to 0.5; a glide over
/// [`muz_graph::FADER_RAMP_SECONDS`] moves it by about 0.002 per sample.
const CLICK: f32 = 0.01;

/// Instrument holding a constant level, so any jump in the output is the fader's.
struct Dc(NodeId);
impl SnapshotBlob for Dc {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, SnapshotError> {
        Ok(0)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), SnapshotError> {
        Ok(())
    }
}
impl AudioKernel for Dc {
    fn node_id(&self) -> NodeId {
        self.0
    }
    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        _: TransportSlice,
        _: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for out in audio.outputs.iter_mut() {
            out[..audio.frames].fill(LEVEL);
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

const SOURCE: NodeId = NodeId(1);
const FADER: NodeId = NodeId(2);
const MASTER: NodeId = NodeId(3);

fn spine() -> FormSpine {
    let meter = Meter { beats: 4, unit: 4 };
    FormSpine {
        key: None,
        pickup_ticks: ScoreTick(0),
        tail_s: None,
        sections: vec![SectionSpine {
            id: "a".into(),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(meter.bar_ticks().0 * 4),
            },
            meter,
            meter_changes: vec![],
            tempo: TempoCurve::ConstantBpm(120.0),
            harmony: vec![],
        }],
        part_overrides: BTreeMap::new(),
        section_keys: BTreeMap::new(),
    }
}

fn device(node_id: NodeId, path: &str, spec: DeviceSpec) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id,
        path: path.into(),
        spec,
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

/// A constant source through a track fader (`bus.stereo`) into the master bus.
fn executor() -> GraphExecutor {
    let source = DeviceSpec {
        type_id: "test.dc".into(),
        category: DeviceCategory::Instrument,
        audio_in_channels: 0,
        audio_out_channels: 2,
        sidechain_in_channels: 0,
        params: vec![],
        supports_exact_checkpoint: true,
    };
    let fader = device(
        FADER,
        "t.out",
        builtin_device_spec(bus_stereo::TYPE_ID).unwrap(),
    );
    let master = device(
        MASTER,
        "master",
        builtin_device_spec(bus_stereo::TYPE_ID).unwrap(),
    );
    let edge = |from, to| AudioEdge {
        from,
        to,
        gain_db: 0.,
        is_sidechain: false,
    };
    let topology = SessionTopology {
        piece_name: "dezipper".into(),
        spine: spine(),
        devices: vec![device(SOURCE, "t", source), fader.clone(), master.clone()],
        edges: vec![edge(SOURCE, FADER), edge(FADER, MASTER)],
        tracks: vec![TrackBinding {
            track_id: "t".into(),
            part_id: None,
            instrument_node: Some(SOURCE),
            insert_nodes: vec![FADER],
            output_bus: "master".into(),
            send_gain_db: 0.,
            pan: 0.,
            solo: false,
            extra_sends: vec![],
        }],
        buses: vec![BusBinding {
            bus_id: "master".into(),
            node_id: MASTER,
            insert_nodes: vec![],
            output_bus: None,
            gain_db: 0.,
            pan: 0.,
        }],
        automations: vec![],
        gates: vec![],
    };
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    kernels.insert(SOURCE, Box::new(Dc(SOURCE)));
    kernels.insert(
        FADER,
        muz_kernels::instantiate_kernel(&fader, RATE).unwrap(),
    );
    kernels.insert(
        MASTER,
        muz_kernels::instantiate_kernel(&master, RATE).unwrap(),
    );
    GraphExecutor::new(&topology, kernels).unwrap()
}

/// Largest sample-to-sample jump on either channel.
fn largest_jump(out: &(Vec<f32>, Vec<f32>)) -> f32 {
    [&out.0, &out.1]
        .iter()
        .flat_map(|ch| ch.windows(2).map(|w| (w[1] - w[0]).abs()))
        .fold(0., f32::max)
}

/// Offline render with one parameter step on the fader at frame 1000.
fn render_step(param: usize, value: f32) -> (Vec<f32>, Vec<f32>) {
    let mut exec = executor();
    exec.try_render_with_events(
        &muz_perform::TempoMap::new(&spine()),
        RATE,
        0,
        4_096,
        |node, slice, out| {
            let at = 1_000u64;
            if node == FADER
                && (slice.start_frame..slice.start_frame + u64::from(slice.frames)).contains(&at)
            {
                out.push(GestureEvent {
                    sample_offset: (at - slice.start_frame) as u32,
                    kind: GestureKind::ParamSet {
                        param: ParamIdx(param as u16),
                        value,
                    },
                });
            }
        },
        None,
    )
    .unwrap()
}

#[test]
fn X_kernels_a_scheduled_fader_step_lands_on_its_frame() {
    let out = render_step(bus_stereo::GAIN_DB, -40.);
    assert_eq!(out.0[999], LEVEL);
    let expected = LEVEL * 0.01;
    assert!((out.0[1_000] - expected).abs() < 1e-6, "{}", out.0[1_000]);
    assert!((out.0[1_001] - expected).abs() < 1e-6, "{}", out.0[1_001]);
}

#[test]
fn X_kernels_a_scheduled_pan_step_lands_on_its_frame() {
    let out = render_step(bus_stereo::PAN, 1.);
    assert_eq!(out.1[999], out.0[999]);
    assert!(
        out.0[1_000].abs() < 1e-6,
        "left after a hard-right pan: {}",
        out.0[1_000]
    );
    assert_eq!(out.1[1_000], LEVEL);
}

/// Renders `blocks` live blocks of 256 frames, calling `before` ahead of each.
fn live(
    exec: &mut GraphExecutor,
    blocks: usize,
    mut before: impl FnMut(usize, &mut GraphExecutor) -> BTreeMap<NodeId, LiveMixOverride>,
) -> (Vec<f32>, Vec<f32>) {
    let spine = spine();
    let mut out = (Vec::new(), Vec::new());
    let (mut l, mut r) = ([0.; 256], [0.; 256]);
    let (mut pl, mut pr) = ([0.; 1], [0.; 1]);
    for b in 0..blocks {
        let overrides = before(b, exec);
        exec.try_render_block_live(
            &spine,
            RATE,
            (b * 256) as u64,
            256,
            |_, _, _| {},
            &overrides,
            &[SOURCE],
            &mut l,
            &mut r,
            &mut pl,
            &mut pr,
        )
        .unwrap();
        out.0.extend_from_slice(&l);
        out.1.extend_from_slice(&r);
    }
    out
}

#[test]
fn W_kernels_live_fader_pan_and_mute_overrides_glide() {
    let mut exec = executor();
    let out = live(&mut exec, 24, |b, _| {
        let mix = match b {
            0..4 => LiveMixOverride::from_db_delta(0., 0., true),
            4..8 => LiveMixOverride::from_db_delta(-40., 0., true),
            8..12 => LiveMixOverride::from_db_delta(0., -1., true),
            12..16 => LiveMixOverride::from_db_delta(0., 0., false),
            _ => LiveMixOverride::from_db_delta(0., 0.5, true),
        };
        BTreeMap::from([(SOURCE, mix)])
    });
    assert!(
        largest_jump(&out) < CLICK,
        "live override clicks: jump {}",
        largest_jump(&out)
    );
    // Each move lands by the end of its four blocks.
    assert!((out.0[8 * 256 - 1] - LEVEL * 0.01).abs() < 1e-4);
    assert!(out.1[12 * 256 - 1].abs() < 1e-6);
    assert_eq!(out.0[16 * 256 - 1], 0.);
    // A stream that starts afresh jumps straight to its override: nothing to glide from.
    let mut exec = executor();
    let quiet = live(&mut exec, 1, |_, _| {
        BTreeMap::from([(SOURCE, LiveMixOverride::from_db_delta(-40., 0., true))])
    });
    assert!((quiet.0[0] - LEVEL * 0.01).abs() < 1e-6, "{}", quiet.0[0]);
}

#[test]
fn W_kernels_muting_an_edge_glides() {
    let mut exec = executor();
    let out = live(&mut exec, 12, |b, exec| {
        let muted = if (4..8).contains(&b) {
            BTreeSet::from([(FADER, MASTER)])
        } else {
            BTreeSet::new()
        };
        exec.set_muted_edges(&muted);
        BTreeMap::new()
    });
    assert!(
        largest_jump(&out) < CLICK,
        "edge mute clicks: jump {}",
        largest_jump(&out)
    );
    assert_eq!(out.0[8 * 256 - 1], 0.);
    assert_eq!(out.0[12 * 256 - 1], LEVEL);
}

/// Offline render of `start..start + frames` sending the fader `events` (timeline frame, kind).
fn render_fader_events(
    start: u64,
    frames: usize,
    events: &[(u64, GestureKind)],
) -> (Vec<f32>, Vec<f32>) {
    let mut exec = executor();
    exec.try_render_with_events(
        &muz_perform::TempoMap::new(&spine()),
        RATE,
        start,
        frames,
        |node, slice, out| {
            if node != FADER {
                return;
            }
            let span = slice.start_frame..slice.start_frame + u64::from(slice.frames);
            for &(at, kind) in events {
                if span.contains(&at) {
                    out.push(GestureEvent {
                        sample_offset: (at - slice.start_frame) as u32,
                        kind,
                    });
                }
            }
        },
        None,
    )
    .unwrap()
}

fn gain_set(value: f32) -> GestureKind {
    GestureKind::ParamSet {
        param: ParamIdx(bus_stereo::GAIN_DB as u16),
        value,
    }
}

fn gain_ramp(target: f32, duration_frames: u32) -> GestureKind {
    GestureKind::ParamLinearRamp {
        param: ParamIdx(bus_stereo::GAIN_DB as u16),
        target,
        duration_frames,
    }
}

fn db(level_db: f32) -> f32 {
    LEVEL * 10f32.powf(level_db / 20.)
}

/// Automation writes a ramp as a set of its starting value followed, at the same frame, by the
/// ramp: the set anchors the ramp and must not become a glide, or the ramp starts from wherever
/// the fader happened to be.
#[test]
fn W_kernels_an_automation_ramp_keeps_its_starting_value() {
    let out = render_fader_events(
        0,
        8_192,
        &[(1_000, gain_set(-40.)), (1_000, gain_ramp(0., 4_000))],
    );
    assert_eq!(out.0[999], LEVEL);
    assert!(
        (out.0[1_000] - db(-40.)).abs() < 1e-4,
        "ramp start {}",
        out.0[1_000]
    );
    assert!(
        (out.0[3_000] - db(-20.)).abs() < 1e-3,
        "ramp midpoint {}",
        out.0[3_000]
    );
    assert!((out.0[5_100] - LEVEL).abs() < 1e-6);
}

/// The events at the first frame of a stream are its starting state (initial automation values,
/// or the chase at a section or seek origin): there is nothing to glide from, so they apply at
/// once, in a full render from frame zero and in a stream opened later.
#[test]
fn W_kernels_a_stream_starts_at_its_chased_fader_value() {
    let full = render_fader_events(0, 2_048, &[(0, gain_set(-40.))]);
    assert!((full.0[0] - db(-40.)).abs() < 1e-6, "{}", full.0[0]);
    let later = render_fader_events(4_800, 2_048, &[(4_800, gain_set(-40.))]);
    assert!((later.0[0] - db(-40.)).abs() < 1e-6, "{}", later.0[0]);
    // A chased ramp in progress continues from its chased value.
    let chased = render_fader_events(
        4_800,
        4_096,
        &[(4_800, gain_set(-30.)), (4_800, gain_ramp(0., 3_000))],
    );
    assert!((chased.0[0] - db(-30.)).abs() < 1e-4, "{}", chased.0[0]);
    assert!(
        (chased.0[1_500] - db(-15.)).abs() < 1e-3,
        "{}",
        chased.0[1_500]
    );
    // A later step in the same stream lands on its frame.
    let stepped = render_fader_events(
        4_800,
        4_096,
        &[(4_800, gain_set(-40.)), (6_000, gain_set(0.))],
    );
    assert!((stepped.0[1_199] - db(-40.)).abs() < 1e-6);
    assert_eq!(stepped.0[1_200], LEVEL);
}

/// Real automation through the scheduled render (the parallel offline pipeline when it applies)
/// and the block path: both start at the automated value, keep the ramp's shape, land the
/// stepped breakpoints exactly on their frames, and agree sample for sample.
#[test]
fn X_kernels_scheduled_automation_steps_exactly_and_keeps_ramps_on_every_path() {
    let beat = |b: i64| ScoreTick(b * CANONICAL_PPQ);
    let gain = ParamIdx(bus_stereo::GAIN_DB as u16);
    let segment = |span: TickSpan, from: f32, to: f32, waypoints| AutomationSegment {
        target_node: FADER,
        node_path: "t.out".into(),
        param: gain,
        span,
        from_value: from,
        to_value: to,
        smooth: false,
        waypoints,
    };
    let automations = [
        // A fade in from -40 dB over the first beat (24,000 frames at 120 bpm).
        segment(
            TickSpan {
                start: beat(0),
                end: beat(1),
            },
            -40.,
            0.,
            vec![],
        ),
        // Held breakpoints: -6 dB at beat 2, -20 dB at beat 3.
        segment(
            TickSpan {
                start: beat(2),
                end: beat(3),
            },
            -6.,
            -20.,
            vec![(beat(2), -6., false), (beat(3), -20., false)],
        ),
    ];
    let spine = spine();
    let schedule = muz_perform::GestureSchedule::new(&automations, &spine, RATE);
    let frames = 80_000;
    let scheduled = executor()
        .try_render_scheduled(&schedule, RATE, 0, frames)
        .unwrap();
    let block = executor()
        .try_render_with_events(
            &schedule.tempo,
            RATE,
            0,
            frames,
            |id, slice, out| schedule.events_for_block(id, slice.start_frame, slice.frames, out),
            None,
        )
        .unwrap();
    assert!(scheduled == block, "the scheduled and block paths differ");
    let out = scheduled;
    assert!(
        (out.0[0] - db(-40.)).abs() < 1e-5,
        "fade start {}",
        out.0[0]
    );
    assert!(
        (out.0[12_000] - db(-20.)).abs() < 1e-3,
        "fade midpoint {}",
        out.0[12_000]
    );
    assert!((out.0[47_999] - LEVEL).abs() < 1e-6, "{}", out.0[47_999]);
    assert!((out.0[48_000] - db(-6.)).abs() < 1e-6, "{}", out.0[48_000]);
    assert!((out.0[71_999] - db(-6.)).abs() < 1e-6, "{}", out.0[71_999]);
    assert!((out.0[72_000] - db(-20.)).abs() < 1e-6, "{}", out.0[72_000]);
}

/// De-clicked `smooth_step` automation (`smooth: true` with `ramp = false` waypoints)
/// eliminates instantaneous single-sample gain jumps while preserving held step plateaus
/// and clamping micro-ramps cleanly on ultra-short segments.
#[test]
fn X_kernels_smooth_step_automation_eliminates_clicks_and_clamps_short_segments() {
    let beat = |b: f64| ScoreTick((b * CANONICAL_PPQ as f64).round() as i64);
    let gain = ParamIdx(bus_stereo::GAIN_DB as u16);
    let make = |smooth: bool, waypoints: Vec<(ScoreTick, f32, bool)>| AutomationSegment {
        target_node: FADER,
        node_path: "t.out".into(),
        param: gain,
        span: TickSpan {
            start: waypoints.first().unwrap().0,
            end: waypoints.last().unwrap().0,
        },
        from_value: waypoints.first().unwrap().1,
        to_value: waypoints.last().unwrap().1,
        smooth,
        waypoints,
    };

    // At 120 bpm and 48 kHz: 1 beat = 24,000 frames; 4 ms glide = 192 frames.
    // Include both normal half-beat holds and an ultra-short 2 ms (96-frame = 0.004 beat) segment.
    let waypoints = vec![
        (beat(0.0), -24.0, false),
        (beat(0.5), 0.0, false),
        (beat(1.0), -24.0, false),
        (beat(1.004), 0.0, false), // 96 frames after beat 1.0 -> clamps 192-frame glide to 96
        (beat(1.5), -18.0, false),
    ];

    let spine = spine();
    let frames = 48_000;

    let hard_sched =
        muz_perform::GestureSchedule::new(&[make(false, waypoints.clone())], &spine, RATE);
    let hard = executor()
        .try_render_scheduled(&hard_sched, RATE, 0, frames)
        .unwrap();

    let smooth_sched = muz_perform::GestureSchedule::new(&[make(true, waypoints)], &spine, RATE);
    let smooth = executor()
        .try_render_scheduled(&smooth_sched, RATE, 0, frames)
        .unwrap();
    let smooth_block = executor()
        .try_render_with_events(
            &smooth_sched.tempo,
            RATE,
            0,
            frames,
            |id, slice, out| {
                smooth_sched.events_for_block(id, slice.start_frame, slice.frames, out)
            },
            None,
        )
        .unwrap();
    assert_eq!(smooth, smooth_block, "scheduled and block paths must match");

    let max_step_delta = |samples: &[f32]| -> f32 {
        samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max)
    };

    // Hard `"step"` produces a massive instantaneous jump at beat 0.5 (frame 12,000).
    let hard_jump = (hard.0[12_000] - hard.0[11_999]).abs();
    assert!(
        hard_jump > 0.90 * (LEVEL - db(-24.0)),
        "expected hard step discontinuity, got {hard_jump}"
    );

    // `"smooth_step"` must have zero instantaneous jump anywhere across all transitions
    // (including the 2 ms clamped segment at frame 24,000..24,096).
    let smooth_peak_delta = max_step_delta(&smooth.0);
    assert!(
        smooth_peak_delta < 0.04 * LEVEL,
        "smooth_step must eliminate single-sample gain clicks (max delta = {smooth_peak_delta}, LEVEL = {LEVEL})"
    );

    // Holds exact -24 dB right up to beat 0.5 (frame 11,999), is mid-ramp at +96 frames,
    // and reaches exact 0 dB by +200 frames (~4 ms).
    assert!((smooth.0[11_999] - db(-24.0)).abs() < 1e-5);
    assert!(smooth.0[12_096] > db(-24.0) * 1.2 && smooth.0[12_096] < LEVEL * 0.9);
    assert!((smooth.0[12_200] - LEVEL).abs() < 1e-5);

    // Short 2 ms segment [24,000..24,096) clamps cleanly and lands on -24 dB before stepping back up.
    assert!((smooth.0[24_095] - db(-24.0)).abs() < 0.05 * LEVEL);
    // Final plateau settles cleanly at -18 dB after its 4 ms ramp.
    assert!((smooth.0[36_250] - db(-18.0)).abs() < 1e-5);
}
