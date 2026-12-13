//! `CompileSession`: a long-lived compiler whose results after any sequence of edits equal
//! a cold compile, and which recomputes only what an edit touched.

#![allow(non_snake_case)]

use muz_score::{CompileSession, CompiledWorkspace, compile_source_str, compile_target};
use muz_types::Diagnostic;
use std::path::{Path, PathBuf};

type Outcome = Result<CompiledWorkspace, Vec<Diagnostic>>;

/// Everything a compile produced, as text. Two compiles are equal when this is.
fn shown(r: &Outcome) -> String {
    format!("{r:?}")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

const PIECE: &str = r#"piece session_probe

meter 4/4
tempo 120bpm
key C major
form intro:2 verse:4

harmony verse = | C | Am | F | G |

let curve_pts = [[-1, -0.8], [0, 0], [1, 0.8]]
let base_cut: Freq = 1.4kHz
fn up_oct(p) = p.transpose(12st)
fn riff(n) = score { | c4:q e4:q g4:q c5:q | }

patch lead_tone(cutoff: Freq = 1.2kHz) : Instrument {
  node o = osc.saw(note.freq)
  node f = filter.svf_lp(o, cutoff, q = 0.7)
  node s = shape(f, curve_pts)
  out stereo(s * env.adsr(5ms, 80ms, 60%, 120ms) * note.vel)
}

patch pad_tone() : Instrument {
  node o = osc.triangle(note.freq)
  out stereo(o * env.adsr(50ms, 200ms, 70%, 300ms) * note.vel)
}

part lead in verse : Poly {
  score { | c4:q d4:q e4:q f4:q | g4:h e4:h | c4:q d4:q e4:q f4:q | g4:w | }
}

part pad : Poly = up_oct(riff(1))

track lead_t = lead -> lead_tone(cutoff = base_cut) -> master @ -3dB
track pad_t = pad -> pad_tone() -> master @ -6dB

automate lead_t.lead_tone.cutoff in verse [bars 1..4]: 800Hz -> 2kHz linear

check lead_t: range(C3..C6)
check len(notes(lead)) > 3
"#;

#[test]
fn W_query_session_first_compile_equals_cold_and_reports_everything() {
    let mut s = CompileSession::new();
    let warm = s.compile_source_str("probe.mz", PIECE);
    assert!(warm.is_ok(), "{warm:?}");
    assert_eq!(shown(&warm), shown(&compile_source_str("probe.mz", PIECE)));
    let r = s.last_report();
    assert_eq!(r.reparsed_files, vec!["probe.mz".to_owned()]);
    assert!(!r.analysis_recomputed.is_empty());
    let mut patches: Vec<_> = r
        .patches_recomputed
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    patches.sort();
    assert_eq!(patches, vec!["lead_tone", "pad_tone"]);
}

#[test]
fn W_query_session_whitespace_and_comment_edits_recompute_nothing() {
    let mut s = CompileSession::new();
    s.compile_source_str("probe.mz", PIECE).unwrap();
    for edited in [
        format!("\n\n{PIECE}"),
        format!("// a header comment\n{PIECE}"),
        PIECE.replacen("patch pad_tone", "/* the pad */\n\n   patch pad_tone", 1),
    ] {
        let warm = s.compile_source_str("probe.mz", &edited);
        assert_eq!(
            shown(&warm),
            shown(&compile_source_str("probe.mz", &edited))
        );
        let r = s.last_report();
        assert_eq!(r.reparsed_files, vec!["probe.mz".to_owned()]);
        assert!(r.analysis_recomputed.is_empty(), "{r:?}");
        assert!(r.patches_recomputed.is_empty(), "{r:?}");
    }
}

/// A compiled patch maps each instruction to its source span (for engine rejections),
/// so whitespace inside a patch body lowers that patch again; nothing else is redone.
#[test]
fn W_query_session_whitespace_inside_a_patch_relowers_only_that_patch() {
    let mut s = CompileSession::new();
    s.compile_source_str("probe.mz", PIECE).unwrap();
    let edited = PIECE.replacen(
        "node o = osc.saw(note.freq)",
        "node o   =   osc.saw( note.freq )",
        1,
    );
    let warm = s.compile_source_str("probe.mz", &edited);
    assert_eq!(
        shown(&warm),
        shown(&compile_source_str("probe.mz", &edited))
    );
    let r = s.last_report();
    let analysed: Vec<_> = r
        .analysis_recomputed
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(analysed, vec!["lead_tone"], "{r:?}");
    let lowered: Vec<_> = r
        .patches_recomputed
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(lowered, vec!["lead_tone"], "{r:?}");
    assert!(r.part_bodies_recomputed.is_empty(), "{r:?}");
}

#[test]
fn W_query_session_unchanged_sources_reparse_nothing() {
    let mut s = CompileSession::new();
    s.compile_source_str("probe.mz", PIECE).unwrap();
    let warm = s.compile_source_str("probe.mz", PIECE);
    assert_eq!(shown(&warm), shown(&compile_source_str("probe.mz", PIECE)));
    assert!(s.last_report().is_empty(), "{:?}", s.last_report());
}

#[test]
fn W_query_session_an_edit_recomputes_only_what_reads_it() {
    let mut s = CompileSession::new();
    s.compile_source_str("probe.mz", PIECE).unwrap();

    // A note inside one part: only that part's analysis; no patch.
    let edited = PIECE.replacen("g4:h e4:h", "g4:h d4:h", 1);
    let warm = s.compile_source_str("probe.mz", &edited);
    assert_eq!(
        shown(&warm),
        shown(&compile_source_str("probe.mz", &edited))
    );
    let r = s.last_report();
    let names: Vec<_> = r
        .analysis_recomputed
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(names, vec!["lead@verse"]);
    assert!(r.patches_recomputed.is_empty());

    // The table one patch reads: that patch is lowered again, the other is not.
    let edited2 = edited.replacen("[1, 0.8]]", "[1, 0.9]]", 1);
    let warm = s.compile_source_str("probe.mz", &edited2);
    assert_eq!(
        shown(&warm),
        shown(&compile_source_str("probe.mz", &edited2))
    );
    let r = s.last_report();
    let patches: Vec<_> = r
        .patches_recomputed
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(patches, vec!["lead_tone"]);
}

#[test]
fn W_query_session_errors_and_their_fix_match_cold() {
    let mut s = CompileSession::new();
    s.compile_source_str("probe.mz", PIECE).unwrap();
    for src in [
        PIECE.replacen(
            "let base_cut: Freq = 1.4kHz",
            "let base_cut: Freq = 1.4s",
            1,
        ),
        PIECE.replacen(
            "node o = osc.saw(note.freq)",
            "let o = osc.saw(note.freq)",
            1,
        ),
        format!(
            "\n\n{}",
            PIECE.replacen(
                "node o = osc.saw(note.freq)",
                "let o = osc.saw(note.freq)",
                1
            )
        ),
        PIECE.replacen("track pad_t = pad", "track pad_t = nosuch", 1),
        PIECE.to_owned(),
    ] {
        let warm = s.compile_source_str("probe.mz", &src);
        assert_eq!(
            shown(&warm),
            shown(&compile_source_str("probe.mz", &src)),
            "{src}"
        );
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

#[test]
fn W_query_session_multi_file_project_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("etude");
    copy_dir(&repo_root().join("examples/polyrhythm_etude"), &proj);
    let mut s = CompileSession::new();
    let first = s.compile_target(&proj);
    assert!(first.is_ok(), "{first:?}");
    assert_eq!(shown(&first), shown(&compile_target(&proj)));
    let loaded = s.last_report().reparsed_files.len();
    assert!(loaded >= 4);

    // Shift every line of one file: nothing recomputed, result equals cold.
    let bass = proj.join("bass.mz");
    let text = std::fs::read_to_string(&bass).unwrap();
    std::fs::write(&bass, format!("// moved down\n\n{text}")).unwrap();
    let warm = s.compile_target(&proj);
    assert_eq!(shown(&warm), shown(&compile_target(&proj)));
    let r = s.last_report();
    assert_eq!(r.reparsed_files.len(), 1, "{r:?}");
    assert!(r.reparsed_files[0].ends_with("bass.mz"));
    assert!(
        r.analysis_recomputed.is_empty() && r.patches_recomputed.is_empty(),
        "{r:?}"
    );

    // A file that leaves the project leaves the memo.
    std::fs::remove_file(proj.join("lead.mz")).unwrap();
    let warm = s.compile_target(&proj);
    assert_eq!(shown(&warm), shown(&compile_target(&proj)));
    let r = s.last_report();
    // With it go the library modules only it imported.
    assert!(
        r.dropped_files.iter().any(|f| f.ends_with("lead.mz")),
        "{r:?}"
    );
    for f in &r.dropped_files {
        assert!(s.query_db().source(f).is_none());
    }
    assert!(s.query_db().files().all(|f| !f.ends_with("lead.mz")));
}

#[test]
fn W_query_session_shipped_single_file_example_with_edits() {
    let src = std::fs::read_to_string(repo_root().join("examples/midnight_arpeggio.mz")).unwrap();
    let file = repo_root().join("examples/midnight_arpeggio.mz");
    let file = file.to_string_lossy();
    let mut s = CompileSession::new();
    for edited in [
        src.clone(),
        format!("\n{src}"),
        src.replacen("126bpm", "128bpm", 1),
        src.replacen("cutoff: Freq = 640Hz", "cutoff: Freq = 700Hz", 1),
        src.clone(),
    ] {
        let warm = s.compile_source_str(&file, &edited);
        assert!(warm.is_ok(), "{warm:?}");
        assert_eq!(shown(&warm), shown(&compile_source_str(&file, &edited)));
    }
}

#[test]
fn W_query_session_compiles_unsaved_source_sets() {
    // Editor buffers: files exist on disk (imports resolve by path) but their text in
    // the session differs from what is saved.
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("etude");
    copy_dir(&repo_root().join("examples/polyrhythm_etude"), &proj);
    std::fs::remove_file(proj.join("lead.mz")).unwrap();
    // The full load set, std modules included, as a disk compile finds it.
    let on_disk = compile_target(&proj).expect("the etude compiles");
    let set = |bass_edit: &str| {
        let mut source = (*on_disk.source).clone();
        for (path, text) in &mut source.files {
            if path.ends_with("bass.mz") {
                *text = format!("{bass_edit}{text}").into();
            }
        }
        source
    };
    let mut s = CompileSession::new();
    for edit in ["", "\n// unsaved\n", "let unsaved_gain = -2dB\n", ""] {
        let input = set(edit);
        let warm = s.compile_snapshot(&input);
        let cold = CompileSession::new().compile_snapshot(&input);
        assert_eq!(shown(&warm), shown(&cold), "{edit:?}");
        assert!(warm.is_ok(), "{edit:?}: {warm:?}");
    }
}

#[test]
fn W_query_session_can_move_to_another_thread() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<CompileSession>();
}

/// A small deterministic generator (xorshift64*), so the property test needs no crate.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Literal edits the generator applies to `PIECE`; each pair is (from, to). Some keep the
/// piece valid, some break it, and applying a pair twice is a no-op.
const EDITS: &[(&str, &str)] = &[
    ("tempo 120bpm", "tempo 132bpm"),
    ("tempo 132bpm", "tempo 120bpm"),
    ("form intro:2 verse:4", "form intro:2 verse:4 verse:4"),
    ("form intro:2 verse:4 verse:4", "form intro:2 verse:4"),
    ("| C | Am | F | G |", "| C | Em | F | G |"),
    ("| C | Em | F | G |", "| C | Am | F | G |"),
    ("[1, 0.8]]", "[1, 0.9]]"),
    ("[1, 0.9]]", "[1, 0.8]]"),
    ("1.4kHz", "1.6kHz"),
    ("1.6kHz", "1.4kHz"),
    ("1.6kHz", "1.6s"),
    ("1.6s", "1.4kHz"),
    ("cutoff: Freq = 1.2kHz", "cutoff: Freq = 900Hz"),
    ("cutoff: Freq = 900Hz", "cutoff: Freq = 1.2kHz"),
    ("node o = osc.saw", "let o = osc.saw"),
    ("let o = osc.saw", "node o = osc.saw"),
    ("g4:h e4:h", "g4:h d4:h"),
    ("g4:h d4:h", "g4:h e4:h"),
    ("g4:w", "g4:h g4:h"),
    ("g4:h g4:h", "g4:w"),
    ("p.transpose(12st)", "p.transpose(7st)"),
    ("p.transpose(7st)", "p.transpose(12st)"),
    ("@ -6dB", "@ -9dB"),
    ("@ -9dB", "@ -6dB"),
    ("800Hz -> 2kHz", "800Hz -> 3kHz"),
    ("800Hz -> 3kHz", "800Hz -> 2kHz"),
    ("> 3\n", "> 30\n"),
    ("> 30\n", "> 3\n"),
    ("range(C3..C6)", "range(C3..C4)"),
    ("range(C3..C4)", "range(C3..C6)"),
    ("track pad_t = pad", "track pad_t = paad"),
    ("track pad_t = paad", "track pad_t = pad"),
    ("part pad : Poly", "part pad2 : Poly"),
    ("part pad2 : Poly", "part pad : Poly"),
];

/// Places where whitespace or a comment may be inserted without changing meaning.
const ANCHORS: &[&str] = &[
    "meter",
    "let curve_pts",
    "fn riff",
    "patch lead_tone",
    "patch pad_tone",
    "part lead",
    "track lead_t",
    "automate",
    "check len",
];
const TRIVIA: &[&str] = &["\n", "\n\n", "// note\n", "/* c */ ", "  "];

#[test]
fn W_query_property_session_after_random_edits_equals_cold_compile() {
    for seed in 1..=6u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut src = PIECE.to_owned();
        let mut s = CompileSession::new();
        for step in 0..25 {
            if rng.below(3) == 0 {
                let anchor = ANCHORS[rng.below(ANCHORS.len())];
                let trivia = TRIVIA[rng.below(TRIVIA.len())];
                src = src.replacen(anchor, &format!("{trivia}{anchor}"), 1);
            } else {
                let (from, to) = EDITS[rng.below(EDITS.len())];
                src = src.replacen(from, to, 1);
            }
            let warm = s.compile_source_str("probe.mz", &src);
            let cold = compile_source_str("probe.mz", &src);
            assert_eq!(
                shown(&warm),
                shown(&cold),
                "seed {seed} step {step}:\n{src}"
            );
        }
    }
}

