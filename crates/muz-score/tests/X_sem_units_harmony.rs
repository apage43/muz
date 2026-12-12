#![allow(non_snake_case)]
//! Harmony and unit discipline: an `NC` chord ends the active chord, values
//! of different dimensions never compare or mix, `pan` is a dimensionless
//! -1..1, time prints in beats, patch arguments are range-checked, routing
//! targets must be declared, and a note exempted into the tail rings there.

use muz_score::{CompiledWorkspace, PitchSpec, ScoreEvent, compile_source_str};
use muz_types::{CANONICAL_PPQ, Diagnostic};

const BEAT: i64 = CANONICAL_PPQ;

fn compile(src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str("probe.mz", src)
}

#[track_caller]
fn ok(src: &str) -> CompiledWorkspace {
    compile(src).unwrap_or_else(|d| panic!("expected success, got {d:#?}"))
}

#[track_caller]
fn expect_code(src: &str, code: &str) -> Diagnostic {
    let diags = match compile(src) {
        Ok(_) => panic!("expected {code} for:\n{src}"),
        Err(diags) => diags,
    };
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

// ------------------------------------------------------------------ harmony

#[test]
fn degree_notes_over_nc_are_an_error() {
    for nc in ["NC", "-"] {
        let src = format!(
            "piece nc\nmeter 4/4\nkey C major\nform a:4\n\
             harmony a = | C | % | G7 Am | {nc} |\n\
             part x {{ score {{ | ^1:w | ^1:w | ^1:w | ^1 ^3 ^5 ^2 | }} }}\n"
        );
        let d = expect_code(&src, "E0383");
        assert!(d.message.contains("bar 4"), "{nc}: {}", d.message);
    }
    // The same text as a pattern value.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:2\nharmony a = | Am | NC |\n\
               let m = score { | ^1:w | ^3:w | }\npart x = m\n";
    expect_code(src, "E0383");
}

#[test]
fn nc_ends_the_chord_and_percent_repeats_it() {
    // `%` after NC stays chordless; the next chord starts again.
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:4\nharmony a = | Am | NC | % | F |\n\
               part x { score { | ^1:w | c4:w | d4:w | ^1:w | } }\n";
    let ws = ok(src);
    assert_eq!(
        notes(&ws, "x"),
        vec![
            (0.0, vec![69]),
            (4.0, vec![60]),
            (8.0, vec![62]),
            (12.0, vec![65])
        ]
    );
    let sec = &ws.topology.spine.sections[0];
    let changes: Vec<(f64, Option<&str>)> = sec
        .harmony
        .iter()
        .map(|(t, c)| {
            (
                t.0 as f64 / BEAT as f64,
                c.as_ref().map(|c| c.symbol.as_str()),
            )
        })
        .collect();
    assert_eq!(
        changes,
        vec![(0.0, Some("Am")), (4.0, None), (12.0, Some("F"))]
    );
    let src3 = "piece nc\nmeter 4/4\nkey C major\nform a:3\nharmony a = | Am | NC | % |\n\
                part x { score { | c4:w | c4:w | ^1:w | } }\n";
    let d = expect_code(src3, "E0383");
    assert!(d.message.contains("bar 3"), "{}", d.message);
}

#[test]
fn the_harmony_builtin_ends_a_chord_at_nc() {
    let src = "piece nc\nmeter 4/4\nkey C major\nform a:3\nharmony a = | Am | NC | F |\n\
               let hs = harmony(\"a\")\n\
               check len(hs) == 2\n\
               check hs[0].dur == 4beats\n\
               check hs[1].symbol == \"F\"\n\
               part x { score { | c4:w | c4:w | c4:w | } }\n";
    let ws = ok(src);
    assert_eq!(ws.check_assertions.len(), 3);
    let failed: Vec<_> = ws.check_assertions.iter().filter(|c| !c.passed).collect();
    assert!(failed.is_empty(), "{failed:#?}");
}

// -------------------------------------------------------------------- units

/// Compiles `checks` (one `check` per line) in a one-bar piece and returns
/// the source of every check that failed.
fn failed_checks(checks: &str) -> Vec<String> {
    let src =
        format!("piece u\nmeter 4/4\nform a:1\npart x {{ score {{ | c4:w | }} }}\n{checks}\n");
    let ws = ok(&src);
    ws.check_assertions
        .iter()
        .filter(|c| !c.passed)
        .map(|c| src[c.span.start as usize..c.span.end as usize].to_owned())
        .collect()
}

#[test]
fn text_shows_time_in_beats_and_quantities_with_their_unit() {
    let failed = failed_checks(
        "check str(1beats) == \"1beats\"\n\
         check str(0.5beats) == \"0.5beats\"\n\
         check format(\"{}\", 2beats) == \"2beats\"\n\
         check format(\"{:.2}\", 1.5beats) == \"1.50beats\"\n\
         check join([1beats, 250ms, 440Hz, -6dB], \" \") == \"1beats 0.25s 440Hz -6dB\"\n\
         check str(3) == \"3\"\n\
         check str(c4) == \"60\"\n\
         check get(index_by([1beats, 2beats], fn(t) => t), \"2beats\") == 2beats",
    );
    assert!(failed.is_empty(), "{failed:#?}");
}

const ROUTED: &str = "piece r\nmeter 4/4\nform a:1\npart p { score { | c4:w | } }\n";

/// The `pan` parameter of the fader node `path` (`<track>.out` or `<bus>`).
fn fader_pan(ws: &CompiledWorkspace, path: &str) -> f32 {
    let dev = ws
        .topology
        .devices
        .iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| panic!("no node `{path}`"));
    dev.param_values
        .iter()
        .find(|(idx, _)| idx.0 == 1)
        .map(|(_, v)| *v)
        .expect("a pan value")
}

