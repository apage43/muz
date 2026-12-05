//! Alignment when the graph's latency spans several processing blocks, when
//! a render starts mid-timeline off the block grid, and when latency reaches
//! a device through a sidechain.
#![allow(non_snake_case)]

mod E_graph_support;
use E_graph_support::*;
use muz_graph::{CheckpointStore, RangeRequest, RangeStart, StereoBuffer};
use muz_perform::{GestureSchedule, PerformedPart};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::*;
use std::collections::BTreeMap;

/// Track `ta` clicks through a 700-frame look-ahead, track `tb` is an
/// instrument 13 frames late of its own, track `tc` is dry; the master bus
/// has a 333-frame look-ahead. Total latency: 1033 frames, four blocks.
fn long_chains(clicks: &[u64]) -> Session {
    let mut s = Session::new();
    let a = s.instrument(Clicks {
        id: NodeId(1),
        frames: clicks.to_vec(),
        amp: 1.,
        latency: 0,
    });
    let a_fx = s.effect(Lookahead::new(NodeId(2), 700));
    let b = s.instrument(Clicks {
        id: NodeId(3),
        frames: clicks.to_vec(),
        amp: 0.5,
        latency: 13,
    });
    let c = s.instrument(Clicks {
        id: NodeId(4),
        frames: clicks.to_vec(),
        amp: 0.25,
        latency: 0,
    });
    let bus = s.effect(Pass(NodeId(5)));
    let bus_fx = s.effect(Lookahead::new(NodeId(6), 333));
    s.track("ta", a, &[a_fx], Some(bus));
    s.track("tb", b, &[], Some(bus));
    s.track("tc", c, &[], Some(bus));
    s.master(bus, &[bus_fx]);
    s
}

#[test]
fn latency_longer_than_a_block_is_trimmed_on_a_mid_timeline_start() {
    let origin = 50_001;
    let clicks = [origin, origin + 255, origin + 1033, origin + 39_999];
    let (topo, mut exec) = long_chains(&clicks).build();
    assert_eq!(exec.total_latency_frames(), 1033);
    let mut stems = BTreeMap::new();
    let master = exec
        .try_render_with_events(
            &topo.spine,
            RATE,
            origin,
            40_000,
            no_events,
            Some(&mut stems),
        )
        .unwrap();
    let at = [(0, 1.75), (255, 1.75), (1033, 1.75), (39_999, 1.75)];
    assert_eq!(non_zero(&master.0), at);
    for (name, amp) in [("ta", 1.), ("tb", 0.5), ("tc", 0.25)] {
        let expected: Vec<_> = at.iter().map(|&(i, _)| (i, amp)).collect();
        assert_eq!(non_zero(&stems[name].0), expected, "stem {name}");
    }

    // The scheduled pipeline gives the same samples from the same origin.
    let (topo, mut scheduled) = long_chains(&clicks).build();
    let schedule = GestureSchedule::new(&[], &topo.spine, RATE);
    let piped = scheduled
        .try_render_scheduled(&schedule, RATE, origin, 40_000)
        .unwrap();
    assert_pipeline_ran(&scheduled);
    assert_eq!(piped, master);
}

/// Adds the sidechain input to the main input.
struct Duck(NodeId);
impl SnapshotBlob for Duck {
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
impl AudioKernel for Duck {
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
        for ch in 0..2 {
            for i in 0..audio.frames {
                let side = audio.sidechain.get(ch).map_or(0., |s| s[i]);
                audio.outputs[ch][i] = audio.inputs[ch][i] + 10. * side;
            }
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

#[test]
fn a_latent_sidechain_key_is_compensated() {
    // Track `key` clicks through 500 frames of look-ahead into the sidechain
    // of `duck` on the dry track `main`; both clicks must coincide.
    let mut s = Session::new();
    let key = s.instrument(Clicks {
        id: NodeId(1),
        frames: vec![100, 900],
        amp: 1.,
        latency: 0,
    });
    let key_fx = s.effect(Lookahead::new(NodeId(2), 500));
    let main = s.instrument(Clicks {
        id: NodeId(3),
        frames: vec![100, 900],
        amp: 0.5,
        latency: 0,
    });
    let duck = s.effect(Duck(NodeId(4)));
    let bus = s.effect(Pass(NodeId(5)));
    s.track("key", key, &[key_fx], None);
    s.track("main", main, &[duck], Some(bus));
    s.topo.edges.push(AudioEdge {
        from: key_fx,
        to: duck,
        gain_db: 0.,
        is_sidechain: true,
    });
    s.master(bus, &[]);
    let (topo, mut exec) = s.build();
    let mut stems = BTreeMap::new();
    let master = exec
        .try_render_with_events(&topo.spine, RATE, 0, 1200, no_events, Some(&mut stems))
        .unwrap();
    assert_eq!(non_zero(&master.0), [(100, 10.5), (900, 10.5)]);
    assert_eq!(non_zero(&stems["main"].0), [(100, 10.5), (900, 10.5)]);
    assert_eq!(non_zero(&stems["key"].0), [(100, 1.), (900, 1.)]);
}

fn slice((l, r): &StereoBuffer, range: std::ops::Range<u64>) -> StereoBuffer {
    let range = range.start as usize..range.end as usize;
    (l[range.clone()].to_vec(), r[range].to_vec())
}

#[test]
fn sections_restore_compensation_delays_longer_than_a_block() {
    let clicks: Vec<u64> = (0..40).map(|i| i * 4_801 + 7).collect();
    let (topo, mut exec) = long_chains(&clicks).build();
    let schedule = {
        let mut schedule = GestureSchedule::new(&[], &topo.spine, RATE);
        schedule.add_part(NodeId(1), &PerformedPart::default());
        schedule
    };
    let end = 200_000;
    let mut full_stems = BTreeMap::new();
    let full = exec
        .try_render_with_events(
            &topo.spine,
            RATE,
            0,
            end as usize,
            no_events,
            Some(&mut full_stems),
        )
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = CheckpointStore::open(dir.path(), 1 << 30)
        .unwrap()
        .with_interval_frames(30_000);
    // Each range starts a few frames after a click that is still inside the
    // compensation delays and look-aheads when the checkpoint is taken.
    for (range, warm) in [
        (96_100..150_000, false),
        (96_100..150_000, true),
        (100_850..end, true),
    ] {
        let (_, mut exec) = long_chains(&clicks).build();
        let mut stems: BTreeMap<String, (Vec<f32>, Vec<f32>)> = BTreeMap::new();
        let render = exec
            .render_exact(
                &schedule,
                RATE,
                RangeRequest::new(range.clone()).stems(&mut stems),
                Some(&store),
            )
            .unwrap();
        assert_eq!(
            matches!(render.start, RangeStart::Checkpoint { .. }),
            warm,
            "{range:?}: {:?}",
            render.start
        );
        assert_eq!(render.master, slice(&full, range.clone()), "{range:?}");
        for name in ["ta", "tb", "tc"] {
            assert_eq!(
                stems[name],
                slice(&full_stems[name], range.clone()),
                "{range:?} {name}"
            );
        }
    }
}
