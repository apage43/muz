//! Control-thread bridge for the live worker. Meter frames stay in the
//! worker-owned region when possible. Other engines and silent sessions
//! can always carry a frame on their own private channel.
use super::{LostEvents, PcmRingCursors, RealtimeScheduling, SharedTelemetry, TelemetryRegion};
use muz_proto::ShmTelemetrySnapshot;
use muz_types::NodeId;
use muz_workspace::{TelemetryShmReader, telemetry_shm_path};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::Ordering::{Acquire, Relaxed, Release},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Heartbeat {
    generation: u64,
    sequence: u64,
    region: TelemetryRegion,
    inline: Option<Box<ShmTelemetrySnapshot>>,
    node_cpu: BTreeMap<NodeId, f32>,
    heard: u64,
    sounded: u64,
    last_output: u64,
    loaded_generation: u64,
    loaded_seq: u64,
    failed_load_seq: u64,
    cancelled_load_seq: u64,
    playing: bool,
    sink_demand: u8,
    auditioning: bool,
    replay_progress: u32,
    error: Option<String>,
    lost_events: BTreeMap<String, LostEvents>,
    output: String,
    callback_frames: u32,
    realtime: RealtimeScheduling,
    dsp_realtime: RealtimeScheduling,
    catching_up: bool,
    underruns: u64,
    queue_frames: u64,
    recent_cursor: u64,
    // Instant origins are process-local. Preserve the event ages instead.
    recent_ages: [Option<u64>; 3],
}

impl Heartbeat {
    // The local loader starts at one on every launch. Desk program IDs
    // continue across worker replacements and cancelled loads.
    pub(super) fn bind_program(&mut self, program: u64, audible: Option<u64>) {
        self.loaded_seq = program;
        self.loaded_generation = program;
        if let super::OutputSource::Live(_, mode) = super::OutputSource::decode(self.last_output) {
            self.last_output = audible.map_or(0, |id| super::OutputSource::Live(id, mode).tag());
        }
    }

    pub(super) fn capture(generation: u64, t: &SharedTelemetry, cursors: &PcmRingCursors) -> Self {
        let region = t.region.lock().unwrap().clone();
        let frame = t.read();
        let inline = (!matches!(region, TelemetryRegion::Publishing { .. })).then(|| {
            Box::new(ShmTelemetrySnapshot {
                generation,
                ..frame
            })
        });
        let recent = &t.live_underruns;
        let now = recent.stamp(Instant::now());
        Self {
            generation,
            sequence: frame.sequence,
            region,
            inline,
            node_cpu: t.read_node_cpu(),
            heard: t.heard.load(Relaxed),
            sounded: t.sounded.load(Relaxed),
            last_output: t.last_output.load(Relaxed),
            loaded_generation: t.loaded_generation(),
            loaded_seq: t.loaded_seq(),
            failed_load_seq: t.failed_load_seq.load(Acquire),
            cancelled_load_seq: t.cancelled_load_seq.load(Acquire),
            playing: t.active_playing.load(Relaxed),
            sink_demand: t.sink_demand.load(Acquire),
            auditioning: t.live_auditioning.load(Relaxed),
            replay_progress: t.noodle_replay_progress.load(Relaxed),
            error: t.take_error(),
            lost_events: t.lost_events(),
            output: t.output_label(),
            callback_frames: t.sink_callback_frames.load(Relaxed),
            realtime: t.realtime(),
            dsp_realtime: t.dsp_realtime(),
            catching_up: t.is_catching_up(),
            underruns: cursors.underrun_count(),
            queue_frames: cursors.available_to_read(),
            recent_cursor: recent.cursor.load(Relaxed),
            recent_ages: recent.times.each_ref().map(|slot| {
                let time = slot.load(Acquire);
                (time != 0).then(|| now.saturating_sub(time))
            }),
        }
    }
}

/// One trusted path selected locally. The worker can report a region for
/// display, but cannot direct the parent to open arbitrary files.
pub(super) struct Mirror {
    generation: u64,
    path: PathBuf,
    reader: Option<TelemetryShmReader>,
    underruns: u64,
    queue_frames: u64,
}

impl Mirror {
    pub(super) fn new(generation: u64) -> Self {
        Self {
            generation,
            path: telemetry_shm_path(None),
            reader: None,
            underruns: 0,
            queue_frames: 0,
        }
    }

    pub(super) fn reset(&mut self, generation: u64) {
        *self = Self::new(generation);
    }

    pub(super) fn underrun_count(&self) -> u64 {
        self.underruns
    }

