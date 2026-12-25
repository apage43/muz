#![allow(non_snake_case)]
//! Binding rules of the compiler: spine sharing, the module system, `let`
//! and part ordering, part and override placement, and pieces without `form`.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str, compile_target};
use muz_types::{CANONICAL_PPQ, Diagnostic, TempoCurve};
use std::path::Path;

const BEAT: i64 = CANONICAL_PPQ;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

fn errors(src: &str) -> Vec<Diagnostic> {
    match compile(src) {
        Ok(_) => panic!("expected errors for:\n{src}"),
        Err(diags) => diags,
    }
}

fn codes(diags: &[Diagnostic]) -> Vec<&str> {
    diags.iter().map(|d| d.code.as_str()).collect()
}

#[track_caller]
fn expect_code(src: &str, code: &str) -> Diagnostic {
    let diags = errors(src);
    diags
        .iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("expected {code}, got {diags:#?}"))
        .clone()
}

/// (onset in beats, MIDI pitches) of every voicing of a part.
fn notes(ws: &CompiledWorkspace, part: &str) -> Vec<(f64, Vec<i32>)> {
    ws.parts[part]
        .score
        .events
        .iter()
        .map(|ScoreEvent::Voicing { at, tones, .. }| {
            let pitches = tones
                .iter()
                .map(|t| match &t.pitch {
                    PitchSpec::Midi(m) => *m as i32,
                    other => panic!("unexpected pitch {other:?}"),
                })
                .collect();
            (at.0 as f64 / BEAT as f64, pitches)
        })
        .collect()
}

fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

// ---------------------------------------------------------------- spine sharing

const SHARED_SPINE: &str = "piece shared\nmeter 4/4\nform a:2 b:2\n\
let riff = score { | c2:q c2 c2 c2 | }\nfn up_oct(p) = p.transpose(12st)\n";

#[test]
fn spine_bindings_reach_every_file_of_a_directory_compile() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "spine.mz", SHARED_SPINE);
    write(dir.path(), "bass.mz", "part bass in a : Mono = riff\n");
    write(
        dir.path(),
        "lead.mz",
        "part lead in a : Poly = up_oct(riff)\n",
    );

    let ws = compile_target(dir.path()).expect("directory compiles");
    assert_eq!(notes(&ws, "bass").len(), 4);
    assert_eq!(notes(&ws, "lead").len(), 4);
    assert_eq!(notes(&ws, "lead")[0].1, vec![48]);

    // The same holds for each file compiled on its own beside the spine.
    for (file, part) in [("bass.mz", "bass"), ("lead.mz", "lead")] {
        let ws = compile_target(&dir.path().join(file)).expect("single file compiles");
        assert_eq!(notes(&ws, part).len(), 4, "{file}");
    }
}

#[test]
fn spine_bindings_survive_a_use_in_the_spine() {
    let dir = tempfile::tempdir().unwrap();
    let spine = SHARED_SPINE.replacen('\n', "\nuse \"std/mix.mz\" as mix\n", 1);
    write(dir.path(), "spine.mz", &spine);
    write(dir.path(), "bass.mz", "part bass in a : Mono = riff\n");

    let ws = compile_target(&dir.path().join("bass.mz")).expect("compiles");
    assert_eq!(notes(&ws, "bass").len(), 4);
    let ws = compile_target(dir.path()).expect("compiles");
    assert_eq!(notes(&ws, "bass").len(), 4);
}

#[test]
fn a_file_cannot_declare_a_spine_name_again() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "spine.mz", SHARED_SPINE);
    write(
        dir.path(),
        "bass.mz",
        "let riff = score { | e2:w | }\npart bass in a : Mono = riff\n",
    );
    for target in [dir.path().to_path_buf(), dir.path().join("bass.mz")] {
        let diags = compile_target(&target).unwrap_err();
        let d = diags.iter().find(|d| d.code == "E0367").expect("E0367");
        assert!(
            d.message.contains("`riff`") && d.message.contains("spine.mz"),
            "{d:?}"
        );
    }
}

