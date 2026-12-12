//! Meter frames may be superseded. Only readers wait for each other.
use rune::Waker;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::Duration;

/// Single producer, any number of UI readers. At most one reader holds a
/// slot, even when a client stops mid-copy. The producer always has a free
/// slot. A stale reader can see a more recent complete frame, never a torn one.
pub(super) struct Latest<T> {
    readers: Mutex<()>,
    current: AtomicUsize,
    slots: [Mutex<T>; 3],
}

impl<T: Clone> Latest<T> {
    pub(super) fn new(initial: T) -> Self {
        Self {
            readers: Mutex::new(()),
            current: AtomicUsize::new(0),
            slots: std::array::from_fn(|_| Mutex::new(initial.clone())),
        }
    }

    pub(super) fn read(&self) -> T {
        let _reader = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        let index = self.current.load(Ordering::Acquire);
        self.slots[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn publish(&self, write: impl FnOnce(&mut T)) {
        let current = self.current.load(Ordering::Relaxed);
        // New readers can only lock the published slot. At most one
        // reader from a previous publication can still occupy either spare.
        for index in [(current + 1) % 3, (current + 2) % 3] {
            let mut slot = match self.slots[index].try_lock() {
                Ok(slot) => slot,
                Err(TryLockError::Poisoned(error)) => error.into_inner(),
                Err(TryLockError::WouldBlock) => continue,
            };
            write(&mut slot);
            self.current.store(index, Ordering::Release);
            return;
        }
    }
}

/// The window system may wait on the UI thread. Coalesce redraw requests
/// off the producer, and let the relay exit when the producer goes away.
pub(super) fn redraw_relay(wake: Waker) -> std::io::Result<Waker> {
    let pending = Arc::new(AtomicBool::new(false));
    let weak = Arc::downgrade(&pending);
    std::thread::Builder::new()
        .name("mz-desk-redraw".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(8));
                let Some(flag) = weak.upgrade() else { break };
                if flag.swap(false, Ordering::Acquire) {
                    wake();
                }
            }
        })?;
    Ok(Arc::new(move || pending.store(true, Ordering::Release)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{OutputFrame, SharedTelemetry};
    use muz_proto::ShmTelemetrySnapshot;
    use muz_types::NodeId;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::mpsc;

    // Count only this thread. Other unit tests run concurrently.
    thread_local! {
        static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
    }
    struct Counter;
    fn count() {
        COUNT.with(|n| n.set(n.get().map(|v| v + 1)));
    }

    // SAFETY: All requests and layouts are forwarded unchanged to System.
    unsafe impl GlobalAlloc for Counter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            count();
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            count();
            unsafe { System.realloc(ptr, layout, size) }
        }
    }
    #[global_allocator]
    static ALLOCATOR: Counter = Counter;

    #[test]
    fn stalled_meter_readers_cannot_delay_or_tear_publication() {
        let telemetry = Arc::new(SharedTelemetry::new(Default::default(), String::new()));
        let held = telemetry.snapshot.slots[0].lock().unwrap();
        let nodes = telemetry.node_cpu_pct.slots[0].lock().unwrap();
        let (tx, rx) = mpsc::channel();
        let producer = Arc::clone(&telemetry);
        let handle = std::thread::spawn(move || {
            for sequence in 1..=20_000 {
                producer.publish(
                    ShmTelemetrySnapshot {
                        sequence,
                        current_frame: sequence * 256,
                        strip_peak_l: [sequence as f32; 64],
                        ..Default::default()
                    },
                    false,
                );
                producer.publish_node_cpu(&BTreeMap::from([(NodeId(7), sequence as f32)]));
            }
            tx.send(()).unwrap();
        });
        let done = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(held.sequence, 0);
        assert!(nodes.is_empty());
        drop((held, nodes));
        handle.join().unwrap();
        done.unwrap();
        let last = telemetry.read();
        assert_eq!(last.sequence, 20_000);
        assert_eq!(last.current_frame, last.sequence * 256);
        assert_eq!(last.strip_peak_l, [20_000.; 64]);
        assert_eq!(telemetry.read_node_cpu()[&NodeId(7)], 20_000.);
    }

    #[test]
    fn a_blocked_redraw_coalesces_to_one_more_wake() {
        let (tx, rx) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let wake = redraw_relay(Arc::new(move || {
            tx.send(()).unwrap();
            wait.lock().unwrap().recv().unwrap();
        }))
        .unwrap();
        wake();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..10_000 {
            wake();
        }
        go.send(()).unwrap();
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(wake);
        go.send(()).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn output_and_meter_updates_do_not_touch_the_heap() {
        let telemetry = SharedTelemetry::new(Default::default(), String::new());
        let nodes = BTreeMap::from([(NodeId(4), 8.)]);
        for _ in 0..3 {
            telemetry.publish_node_cpu(&nodes);
        }
        let (mut tx, mut rx) = rtrb::RingBuffer::new(128);
        let mut out = [1.; 512];
        let cursors = muz_rt::PcmRingCursors::new(128);
        telemetry
            .sink_demand
            .store(super::super::SINK_LIVE, Ordering::Release);
        COUNT.with(|n| n.set(Some(0)));
        for sequence in 1..=256 {
            for _ in 0..128 {
                assert!(
                    tx.push(OutputFrame {
                        samples: [0.25, -0.25],
                        source: 1
                    })
                    .is_ok()
                );
            }
            cursors.commit_write(128);
            telemetry.sink_period::<true>(&mut rx, &cursors, &mut out, 2);
            telemetry.publish(
                ShmTelemetrySnapshot {
                    sequence,
                    ..Default::default()
                },
                false,
            );
            telemetry.publish_node_cpu(&nodes);
        }
        assert_eq!(COUNT.with(|n| n.take()), Some(0));
        assert_eq!(cursors.shortages(), Some((256, 256 * 128)));
        assert_eq!(out[..2], [0.25, -0.25]);
        assert!(out[256..].iter().all(|v| *v == 0.));
    }
}