    pub(super) fn output_queue_frames(&self) -> u64 {
        self.queue_frames
    }

    fn shared_frame(&mut self) -> Option<ShmTelemetrySnapshot> {
        if self.reader.is_none() {
            self.reader = TelemetryShmReader::open(&self.path).ok();
        }
        let reader = self.reader.as_ref()?;
        let frame = reader.try_read()?;
        if frame.generation != self.generation || !matches!(reader.writer_alive(), Ok(true)) {
            self.reader = None;
            return None;
        }
        Some(frame)
    }

    /// Called by one control reader, in wire order. A stale heartbeat cannot
    /// change any state, including the heard-source tag or pending errors.
    pub(super) fn apply(&mut self, beat: Heartbeat, t: &SharedTelemetry) -> bool {
        if self.generation == 0 || beat.generation != self.generation {
            return false;
        }
        let meter = match &beat.region {
            TelemetryRegion::Publishing { path } if path == &self.path => self.shared_frame(),
            _ => {
                self.reader = None;
                beat.inline.map(|f| *f)
            }
        };
        if let Some(mut frame) = meter.filter(|f| f.generation == self.generation) {
            // The shared file uses its own seqlock. Consumers in Desk expect
            // the producer's block count, including across a publisher handoff.
            frame.sequence = beat.sequence;
            t.snapshot.publish(|slot| *slot = frame);
        }
        self.underruns = beat.underruns;
        self.queue_frames = beat.queue_frames;
        t.publish_node_cpu(&beat.node_cpu);
        t.heard.store(beat.heard, Relaxed);
        t.sounded.store(beat.sounded, Relaxed);
        t.last_output.store(beat.last_output, Relaxed);
        t.active_playing.store(beat.playing, Relaxed);
        t.sink_demand.store(beat.sink_demand, Release);
        t.live_auditioning.store(beat.auditioning, Relaxed);
        t.noodle_replay_progress
            .store(beat.replay_progress, Relaxed);
        t.sink_callback_frames.store(beat.callback_frames, Relaxed);
        t.catching_up.store(beat.catching_up, Relaxed);
        let recent = &t.live_underruns;
        let now = recent.stamp(Instant::now());
        for (slot, age) in recent.times.iter().zip(beat.recent_ages) {
            let stamp = age
                .filter(|ns| Duration::from_nanos(*ns) <= Duration::from_secs(5))
                .map_or(0, |ns| now.saturating_sub(ns).max(1));
            slot.store(stamp, Release);
        }
        recent.cursor.store(beat.recent_cursor, Relaxed);
        *t.region.lock().unwrap() = beat.region;
        *t.output_label.lock().unwrap() = beat.output;
        t.set_realtime(beat.realtime);
        *t.dsp_realtime.lock().unwrap() = beat.dsp_realtime;
        *t.lost_events.lock().unwrap() = beat.lost_events;
        if let Some(error) = beat.error {
            t.report(error);
        }
        t.failed_load_seq.fetch_max(beat.failed_load_seq, Release);
        t.cancelled_load_seq
            .fetch_max(beat.cancelled_load_seq, Release);
        t.loaded_seq.store(beat.loaded_seq, Release);
        t.loaded_generation.store(beat.loaded_generation, Release);
        t.seq.store(beat.sequence, Release);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_workspace::TelemetryShmWriter;

    #[test]
    fn private_heartbeat_carries_output_evidence_and_rejects_old_workers() {
        let mut snap = ShmTelemetrySnapshot {
            sequence: 91,
            current_frame: 123,
            ..Default::default()
        };
        snap.strip_peak_r[63] = 0.625;
        let child = SharedTelemetry::new(snap, "test output".into());
        let desk = SharedTelemetry::new(Default::default(), String::new());
        let ring = PcmRingCursors::new(1024);
        ring.commit_read(128, 0);
        ring.commit_write(256);
        child.heard.store(8, Relaxed);
        child.sounded.store(12, Relaxed);
        child.last_output.store(77, Relaxed);
        child.note_lost_events(vec![("lead.synth".into(), 5)]);
        child.mark_loaded(13);
        child.mark_load_failed(14, "test failure".into());
        child.cancelled_load_seq.store(15, Release);
        child.publish_node_cpu(&BTreeMap::from([(NodeId(7), 15.5)]));
        child.set_realtime(RealtimeScheduling::Fifo { priority: 20 });
        child.note_dsp_realtime(RealtimeScheduling::Denied {
            errno: 1,
            rlimit: Some(5),
        });
        child.note_sink_callback(512);
        child.set_noodle_replay_progress(Some(0.25));
        child.live_auditioning.store(true, Relaxed);
        child.catching_up.store(true, Relaxed);
        for _ in 0..3 {
            child.live_underruns.record(Instant::now());
        }
        let beat = Heartbeat::capture(37, &child, &ring);
        let wire = serde_json::to_vec(&beat).unwrap();
        let copy = serde_json::from_slice(&wire).unwrap();
        let mut mirror = Mirror::new(37);
        assert!(mirror.apply(copy, &desk));
        assert_eq!(
            desk.read(),
            ShmTelemetrySnapshot {
                generation: 37,
                ..snap
            }
        );
        assert_eq!(desk.heard.load(Relaxed), 8);
        assert_eq!(desk.sounded.load(Relaxed), 12);
        assert_eq!(desk.last_output.load(Relaxed), 77);
        assert_eq!(desk.loaded_seq(), 13);
        assert_eq!(desk.failed_load_seq.load(Acquire), 14);
        assert_eq!(desk.cancelled_load_seq.load(Acquire), 15);
        assert_eq!(desk.loaded_generation(), 1);
        desk.cancelled_load_seq.store(19, Release);
        desk.failed_load_seq.store(18, Release);
        let mut idle = beat.clone();
        idle.error = None;
        assert!(mirror.apply(idle, &desk));
        assert_eq!(desk.cancelled_load_seq.load(Acquire), 19);
        assert_eq!(desk.failed_load_seq.load(Acquire), 18);
        assert!(desk.is_active() && desk.is_catching_up());
        assert_eq!(desk.read_node_cpu(), child.read_node_cpu());
        assert_eq!(desk.noodle_replay_progress(), Some(0.25));
        assert_eq!(desk.realtime(), child.realtime());
        assert_eq!(desk.dsp_realtime(), child.dsp_realtime());
        assert_eq!(desk.ring_target_frames(), child.ring_target_frames());
        assert_eq!(desk.output_label(), "test output");
        assert_eq!(desk.lost_events()["lead.synth"].count, 5);
        assert_eq!(desk.take_error().as_deref(), Some("test failure"));
        assert!(desk.live_underruns.has_recent(Instant::now(), None));
        assert!(
            !desk
                .live_underruns
                .has_recent(Instant::now() + Duration::from_secs(6), None)
        );
        assert_eq!(mirror.underrun_count(), 1);
        assert_eq!(mirror.output_queue_frames(), 256);
        mirror.reset(38);
        assert!(!mirror.apply(beat, &desk));
        assert!(desk.take_error().is_none());
        assert_eq!(mirror.output_queue_frames(), 0);
    }

    #[test]
    fn mirror_reads_only_its_generation_and_never_takes_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.shm");
        let mut writer = TelemetryShmWriter::create(&path).unwrap();
        let mut mirror = Mirror::new(31);
        mirror.path = path.clone();
        let child = SharedTelemetry::new(Default::default(), String::new());
        let desk = SharedTelemetry::new(Default::default(), String::new());
        let ring = PcmRingCursors::new(1024);
        *child.region.lock().unwrap() = TelemetryRegion::Publishing { path: path.clone() };
        let beat = Heartbeat::capture(31, &child, &ring);
        assert!(beat.inline.is_none());
        writer.publish(&ShmTelemetrySnapshot {
            generation: 31,
            current_frame: 7,
            ..Default::default()
        });
        let mut idle = beat.clone();
        idle.error = None;
        assert!(mirror.apply(idle, &desk));
        assert_eq!(desk.read().current_frame, 7);
        writer.publish(&ShmTelemetrySnapshot {
            generation: 32,
            current_frame: 11,
            ..Default::default()
        });
        assert!(mirror.apply(beat, &desk));
        assert_eq!(desk.read().current_frame, 7);
        *child.region.lock().unwrap() = TelemetryRegion::OwnedElsewhere {
            path: path.clone(),
            playing: false,
        };
        child.publish(
            ShmTelemetrySnapshot {
                sequence: 1,
                current_frame: 13,
                ..Default::default()
            },
            false,
        );
        assert!(mirror.apply(Heartbeat::capture(31, &child, &ring), &desk));
        assert_eq!(desk.read().current_frame, 13);
        assert_eq!(
            TelemetryShmReader::open(&path)
                .unwrap()
                .try_read()
                .unwrap()
                .current_frame,
            11
        );
        drop(writer);
        TelemetryShmWriter::create(&path).unwrap();
    }
}