#[test]
fn a_part_is_a_value_in_every_file_whatever_the_load_order() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "spine.mz", "piece order\nmeter 4/4\nform a:1\n");
    // `a_echo.mz` loads first and reads a part declared in the file after it.
    write(
        dir.path(),
        "a_echo.mz",
        "part echo : Poly = source.transpose(12st)\n",
    );
    write(
        dir.path(),
        "z_source.mz",
        "part source : Poly { score { | c3:h d3:h | } }\n",
    );
    let ws = compile_target(dir.path()).expect("compiles");
    assert_eq!(notes(&ws, "echo"), vec![(0.0, vec![60]), (2.0, vec![62])]);
}

// ---------------------------------------------------------------- evaluator errors

const BOOM: &str = "piece boom\nfn boom(x) = \"s\".nosuch(x)\n";

#[test]
fn spine_expression_errors_are_reported() {
    for decl in [
        "pickup boom(1)\nform a:2",
        "tempo 90bpm, a: boom(2)\nform a:2",
        "tail boom(1)\nform a:2",
        "form a:2\nharmony a = | #{ boom(1) } | C |",
        "form a:2\nmeter 4/4, a @ boom(1): 3/4",
    ] {
        let d = expect_code(&format!("{BOOM}{decl}\n"), "E0380");
        assert!(d.message.contains("nosuch"), "{decl}: {d:?}");
        assert!(d.span.end > d.span.start, "{decl}: has a span");
    }
}

#[test]
fn spine_expressions_of_the_wrong_type_are_reported() {
    expect_code("piece p\nform a:2\ntempo \"fast\"\n", "E0381");
    expect_code("piece p\nform a:2\npickup 2s\n", "E0381");
    expect_code("piece p\nform a:2\ntail -3dB\n", "E0381");
    expect_code("piece p\nform a:2\nharmony a = | #{ 12 } |\n", "E0381");
    let d = expect_code(
        "piece p\nform a:2\nharmony a = | #{ [\"Zzz9\", \"C\"] } |\n",
        "E0382",
    );
    assert!(d.message.contains("Zzz9"), "{d:?}");
}

#[test]
fn a_tempo_bound_with_let_is_honoured() {
    let ws = compile("piece p\nlet bpm = 90bpm\ntempo bpm\nform a:2\n").unwrap();
    assert_eq!(
        ws.topology.spine.sections[0].tempo,
        TempoCurve::ConstantBpm(90.0)
    );
}

#[test]
fn score_annotation_and_splice_errors_are_reported() {
    let piece = |bar: &str| {
        format!(
            "{BOOM}form a:1\nfn loud() = [\"very\"][0]\npart p : Poly {{ score {{ | {bar} | }} }}\n"
        )
    };
    for bar in [
        "c4:q@vel(boom(1)) d4 e4 f4",
        "c4:q@glide(boom(1)) d4 e4 f4",
        "c4:q@ks(boom(1)) d4 e4 f4",
        "c4:q@cc(1, boom(1)) d4 e4 f4",
        "c4:q@bend(boom(1)) d4 e4 f4",
        "c4:q d4 #{ boom(1) } e4",
    ] {
        // The evaluator's own code (an unknown method), not a generic one.
        let d = expect_code(&piece(bar), "E0322");
        assert!(d.message.contains("nosuch"), "{bar}: {d:?}");
    }
    // A literal of the wrong type is caught before evaluation; a bound one here.
    expect_code(&piece("c4:q@vel(loud()) d4 e4 f4"), "E0376");
    expect_code(&piece("c4:q@bend(loud()) d4 e4 f4"), "E0376");
    expect_code(&piece("c4:q@cc(1) d4 e4 f4"), "E0376");
    expect_code(&piece("c4:q d4 #{ \"riff\" } e4"), "E0375");
    expect_code(&piece("c4:q d4 #{ { a: 1 } } e4"), "E0375");
}

#[test]
fn a_part_bound_to_something_that_is_not_a_pattern_is_an_error() {
    let d = expect_code("piece p\nform a:1\npart bass : Mono = 12\n", "E0373");
    assert!(d.message.contains("bass"), "{d:?}");
}

// ---------------------------------------------------------------- let ordering