#[test]
fn a_preview_keeps_unmodified_buffers_and_the_original_route_assumptions() {
    use std::sync::Arc;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let entry = root.join("lead.mz");
    let spine = root.join("spine.mz");
    let sibling = root.join("bus.mz");
    std::fs::write(
        &spine,
        "piece layer_probe\nmeter 4/4\ntempo 120bpm\nform a:1\n",
    )
    .unwrap();
    std::fs::write(&entry,"part p in a : Poly { score { | c4:w | } }\ntrack keys = p -> synth.studio() -> mix_group @ -2dB\n").unwrap();
    std::fs::write(&sibling, "bus mix_group = [comp()] -> master\n").unwrap();
    let mut session = CompileSession::new();
    let original = session.compile_target(&entry).unwrap();
    let mut candidate = original.clone();
    assert!(Arc::ptr_eq(&candidate.source, &original.source));
    candidate.set_source(
        entry.clone(),
        candidate.source.files[&entry].replace("-2dB", "-4dB"),
    );
    std::fs::remove_file(&sibling).unwrap();
    let preview = session
        .compile_preview(&candidate.source, &original)
        .unwrap();
    assert!(Arc::ptr_eq(&original.parts["p"], &preview.parts["p"]));
    assert!(!Arc::ptr_eq(&original.topology, &preview.topology));
    candidate.set_source(
        entry.clone(),
        original.source.files[&entry].replace("c4:w", "e4:w"),
    );
    let changed = session
        .compile_preview(&candidate.source, &original)
        .unwrap();
    assert!(Arc::ptr_eq(&original.topology, &changed.topology));
    assert!(!Arc::ptr_eq(&original.parts["p"], &changed.parts["p"]));
    assert!(Arc::ptr_eq(
        &preview.source.files[&spine],
        &original.source.files[&spine]
    ));
    assert!(!Arc::ptr_eq(
        &preview.source.files[&entry],
        &original.source.files[&entry]
    ));
    assert_eq!(preview.source.membership, original.source.membership);
    assert!(
        preview
            .source
            .membership
            .assumed_buses
            .contains("mix_group")
    );
    assert_eq!(original.topology.tracks[0].send_gain_db, -2.);
    assert_eq!(preview.topology.tracks[0].send_gain_db, -4.);
    assert!(session.compile_target(&entry).is_err());
}

