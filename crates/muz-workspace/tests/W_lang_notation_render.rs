#![allow(non_snake_case)]
//! Offline render of score notation: a fermata delays everything after it in
//! the rendered audio, and a drum `@flam` sounds its grace stroke before the
//! written hit. Renders a few seconds headless through the graph executor, the
//! same path as `mz render`.

use muz_graph::GraphExecutor;
use muz_kernels::instantiate_kernel;
use muz_perform::{TempoMap, allocate_voices, lower_part, lower_to_gestures};
use muz_score::{CompiledWorkspace, compile_source_str, resolve_device_paths};
use muz_types::NodeId;
use std::collections::BTreeMap;

const RATE: u32 = 48_000;

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("render.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// The left channel of the master for the first `seconds` of the piece.
fn render(ws: &CompiledWorkspace, seconds: f64) -> Vec<f32> {
    let topo = &ws.topology;
    let mut parts = BTreeMap::new();
    for (id, part) in &ws.parts {
        let tones = lower_part(&part.score, &topo.spine).expect("lowers");
        let voices = allocate_voices(&tones);
        parts.insert(id.clone(), (tones, voices));
    }
    let mut nodes = BTreeMap::new();
    for track in &topo.tracks {
        if let (Some(node), Some(part)) = (
            track.instrument_node,
            track.part_id.as_ref().and_then(|id| parts.get(id)),
        ) {
            nodes.insert(node, part);
        }
    }
    let mut kernels: BTreeMap<NodeId, Box<dyn muz_rt::AudioKernel>> = BTreeMap::new();
    for device in &topo.devices {
        let resolved = resolve_device_paths(device, &ws.source.root_dir);
        let mut kernel = instantiate_kernel(&resolved, RATE).expect("kernel");
        kernel.reset(RATE);
        kernels.insert(device.node_id, kernel);
    }
    let mut executor = GraphExecutor::new(topo, kernels).expect("graph");
    let tempo = TempoMap::new(&topo.spine);
    let frames = (seconds * f64::from(RATE)) as usize;
    let (left, _) = executor
        .try_render_with_events_and_nodes(
            &tempo,
            RATE,
            0,
            frames,
            |node, slice, out| {
                let (tones, voices) = nodes
                    .get(&node)
                    .map_or((&[][..], &[][..]), |p| (p.0.as_slice(), p.1.as_slice()));
                out.extend(lower_to_gestures(
                    tones,
                    voices,
                    &topo.automations,
                    Some(node),
                    &topo.spine,
                    RATE,
                    slice.start_frame,
                    slice.frames,
                ));
            },
            None,
            None,
        )
        .unwrap();
    left
}

/// The first time at or after `from` seconds where the signal rises above `level`.
fn first_sound(audio: &[f32], from: f64, level: f32) -> Option<f64> {
    let start = (from * f64::from(RATE)) as usize;
    audio[start..]
        .iter()
        .position(|s| s.abs() > level)
        .map(|i| (start + i) as f64 / f64::from(RATE))
}

#[test]
fn a_fermata_delays_the_next_note_in_the_rendered_audio() {
    let piece = |mark: &str| {
        format!(
            "piece r\nmeter 4/4\ntempo 120bpm\nform a:2\n\
             part p : Mono {{ score {{ | c4:q{mark}@staccato r:q r:h | e4:q@staccato r:q r:h | }} }}\n\
             track t = p -> synth.studio() -> master\n"
        )
    };
    let plain = render(&compile(&piece("")), 3.2);
    let held = render(&compile(&piece("@fermata")), 3.2);
    // Without the fermata, e4 is struck on beat 5 (2 s); with it the first
    // beat lasts twice as long, so e4 comes half a second later.
    let level = 0.01;
    let at_plain = first_sound(&plain, 1.5, level).expect("e4 sounds");
    let at_held = first_sound(&held, 1.5, level).expect("e4 sounds");
    assert!((at_plain - 2.0).abs() < 0.01, "{at_plain}");
    assert!((at_held - 2.5).abs() < 0.01, "{at_held}");
    assert!(
        held[(2.2 * f64::from(RATE)) as usize..(2.45 * f64::from(RATE)) as usize]
            .iter()
            .all(|s| s.abs() < level)
    );
}

#[test]
fn a_drum_flam_sounds_its_grace_before_the_written_hit() {
    let piece = |step: &str| {
        format!(
            "piece r\nmeter 4/4\ntempo 120bpm\nform a:1\n\
             part d : Drums {{ drums {{ | snare: . . {step} . | }} }}\n\
             track t = d -> synth.drums() -> master\n"
        )
    };
    let plain = render(&compile(&piece("x")), 1.2);
    let flam = render(&compile(&piece("x@flam")), 1.2);
    let level = 0.005;
    let hit = first_sound(&plain, 0.5, level).expect("hit sounds");
    let grace = first_sound(&flam, 0.5, level).expect("grace sounds");
    // The hit is on beat 3 (1 s); the grace 20 ms before it.
    assert!((hit - 1.0).abs() < 0.005, "{hit}");
    assert!((grace - 0.98).abs() < 0.005, "{grace}");
}