#[test]
fn a_let_reading_a_part_does_not_hold_back_other_lets() {
    let ws = compile(
        r#"piece p
meter 4/4
form a:2
part lead : Vocal(voice = "v", mode = Melody) {
  score { | c4:q d4 e4 f4 | }
  lyrics "one two three four"
}
let lyr = part_lyrics(lead)
let riff = score { | c2:q c2 c2 c2 | }
part bass : Mono = riff
check lyr == "one two three four"
"#,
    )
    .expect("compiles");
    assert_eq!(notes(&ws, "bass").len(), 4);
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

#[test]
fn a_failing_let_is_the_only_error_reported() {
    let diags = errors(
        r#"piece p
form a:1
fn deep(x) = "s".nosuch(x)
let a = deep(1)
let b = score { | c4:w | }
let c = a
part p = b.transpose(12st)
"#,
    );
    // The evaluator's own code, at the failing call inside the function.
    assert_eq!(codes(&diags), vec!["E0322"], "{diags:#?}");
    assert_eq!(diags[0].span, muz_types::ByteSpan { start: 30, end: 43 });
    assert!(diags[0].message.contains("nosuch"));
}

#[test]
fn a_let_may_read_a_later_let_even_through_a_function() {
    let ws = compile(
        "piece p\nform a:1\nfn twice() = b * 2\nlet a = twice() + 1\nlet b = 2\ncheck a == 5\n",
    )
    .expect("compiles");
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

#[test]
fn lets_that_read_each_other_are_reported() {
    let d = expect_code("piece p\nform a:1\nlet a = b\nlet b = a\n", "E0372");
    assert!(
        d.message.contains("`a`") && d.message.contains("`b`"),
        "{d:?}"
    );
}

#[test]
fn a_part_captured_in_a_let_list_is_the_part() {
    let ws = compile(
        r#"piece p
meter 4/4
form a:1
let ALL = [part_a, part_b]
part part_a : Poly { score { | c4:q d4 e4 f4 | } }
part part_b : Poly { score { | c3:h d3:h | } }
check len(notes(ALL[0])) == 4
check len(notes(ALL[1])) == 2
"#,
    )
    .expect("compiles");
    assert_eq!(ws.check_assertions.len(), 2);
    assert!(ws.check_assertions.iter().all(|c| c.passed));
}

#[test]
fn a_part_may_read_a_part_declared_later_and_cycles_are_reported() {
    let ws = compile(
        "piece p\nform a:1\npart hi : Poly = lo.transpose(12st)\n\
         part lo : Poly { score { | c3:w | } }\n",
    )
    .expect("compiles");
    assert_eq!(notes(&ws, "hi"), vec![(0.0, vec![60])]);

    let d = expect_code(
        "piece p\nform a:1\nlet shifted = p.transpose(1st)\npart p : Poly = shifted\n",
        "E0372",
    );
    assert!(
        d.message.contains("`p`") && d.message.contains("`shifted`"),
        "{d:?}"
    );
}

// ---------------------------------------------------------------- parts and sections

const FORM: &str = "piece p\nmeter 4/4\nform verse:2 chorus:2 verse:2 chorus:2\n";

#[test]
fn an_unknown_section_or_occurrence_is_an_error() {
    let d = expect_code(
        &format!("{FORM}part lead in chorsu : Poly {{ score {{ | g5:w | }} }}\n"),
        "E0360",
    );
    assert!(
        d.message.contains("`chorus`"),
        "names the nearest section: {d:?}"
    );
    let d = expect_code(
        &format!("{FORM}part lead in chorus#9 : Poly {{ score {{ | a5:w | }} }}\n"),
        "E0361",
    );
    assert!(d.message.contains("#9"), "{d:?}");
}

#[test]
fn a_declaration_for_one_occurrence_replaces_the_general_one_there() {
    let ws = compile(&format!(
        "{FORM}part lead in chorus : Poly {{ score {{ | c4:w | d4:w | }} }}\n\
         part lead in chorus#2 : Poly {{ score {{ | e4:w | f4:w | }} }}\n"
    ))
    .expect("compiles");
    assert_eq!(
        notes(&ws, "lead"),
        vec![
            (8.0, vec![60]),
            (12.0, vec![62]),
            (24.0, vec![64]),
            (28.0, vec![65]),
        ]
    );
}

#[test]
fn a_block_without_in_covers_the_whole_form() {
    let ws = compile(
        "piece p\nmeter 4/4\nform a:1 b:1 a:1\n\
         part x : Poly { score { | c4:w | d4:w | e4:w | } }\n\
         part kit : Drums { drums { | kick: x . . . | * 3 } }\n",
    )
    .expect("compiles");
    assert_eq!(
        notes(&ws, "x"),
        vec![(0.0, vec![60]), (4.0, vec![62]), (8.0, vec![64])]
    );
    let kicks: Vec<f64> = notes(&ws, "kit").iter().map(|n| n.0).collect();
    assert_eq!(kicks, vec![0.0, 4.0, 8.0]);
}

#[test]
fn music_that_does_not_fit_its_section_is_diagnosed() {
    // Four bars written into a two-bar section.
    let d = expect_code(
        &format!(
            "{FORM}part lead in verse#2 : Mono {{ score {{ | b3:w | b3:w | b3:w | b3:w | }} }}\n"
        ),
        "E0365",
    );
    assert!(
        d.message.contains("4 bars") && d.message.contains("verse#2"),
        "{d:?}"
    );
    // A repeat that overruns.
    expect_code(
        &format!("{FORM}part lead in verse#2 : Mono {{ score {{ | b3:w | * 3 }} }}\n"),
        "E0365",
    );
    // A drum pattern that overruns.
    expect_code(
        &format!("{FORM}part kit in verse#2 : Drums {{ drums {{ | kick: x . . . | * 3 }} }}\n"),
        "E0365",
    );
    // A splice longer than what is left of the section.
    expect_code(
        &format!(
            "{FORM}let long = score {{ | c4:w | d4:w | e4:w | }}\n\
             part lead in verse#2 : Mono {{ score {{ | #{{long}} | }} }}\n"
        ),
        "E0365",
    );
    // An overlong last bar whose notes run past the end.
    expect_code(
        &format!("{FORM}part lead in verse#2 : Mono {{ score {{ | b3:w | b3:w c4:q | }} }}\n"),
        "E0365",
    );
    // Extra bars of rest lose nothing: a warning.
    let ws = compile(&format!(
        "{FORM}part lead in verse#2 : Mono {{ score {{ | b3:w | b3:w | r:w | }} }}\n"
    ))
    .expect("rests past the end are not fatal");
    assert!(
        ws.warnings.iter().any(|w| w.code == "W0311"),
        "{:?}",
        ws.warnings
    );
}

#[test]
fn a_pattern_part_fills_every_occurrence_of_its_section() {
    let ws = compile(
        "piece p\nmeter 4/4\nform verse:1 chorus:1 verse:1 chorus:1\n\
         let m = score { | c4:w | }\n\
         part a in chorus : Poly = m\n",
    )
    .expect("compiles");
    assert_eq!(notes(&ws, "a"), vec![(4.0, vec![60]), (12.0, vec![60])]);

    // A pattern longer than its section would run into the next one.
    let d = expect_code(
        "piece p\nmeter 4/4\nform verse:1 chorus:1 verse:1 chorus:1\n\
         let m = score { | c4:w | d4:w | e4:w | }\n\
         part a in chorus : Poly = m\n",
        "E0365",
    );
    assert!(
        d.message.contains("chorus#1") && d.message.contains("3 bars"),
        "{d:?}"
    );
    // Without `in`, the pattern must end with the form.
    let d = expect_code(
        "piece p\nmeter 4/4\nform a:1\nlet m = score { | c4:w | d4:w | }\npart x : Poly = m\n",
        "E0365",
    );
    assert!(d.message.contains("the form"), "{d:?}");
}

#[test]
fn one_part_has_one_voice_mode() {
    let d = expect_code(
        &format!(
            "{FORM}part lead in verse : Poly {{ score {{ | c4:w | }} }}\n\
             part lead in chorus : Mono {{ score {{ | c4:w | }} }}\n"
        ),
        "E0366",
    );
    assert!(
        d.message.contains("Poly") && d.message.contains("Mono"),
        "{d:?}"
    );
    // Two vocal voices for one part stay legal.
    compile(&format!(
        "{FORM}part vox in verse : Vocal(voice = \"a\", mode = Melody) {{ score {{ | c4:w | }} }}\n\
         part vox in chorus : Vocal(voice = \"b\", mode = Melody) {{ score {{ | c4:w | }} }}\n"
    ))
    .expect("per-section vocal voices compile");
}

// ---------------------------------------------------------------- overrides

const LEAD: &str = "piece p\nmeter 4/4\nform a:4 b:4 a:4\n\
part lead in a : Poly { score { | c4:w | d4:w | e4:w | f4:w | } }\n\
part lead in b : Poly { score { | c5:w | d5:w | e5:w | f5:w | } }\n";

#[test]
fn an_override_must_name_a_real_section_part_and_bar_range() {
    let ov = |head: &str| format!("{LEAD}override {head} {{ score {{ | c2:w | }} }}\n");
    expect_code(&ov("bridge#1 / lead"), "E0360");
    expect_code(&ov("a#3 / lead"), "E0361");
    let d = expect_code(&ov("a / laed"), "E0362");
    assert!(d.message.contains("`lead`"), "{d:?}");
    // Bar 0 is rejected by the parser before binding.
    expect_code(&ov("a / lead [bars 0..1]"), "E0138");
    for range in ["[bars 3..2]", "[bars 2..2]", "[bars 4..7]"] {
        let d = expect_code(&ov(&format!("a / lead {range}")), "E0363");
        assert!(d.message.contains("1..5"), "{range}: {d:?}");
    }
}

#[test]
fn an_override_stays_inside_its_section_and_overlaps_are_errors() {
    let ws = compile(&format!(
        "{LEAD}override a#1 / lead [bars 4..5] {{ score {{ | c2:w | }} }}\n"
    ))
    .expect("compiles");
    let lead = notes(&ws, "lead");
    assert!(lead.contains(&(12.0, vec![36])), "bar 4 of a#1 is replaced");
    assert!(lead.contains(&(16.0, vec![72])), "bar 1 of b is untouched");

    expect_code(
        &format!(
            "{LEAD}override a / lead [bars 1..3] {{ score {{ | c2:w | c2:w | }} }}\n\
             override a / lead [bars 2..4] {{ score {{ | d2:w | d2:w | }} }}\n"
        ),
        "E0364",
    );
}

#[test]
fn an_override_for_one_occurrence_lands_on_top_of_the_general_one() {
    // Written most specific first: order of declaration does not decide.
    let ws = compile(&format!(
        "{LEAD}override a#2 / lead [bars 1..2] {{ score {{ | d2:w | }} }}\n\
         override a / lead [bars 1..2] {{ score {{ | c2:w | }} }}\n"
    ))
    .expect("compiles");
    let lead = notes(&ws, "lead");
    assert!(lead.contains(&(0.0, vec![36])), "{lead:?}");
    assert!(lead.contains(&(32.0, vec![38])), "{lead:?}");
    assert!(!lead.contains(&(32.0, vec![36])), "{lead:?}");
}

// ---------------------------------------------------------------- tracks

#[test]
fn tracks_and_buses_are_checked_against_what_is_declared() {
    let base = "piece p\nform a:1\npart lead : Poly { score { | c4:w | } }\n";
    let d = expect_code(
        &format!("{base}track t = laed -> synth.studio() -> master\n"),
        "E0362",
    );
    assert!(d.message.contains("`lead`"), "{d:?}");
    expect_code(
        &format!(
            "{base}track t = lead -> synth.studio() -> master\n\
             track t = lead -> synth.studio() -> master\n"
        ),
        "E0374",
    );
    expect_code(
        &format!(
            "{base}bus glue = [fx.gain(gain_db = 0dB)] -> master\n\
             bus glue = [fx.gain(gain_db = 0dB)] -> master\n"
        ),
        "E0374",
    );
}

#[test]
fn a_part_nothing_plays_is_a_warning() {
    let ws = compile(
        "piece p\nform a:1\n\
         part lead : Poly { score { | c4:w | } }\n\
         part spare : Poly { score { | c4:w | } }\n\
         part motif : Poly { score { | c4:w | } }\n\
         part answer : Poly = motif.transpose(7st)\n\
         part guide : Poly { score { | c4:w | } }\n\
         track t = lead -> synth.studio() -> master\n\
         track u = answer -> synth.studio() -> master\n\
         check len(notes(guide)) == 1\n",
    )
    .expect("compiles");
    let unrouted: Vec<&str> = ws
        .warnings
        .iter()
        .filter(|w| w.code == "W0312")
        .map(|w| w.message.as_str())
        .collect();
    assert_eq!(unrouted.len(), 1, "{unrouted:?}");
    assert!(unrouted[0].contains("`spare`"));
}

#[test]
fn a_file_compiled_beside_its_spine_resolves_sibling_parts_and_warns_only_on_unknown_parts() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "spine.mz", "piece split\nmeter 4/4\nform a:1\n");
    write(
        dir.path(),
        "lead.mz",
        "part lead : Poly { score { | c4:w | } }\n",
    );
    write(
        dir.path(),
        "mix.mz",
        "track t = lead -> synth.studio() -> master\n",
    );

    // `lead` is declared in sibling `lead.mz`, so single-file check resolves it cleanly.
    let ws = compile_target(&dir.path().join("mix.mz")).expect("partial compile succeeds");
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
    let ws = compile_target(dir.path()).expect("whole project compiles");
    assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);

    // A part declared in no sibling file still warns `W0310` in a partial compile.
    write(
        dir.path(),
        "draft.mz",
        "track u = unwritten_part -> synth.studio() -> master\n",
    );
    let ws = compile_target(&dir.path().join("draft.mz")).expect("partial compile succeeds");
    assert!(
        ws.warnings.iter().any(|w| w.code == "W0310"),
        "{:?}",
        ws.warnings
    );
}