#[test]
fn a_transitive_signal_helper_edit_refreshes_patch_instances_and_definition_spans() {
    let src = "piece probe\nform a:1\nfn twice(x) = x * 2.0\nfn overtone(x) = twice(x)\npatch bright() : Instrument {\n  node tone = osc.sine(overtone(note.freq))\n  out stereo(tone)\n}\npart lead in a { score { | c4:w | } }\ntrack instrument = lead -> bright() -> master\n";
    let mut session = CompileSession::new();
    let original = session.compile_source_str("probe.mz", src).unwrap();
    let base = &original.patches["bright"].program;
    for input in [
        src.replace("2.0", "3.0"),
        src.replace("twice(x) =", "twice(x)  ="),
        src.replace("patch bright", "\npatch bright"),
    ] {
        let warm = session.compile_source_str("probe.mz", &input).unwrap();
        let cold = compile_source_str("probe.mz", &input).unwrap();
        assert_eq!(format!("{warm:?}"), format!("{cold:?}"));
        let patch = &warm.patches["bright"];
        let (&idx, definition) = patch
            .helper_spans
            .iter()
            .find(|(i, _)| matches!(patch.program.ops[**i as usize], muz_types::PatchOp::Mul(..)))
            .unwrap();
        let call = patch.op_span(idx).unwrap();
        assert_eq!(
            &input[call.start as usize..call.end as usize],
            "overtone(note.freq)"
        );
        assert_eq!(
            &input[definition.start as usize..definition.end as usize],
            if input.contains("3.0") {
                "x * 3.0"
            } else {
                "x * 2.0"
            }
        );
        assert_eq!(base == &patch.program, !input.contains("3.0"));
        let device = warm
            .topology
            .devices
            .iter()
            .find_map(|d| d.patch.as_ref())
            .unwrap();
        assert_eq!(device, &patch.program);
    }
}

