//! A note's typed vocal fields (`control`, `prompt`, `seed`) reach the vocal
//! backend request; tags and articulation names never do.

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use std::path::Path;

fn compile(dir: &Path, src: &str) -> CompiledWorkspace {
    let path = dir.join("meta.mz");
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn requests(ws: &CompiledWorkspace, part: &str) -> Vec<muz_proto::VocalSynthRequest> {
    let topo = ensure_renderable_topology(ws);
    let performed = muz_perform::lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &topo.spine,
    )
    .unwrap();
    crate::vocals::build_vocal_synth_requests(
        ws,
        part,
        None,
        &performed.tones,
        DEFAULT_SAMPLE_RATE,
        48_000,
    )
    .unwrap()
}

#[test]
fn typed_note_fields_reach_the_vocal_request() {
    let dir = tempfile::tempdir().unwrap();
    let src = "piece meta\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               let mel = score { | c4:h d4:h | }\n\
               part v : Vocal(voice = \"alto\", mode = Melody) = mel.map_notes(fn(n) => \
               { control: \"melody\", prompt: \"voices/a.wav\", seed: 9001, style: \"breathy\", lyric: \"la\" })\n\
               track t = v -> vocal.synth() -> master\n";
    let ws = compile(dir.path(), src);
    let reqs = requests(&ws, "v");
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].control_mode.as_deref(), Some("melody"));
    assert_eq!(reqs[0].seed, Some(9001));
    assert!(
        reqs[0]
            .prompt_wav
            .as_deref()
            .is_some_and(|p| p.ends_with("voices/a.wav")),
        "{:?}",
        reqs[0].prompt_wav
    );
}

#[test]
fn tags_and_articulations_are_not_vocal_controls() {
    // Before, an articulation named `melody` or ending in `.wav`, and a
    // `seed:` tag, were read as vocal controls.
    let dir = tempfile::tempdir().unwrap();
    let src = "piece meta\nmeter 4/4\ntempo 120bpm\nform a:1\n\
               let mel = score { | c4:h d4:h | }\n\
               part v : Vocal(voice = \"alto\", mode = Melody) = mel.map_notes(fn(n) => \
               { articulation: \"melody\", tags: [\"seed:7\", \"voices/b.wav\"] })\n\
               track t = v -> vocal.synth(seed = 42) -> master\n";
    let ws = compile(dir.path(), src);
    let reqs = requests(&ws, "v");
    assert_ne!(reqs[0].seed, Some(7));
    assert_ne!(reqs[0].control_mode.as_deref(), Some("melody"));
    assert!(
        !reqs[0]
            .prompt_wav
            .as_deref()
            .is_some_and(|p| p.ends_with(".wav") && p.contains("voices/b")),
        "{:?}",
        reqs[0].prompt_wav
    );
}