// ---------------------------------------------------------------- modules

#[test]
fn a_part_and_a_value_cannot_share_a_name() {
    let d = expect_code(
        "piece p\nform a:1\nfn x(r) = synth.studio(release_s = r)\n\
         part x : Poly { score { | c4:w | } }\n\
         track t = x -> x(0.1) -> master\n",
        "E0367",
    );
    assert!(
        d.message.contains("`x`") && d.message.contains("`part`"),
        "{d:?}"
    );
    expect_code("piece p\nform a:1\nlet a = 1\nlet a = 2\n", "E0367");
    expect_code("piece p\nform a:1\nlet a = 1\nfn a() = 2\n", "E0367");
}

#[test]
fn a_name_from_two_imports_is_ambiguous_only_when_used() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "lib/a.mz", "let gain = -3dB\nlet only_a = 1\n");
    write(dir.path(), "lib/b.mz", "let gain = -30dB\n");
    let head = "piece amb\nform a:1\nuse \"lib/a.mz\"\nuse \"lib/b.mz\"\n";
    write(dir.path(), "ok.mz", &format!("{head}check only_a == 1\n"));
    write(dir.path(), "bad.mz", &format!("{head}check gain == -3dB\n"));

    compile_target(&dir.path().join("ok.mz")).expect("an unused clash is not an error");
    let diags = compile_target(&dir.path().join("bad.mz")).unwrap_err();
    let d = diags.iter().find(|d| d.code == "E0368").expect("E0368");
    assert!(d.message.contains("`gain`"), "{d:?}");
}

