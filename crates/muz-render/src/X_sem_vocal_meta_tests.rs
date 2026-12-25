//! A note's typed vocal fields (`control`, `prompt`, `seed`, `take`) reach the vocal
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

/// Words set on the notes of a pattern reach the backend as if a `lyrics` line had
/// written them: same text, phones and melismas.
#[test]
fn words_sung_by_a_pattern_match_a_lyrics_line() {
    let dir = tempfile::tempdir().unwrap();
    let head = "piece meta\nmeter 4/4\ntempo 120bpm\nform a:1\n\
                use \"std/vocals.mz\" as vox\n";
    let tail = "track t = v -> vocal.synth() -> master\n";
    let mode = "Vocal(voice = \"alto\", mode = Melody)";
    let sung = |src: String| -> Vec<(String, Vec<String>)> {
        let ws = compile(dir.path(), &src);
        let notes = requests(&ws, "v").remove(0).notes;
        notes.into_iter().map(|n| (n.lyric, n.phones)).collect()
    };
    let block = sung(format!(
        "{head}part v in a : {mode} {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  \
         lyrics \"wa- ter ~ ooh\"\n}}\n{tail}"
    ));
    let pattern = sung(format!(
        "{head}let mel = score {{ | c4:q d4:q e4:q f4:q | }}\n\
         part v : {mode} = vox.sing(mel, [\"wa-\", \"ter\", \"~\", \"ooh\"])\n{tail}"
    ));
    let spliced = sung(format!(
        "{head}let mel = vox.sing(score {{ | c4:q d4:q e4:q f4:q | }}, \
         [\"wa\", \"-ter\", \"~\", \"ooh\"])\n\
         part v in a : {mode} {{\n  score {{ | #{{mel}} | }}\n}}\n{tail}"
    ));
    let words: Vec<&str> = block.iter().map(|(w, _)| w.as_str()).collect();
    assert_eq!(words, ["wa-", "ter", "", "ooh"]);
    assert_eq!(pattern, block);
    assert_eq!(spliced, block);
}

/// A take numbered on a section or on its notes reaches every note the section sings.
#[test]
fn a_take_numbers_the_notes_of_one_chorus() {
    let dir = tempfile::tempdir().unwrap();
    let head = "piece meta\nmeter 4/4\ntempo 120bpm\nform a:1 a:1\n\
                use \"std/vocals.mz\" as vox\n\
                let mel = score { | c4:h d4:h | }\n\
                part v in a : Vocal(voice = \"alto\", mode = Melody) = mel\n";
    let tail = "track t = v -> vocal.synth() -> master\n";
    let takes = |second: &str| -> Vec<Option<u32>> {
        let ws = compile(dir.path(), &format!("{head}{second}{tail}"));
        let mut reqs = requests(&ws, "v");
        assert_eq!(reqs.len(), 1, "a take never splits the track");
        reqs.remove(0).notes.into_iter().map(|n| n.take).collect()
    };
    let kind = "Vocal(voice = \"alto\", mode = Melody)";
    let numbered = [None, None, Some(2), Some(2)];
    let on_section =
        format!("part v in a#2 : {kind} {{\n  score {{ #{{mel}} }}\n  with {{ take: 2 }}\n}}\n");
    assert_eq!(takes(&on_section), numbered);
    let on_notes = format!("part v in a#2 : {kind} = vox.vocal_take(mel, 2)\n");
    assert_eq!(takes(&on_notes), numbered);
}

#[test]
fn files_a_voice_depends_on_reach_the_request() {
    let dir = tempfile::tempdir().unwrap();
    let src = |depends: &str| {
        format!(
            "piece meta\nmeter 4/4\ntempo 120bpm\nform a:1\n\
             part v in a : Vocal(voice = \"alto\", mode = Melody) {{\n\
             score {{ | c4:h d4:h | }}\n  with {{ depends: {depends} }}\n}}\n\
             track t = v -> vocal.synth() -> master\n"
        )
    };
    let ws = compile(dir.path(), &src("[\"singer/alto.yaml\"]"));
    let expected = dir.path().join("singer/alto.yaml");
    assert_eq!(
        requests(&ws, "v")[0].depends,
        [expected.to_string_lossy().into_owned()]
    );
    // The built-in voice seeds its noise with the digest: it must not hear where the piece is.
    let elsewhere = tempfile::tempdir().unwrap();
    let moved = compile(elsewhere.path(), &src("[\"singer/alto.yaml\"]"));
    assert_eq!(
        requests(&moved, "v")[0].request_digest,
        requests(&ws, "v")[0].request_digest
    );
    let path = dir.path().join("meta.mz");
    std::fs::write(&path, src("\"singer/alto.yaml\"")).unwrap();
    let errors = compile_target(&path).unwrap_err();
    assert!(
        errors
            .iter()
            .any(|d| d.code == "E0356" && d.message.contains("a list of file paths")),
        "{errors:?}"
    );
}