#[test]
fn pan_is_a_plain_position_from_left_to_right() {
    for (pan, code) in [
        ("200Hz", "E0346"),
        ("2beats", "E0346"),
        ("3s", "E0346"),
        ("-6dB", "E0346"),
        ("\"left\"", "E0327"),
        ("1.5", "E0347"),
        ("-2", "E0347"),
        ("150%", "E0347"),
    ] {
        let src = format!("{ROUTED}track t = p -> synth.studio() -> master @ -3dB, pan = {pan}\n");
        let d = expect_code(&src, code);
        let at = src.find(&format!("pan = {pan}")).unwrap() + "pan = ".len();
        assert_eq!(d.span.start as usize, at, "{pan}: {d:#?}");
        let src = format!(
            "{ROUTED}bus b = [] -> master @ 0dB, pan = {pan}\n\
             track t = p -> synth.studio() -> b @ -3dB\n"
        );
        expect_code(&src, code);
    }
    let ws = ok(&format!(
        "{ROUTED}bus b = [] -> master @ 0dB, pan = -100%\n\
         track t = p -> synth.studio() -> b @ -3dB, pan = 0.25\n"
    ));
    assert_eq!(fader_pan(&ws, "t.out"), 0.25);
    assert_eq!(fader_pan(&ws, "b"), -1.0);
}

#[test]
fn rack_branch_and_kit_pad_pans_are_checked_like_faders() {
    let src = format!(
        "{ROUTED}track t = p -> synth.studio() -> rack([{{ devices: [lp(1kHz)], pan: 2 }}]) -> master\n"
    );
    expect_code(&src, "E0347");
    let src = format!(
        "{ROUTED}track t = p -> synth.studio() -> rack([{{ devices: [lp(1kHz)], pan: 3s }}]) -> master\n"
    );
    expect_code(&src, "E0346");
    let src = format!(
        "{ROUTED}track t = p -> kit({{ kick: {{ source: synth.studio(), pan: -1.5 }} }}) -> master\n"
    );
    expect_code(&src, "E0347");
    ok(&format!(
        "{ROUTED}track t = p -> kit({{ kick: {{ source: synth.studio(), pan: -50% }} }}) -> master\n"
    ));
}

const TONE: &str = "patch tone(drive: Ratio = 0.5, cutoff: Freq = 2kHz, rate: Freq = 5Hz) : Instrument {\n\
                    node o = filter.svf_lp(osc.saw(note.freq), cutoff)\n\
                    out stereo(o * drive)\n}\n";

#[test]
fn patch_arguments_are_range_checked_against_their_declared_type() {
    let src = format!("{ROUTED}{TONE}track t = p -> tone(drive = 28) -> master\n");
    let d = expect_code(&src, "E0347");
    assert_eq!(d.span.start as usize, src.find("28").unwrap(), "{d:#?}");
    assert!(d.message.contains("between 0 and 1"), "{}", d.message);
    let src = format!("{ROUTED}{TONE}track t = p -> tone(cutoff = -5Hz) -> master\n");
    expect_code(&src, "E0347");
    // In range, a sub-audio modulation rate included.
    ok(&format!(
        "{ROUTED}{TONE}track t = p -> tone(drive = 70%, cutoff = 800Hz, rate = 0.5Hz) -> master\n"
    ));
}

// ------------------------------------------------------------------ routing

#[test]
fn an_output_to_an_undeclared_bus_is_an_undefined_name() {
    let src = format!(
        "{ROUTED}bus verb = [] -> master @ 0dB\n\
         track t = p -> synth.studio() -> verbb @ -6dB\n"
    );
    let d = expect_code(&src, "E0320");
    assert_eq!(d.span.start as usize, src.find("verbb").unwrap(), "{d:#?}");
    assert!(d.message.contains("`verbb`"), "{}", d.message);
    assert!(d.message.contains("`verb`"), "candidates: {}", d.message);
    let src = format!(
        "{ROUTED}bus verb = [] -> mastr @ 0dB\n\
         track t = p -> synth.studio() -> verb @ -6dB\n"
    );
    let d = expect_code(&src, "E0320");
    assert!(d.message.contains("`master`"), "candidates: {}", d.message);
    // A bus declared after the track that routes to it is fine.
    ok(&format!(
        "{ROUTED}track t = p -> synth.studio() -> verb @ -6dB\n\
         bus verb = [] -> master @ 0dB\n"
    ));
}