#[test]
fn a_part_and_an_imported_function_of_one_name_are_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "lib/inst.mz",
        "fn flute(r) = synth.studio(release_s = r)\n",
    );
    write(
        dir.path(),
        "piece.mz",
        "piece amb\nform a:1\nuse \"lib/inst.mz\"\n\
         part flute : Poly { score { | c4:w | } }\n\
         track t = flute -> flute(0.1) -> master\n",
    );
    let diags = compile_target(&dir.path().join("piece.mz")).unwrap_err();
    assert!(diags.iter().any(|d| d.code == "E0368"), "{diags:#?}");
}

#[test]
fn a_use_brings_in_only_what_the_module_declares() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "lib/a.mz", "let secret = 41\n");
    write(
        dir.path(),
        "lib/b.mz",
        "use \"lib/a.mz\"\nlet own = secret + 1\n",
    );
    write(
        dir.path(),
        "ok.mz",
        "piece vis\nform a:1\nuse \"lib/b.mz\" as b\ncheck b.own == 42\n",
    );
    write(
        dir.path(),
        "bad.mz",
        "piece vis\nform a:1\nuse \"lib/b.mz\" as b\ncheck b.secret == 41\n",
    );
    compile_target(&dir.path().join("ok.mz")).expect("own declarations are visible");
    let diags = compile_target(&dir.path().join("bad.mz")).unwrap_err();
    assert!(
        diags.iter().any(|d| d.message.contains("secret")),
        "what `b` imported is not part of `b`: {diags:#?}"
    );
}

