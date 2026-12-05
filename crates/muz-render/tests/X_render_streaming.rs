//! Streamed captures: a render that hands its stems to a sink holds no
//! whole-song stem, so its peak memory does not grow with the number of
//! tracks times the length of the piece. Memory is measured with a counting
//! global allocator; this binary holds this one test so nothing else
//! allocates while it measures.

#![allow(non_snake_case)]

use muz_render::{
    Capture, CaptureSink, PrepareOptions, PreparedRender, RenderRequest, Selection,
    ensure_renderable_topology,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(bytes: usize) {
    let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            grew(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { System.realloc(ptr, layout, new_size) };
        if !new.is_null() {
            // Old and new blocks may both be live while the data is copied.
            grew(new_size);
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        new
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Counts the frames each capture received and keeps none of them.
#[derive(Default)]
struct Counter(BTreeMap<Capture, u64>);

impl CaptureSink for Counter {
    fn restart(&mut self) -> std::io::Result<()> {
        self.0.clear();
        Ok(())
    }
    fn append(&mut self, capture: &Capture, left: &[f32], _right: &[f32]) -> std::io::Result<()> {
        *self.0.entry(capture.clone()).or_default() += left.len() as u64;
        Ok(())
    }
}

const BARS: usize = 24;
/// 24 bars of 4/4 at 120 bpm, no tail.
const FRAMES: u64 = 48 * 48_000;
const STEM_BYTES: usize = FRAMES as usize * 2 * std::mem::size_of::<f32>();

/// `tracks` tracks of a sustained studio-synth note per bar, each straight
/// to master, for 48 seconds.
fn piece(dir: &std::path::Path, tracks: usize) -> muz_score::CompiledWorkspace {
    let mut src = format!("piece many\nmeter 4/4\ntempo 120bpm\nform a:{BARS}\ntail 0s\n");
    let bar = "| c4:w | ".repeat(BARS);
    for i in 0..tracks {
        src.push_str(&format!("part p{i} in a : Poly = score {{ {bar}}}\n"));
    }
    for i in 0..tracks {
        src.push_str(&format!(
            "track t{i} = p{i} -> synth.studio() -> master @ -24dB\n"
        ));
    }
    let path = dir.join(format!("many{tracks}.mz"));
    std::fs::write(&path, src).unwrap();
    muz_score::compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// Peak bytes allocated above the starting point while rendering every
/// stem of `ws`, streamed to a counting sink or collected in memory.
fn peak_while_rendering(ws: &muz_score::CompiledWorkspace, streamed: bool) -> usize {
    let mut prepared = PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let request = RenderRequest::full().stems(Selection::All);
    let base = CURRENT.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    if streamed {
        let mut sink = Counter::default();
        let output = prepared
            .render_streamed(&request, &mut sink, &|_| true)
            .unwrap_or_else(|e| panic!("{e}"));
        let peak = PEAK.load(Ordering::Relaxed) - base;
        assert_eq!(output.master.0.len() as u64, FRAMES);
        assert!(output.stems.is_empty());
        assert_eq!(sink.0.len(), ws.topology.tracks.len());
        assert!(
            sink.0.values().all(|&frames| frames == FRAMES),
            "{:?}",
            sink.0
        );
        peak
    } else {
        let output = prepared.render(&request).unwrap_or_else(|e| panic!("{e}"));
        let peak = PEAK.load(Ordering::Relaxed) - base;
        assert_eq!(output.stems.len(), ws.topology.tracks.len());
        peak
    }
}

#[test]
fn X_render_streamed_stems_do_not_scale_memory_with_tracks_times_length() {
    let dir = tempfile::tempdir().unwrap();
    let few = piece(dir.path(), 2);
    let many = piece(dir.path(), 16);

    let streamed_few = peak_while_rendering(&few, true);
    let streamed_many = peak_while_rendering(&many, true);
    let collected_many = peak_while_rendering(&many, false);
    eprintln!(
        "peak bytes: streamed 2 tracks {streamed_few}, streamed 16 tracks {streamed_many}, \
         collected 16 tracks {collected_many}; one whole-song stem is {STEM_BYTES}"
    );

    // Collecting holds every stem whole: the measurement sees it.
    assert!(collected_many > 16 * STEM_BYTES, "{collected_many}");
    // Streaming holds the master whole and no stem: fourteen more tracks
    // cost less than one whole-song stem, and the whole render less than an
    // eighth of what the stems need.
    assert!(
        streamed_many.saturating_sub(streamed_few) < STEM_BYTES,
        "14 more tracks cost {} bytes",
        streamed_many - streamed_few
    );
    assert!(streamed_many < 16 * STEM_BYTES / 8, "{streamed_many}");
}