#[test]
fn W_query_session_pattern_callers_keep_the_definition_and_rebase_after_edits() {
    let mut session = CompileSession::new();
    for text in [
        PIECE.to_owned(),
        format!(
            "// header\n{}",
            PIECE.replace("up_oct(riff", "up_oct(  riff")
        ),
    ] {
        let warm = session.compile_source_str("probe.mz", &text).unwrap();
        let perf = &warm.parts.get("pad").unwrap().performance;
        assert_eq!(perf.tone_calls.len(), 4);
        for calls in perf.tone_calls.values() {
            let snippets: Vec<_> = calls
                .iter()
                .map(|loc| &text[loc.span.start as usize..loc.span.end as usize])
                .collect();
            assert!(
                matches!(snippets[0], "c4" | "e4" | "g4" | "c5"),
                "{snippets:?}"
            );
            assert_eq!(snippets[1], "riff(1)");
            assert!(snippets.last().unwrap().starts_with("up_oct("));
        }
        assert_eq!(
            warm.parts,
            compile_source_str("probe.mz", &text).unwrap().parts
        );
    }
}

#[test]
fn discovery_shares_syntax_but_rechecks_text_membership_and_failed_imports() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("work");
    fs::create_dir(&root).unwrap();
    let piece = root.join("piece.mz");
    let helper = root.join("../motif.mz");
    let main = "piece probe\nuse \"../motif.mz\"\nmeter 4/4\nform a:1\npart lead : Poly = motif\n";
    let motif = "let motif = score { | c4:w | }\n";
    fs::write(&piece, main).unwrap();
    fs::write(&helper, motif).unwrap();
    let mut session = CompileSession::new();
    let check = |session: &mut CompileSession, valid| {
        let result = session.compile_target(&piece);
        assert_eq!(result.is_ok(), valid, "{result:?}");
        assert_eq!(shown(&result), shown(&compile_target(&piece)));
        shown(&result)
    };
    let base = check(&mut session, true);
    assert_eq!(
        session.last_costs().source_bytes,
        (main.len() + motif.len()) as u64
    );
    assert_eq!(base, check(&mut session, true));
    assert!(session.last_costs().parse.is_zero());
    fs::write(&helper, motif.replace("c4", "d4")).unwrap();
    assert_ne!(base, check(&mut session, true));
    assert_eq!(
        session.last_report().reparsed_files,
        [helper.to_string_lossy()]
    );
    fs::write(&helper, "let motif = (\n").unwrap();
    check(&mut session, false);
    fs::remove_file(&helper).unwrap();
    check(&mut session, false);
    fs::write(&helper, motif).unwrap();
    assert_eq!(base, check(&mut session, true));
    fs::write(&piece, "piece probe\nmeter 4/4\nform a:1\n").unwrap();
    check(&mut session, true);
    assert_eq!(
        session.last_report().dropped_files,
        [helper.to_string_lossy()]
    );
    assert_eq!(session.query_db().files().count(), 1);
}

#[test]
fn pitch_sources_follow_memoized_arguments_and_external_lists() {
    let src = r#"piece pitch_sources
meter 4/4
tempo 120bpm
form a:1
let pitches = [e4, e4]
part line : Poly {
    score { | #{note(pitches[1], 1beats)} #{chord([g4, b4], 1beats)} r:h | }
}
"#;
    let mut session = CompileSession::new();
    let mut score = None;
    for text in [
        src.to_owned(),
        src.replace("[g4", "[  g4"),
        src.replace(", e4", ",   e4"),
    ] {
        let warm = session.compile_source_str("probe.mz", &text).unwrap();
        let part = &warm.parts["line"];
        assert_eq!(&part.score, score.get_or_insert_with(|| part.score.clone()));
        assert_eq!(
            warm.parts,
            compile_source_str("probe.mz", &text).unwrap().parts
        );
        let sources = &part.performance.tone_pitch_sources;
        assert_eq!(sources.len(), 3);
        for token in ["e4", "g4", "b4"] {
            let start = text.rfind(token).unwrap() as u32;
            assert!(
                sources
                    .values()
                    .any(|loc| loc.span.start == start && loc.span.end == start + 2)
            );
        }
    }
}