#[test]
fn an_import_cycle_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "a.mz",
        "piece cyc\nform a:1\nuse \"b.mz\" as b\nlet x = 1\n",
    );
    write(dir.path(), "b.mz", "use \"a.mz\" as a\nlet y = 2\n");
    let diags = compile_target(&dir.path().join("a.mz")).unwrap_err();
    let d = diags.iter().find(|d| d.code == "E0369").expect("E0369");
    assert!(d.message.contains("a.mz -> b.mz -> a.mz"), "{d:?}");
}

#[test]
fn a_project_file_cannot_stand_in_for_a_library_module() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "std/mix.mz", "let shadowed = true\n");
    write(
        dir.path(),
        "piece.mz",
        "piece shadow\nform a:1\nuse \"std/mix.mz\" as mix\n",
    );
    let diags = compile_target(&dir.path().join("piece.mz")).unwrap_err();
    let d = diags.iter().find(|d| d.code == "E0370").expect("E0370");
    assert!(d.message.contains("std/mix.mz"), "{d:?}");
}

#[test]
fn pub_is_rejected() {
    expect_code("piece p\nform a:1\npub let a = 1\n", "E0371");
}

// ---------------------------------------------------------------- no form

#[test]
fn a_piece_without_form_is_as_long_as_its_longest_part() {
    let ws = compile(
        "piece p\nmeter 4/4\n\
         let m = score { | c4:w | d4:w | e4:w | f4:w | g4:w | a4:w | }\n\
         part a : Poly = m\n\
         part b : Poly { score { | c3:w | d3:w | } }\n\
         check section(\"main\").bars == 6\n",
    )
    .expect("compiles");
    let main = &ws.topology.spine.sections[0];
    assert_eq!(main.span.end.0, 6 * 4 * BEAT);
    assert_eq!(notes(&ws, "a").len(), 6);
    assert!(ws.check_assertions.iter().all(|c| c.passed));

    // Sixteen written bars are not cut to a guess either.
    let ws = compile(
        "piece p\nmeter 3/4\npart a : Poly { score { | c4:h. | * 16 } }\n\
         part late : Poly = seq([rest(36beats), note(C4, 3beats)])\n",
    )
    .expect("compiles");
    assert_eq!(ws.topology.spine.sections[0].span.end.0, 16 * 3 * BEAT);
    assert_eq!(notes(&ws, "a").len(), 16);
    assert_eq!(notes(&ws, "late"), vec![(36.0, vec![60])]);
}

// ---------------------------------------------------------------- part blocks

#[test]
fn a_second_score_block_in_a_part_is_an_error() {
    let d = expect_code(
        "piece p\nform a:1\npart two : Poly {\n  score { | e5:w | }\n  score { | c3:w | }\n}\n",
        "E0136",
    );
    assert!(d.message.contains("score"), "{d:?}");
}

#[test]
fn a_drum_lane_written_twice_in_one_group_is_a_warning() {
    let ws = compile(
        "piece p\nmeter 4/4\nform a:2\npart kit : Drums {\n  drums {\n    \
         | kick: x . . . |\n    | snare: . . x . |\n\n    \
         | kick: x x . . |\n    | snare: . . x x |\n  }\n}\n",
    )
    .expect("compiles");
    let w: Vec<_> = ws.warnings.iter().filter(|w| w.code == "W0313").collect();
    assert_eq!(w.len(), 2, "{:?}", ws.warnings);
    assert!(w[0].message.contains("`kick`"));
}

/// The nodes audio passes through from the instrument of `track`, by path.
fn path_to_master(ws: &CompiledWorkspace, track: &str) -> Vec<String> {
    let topo = &ws.topology;
    let binding = topo.tracks.iter().find(|t| t.track_id == track).unwrap();
    let mut at = binding.instrument_node.expect("an instrument");
    let mut out = Vec::new();
    loop {
        let dev = topo.devices.iter().find(|d| d.node_id == at).unwrap();
        out.push(dev.path.clone());
        match topo.edges.iter().find(|e| e.from == at) {
            Some(edge) => at = edge.to,
            None => return out,
        }
    }
}

const TWO_PARTS: &str = "piece p\nmeter 4/4\ntempo 120bpm\nform a:2\n\
    part pa : Mono = score { | c4:w | d4:w | }\n\
    part pb : Mono = score { | e4:w | f4:w | }\n";

#[test]
fn a_track_plays_a_pattern_written_in_place() {
    let named = compile(&format!(
        "{TWO_PARTS}part both : Mono = stack([pa, pb])\n\
         track t = both -> synth.studio() -> [fx.gain().id(\"box\")] -> master\n"
    ))
    .expect("a named part");
    // An external plugin passed as an effect hid the mistake: the track was silent.
    for instrument in ["synth.studio()", "plugin(\"com.example.synth\")"] {
        let ws = compile(&format!(
            "{TWO_PARTS}track t = stack([pa, pb]) -> {instrument} -> [fx.gain().id(\"box\")] -> master\n"
        ))
        .unwrap_or_else(|d| panic!("{instrument}: {d:#?}"));
        assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
        let track = &ws.topology.tracks[0];
        let part = track.part_id.as_deref().expect("the track has a part");
        assert_eq!(notes(&ws, part), notes(&named, "both"));
        assert_eq!(ws.parts[part].voice_mode, muz_types::VoiceMode::Mono);
        assert_eq!(
            path_to_master(&ws, "t"),
            ["t.instrument", "t.box", "t.out", "master"]
        );
        // Desk edits write to the instrument, not to the pattern before it.
        let node = track.instrument_node.unwrap();
        let written = ws.device_origins[&node].binding;
        let text = ws.source.files.values().next().unwrap();
        assert_eq!(
            &text[written.start as usize..written.end as usize],
            instrument
        );
    }
    // Every other pattern expression too, without `form` as well.
    for (source, count) in [
        ("score { | c4:w | d4:w | }", 2),
        ("pa.with(gate(50%))", 2),
        ("seq(pa, pb)", 4),
        ("two(pa)", 4),
    ] {
        let src = format!(
            "{TWO_PARTS}fn two(p) = p.repeat(2)\ntrack t = {source} -> synth.studio() -> master\n"
        )
        .replace("form a:2\n", "");
        let ws = compile(&src).unwrap_or_else(|d| panic!("{source}: {d:#?}"));
        assert_eq!(notes(&ws, "t.part").len(), count, "{source}");
        assert_eq!(
            ws.topology.spine.sections[0].bars().len(),
            count,
            "{source}"
        );
    }
    // An instrument played live still needs no part.
    let live = compile(&format!(
        "{TWO_PARTS}track t = synth.studio() -> fx.gain() -> master\n"
    ))
    .expect("a track without a part");
    assert_eq!(live.topology.tracks[0].part_id, None);
}

#[test]
fn a_stage_that_is_not_a_device_is_an_error() {
    for track in [
        "pa -> master",
        "stack([pa, pb]) -> master",
        "[pa, pb] -> synth.studio() -> master",
        "pa -> synth.studio() -> pb -> master",
        "stack([pa, pb]) -> fx.gain() -> master",
    ] {
        expect_code(&format!("{TWO_PARTS}track t = {track}\n"), "E0351");
    }
}

#[test]
fn a_bus_with_only_an_output_reaches_it() {
    let ws = compile(&format!(
        "{TWO_PARTS}track t = pa -> synth.studio() -> dry\nbus dry = -> master\n"
    ))
    .expect("compiles");
    assert_eq!(
        path_to_master(&ws, "t"),
        ["t.instrument", "t.out", "dry", "master"]
    );
}
