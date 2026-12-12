//! Hand-offs from the first wave: structural note ids reach the performance layer, and
//! performance warnings point at their source.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, lower_part_performed, performance_diagnostics};
use muz_score::{CompiledWorkspace, compile_source_str};

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace, part: &str) -> PerformedPart {
    lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &ws.topology.spine,
    )
    .unwrap()
}

const HEAD: &str = "piece ids\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2\n";

const LEAD: &str = "part lead in a : Poly {\n  score {\n    | c4:e d4:e e4:e f4:e g4:e a4:e b4:e c5:e | c4:e d4:e e4:e f4:e g4:e a4:e b4:e c5:e |\n  }\n  with humanize(time = 20ms, vel = 10%)\n}\n";

const BASS: &str = "part bass in a : Poly {\n  score {\n    | c2:h c2:h | c2:h c2:h |\n  }\n}\n";

/// `(tone id, onset, velocity)` of every performed tone, in onset order.
fn humanized(src: &str) -> Vec<(u64, f64, f32)> {
    let performed = perform(&compile(src), "lead");
    performed
        .tones
        .iter()
        .map(|t| (t.tone_id.0, t.onset.0, t.velocity))
        .collect()
}

#[test]
fn W_vm_humanize_noise_is_stable_when_a_part_is_added_earlier_in_the_file() {
    let alone = humanized(&format!("{HEAD}{LEAD}"));
    let after = humanized(&format!("{HEAD}{LEAD}{BASS}"));
    let before = humanized(&format!("{HEAD}{BASS}{LEAD}"));
    // A part with its own `with` clause and more notes, declared first.
    let busy = format!(
        "{HEAD}part pad in a : Poly {{\n  score {{\n    | [c3 e3 g3]:q [d3 f3 a3]:q [e3 g3 b3]:q r:q | c3:w |\n  }}\n  with humanize(time = 15ms)\n}}\n{LEAD}"
    );
    let busy = humanized(&busy);
    // The humanisation really moves notes, so equality below is not vacuous.
    assert!(
        alone
            .iter()
            .filter(|(_, onset, _)| onset.fract() != 0.0)
            .count()
            > 4
    );
    assert_eq!(alone, after);
    assert_eq!(alone, before);
    assert_eq!(alone, busy);
}

#[test]
fn W_vm_a_note_inserted_in_one_bar_leaves_the_other_bar_alone() {
    let edited = LEAD.replacen(
        "| c4:e d4:e e4:e f4:e g4:e a4:e b4:e c5:e |",
        "| c4:e d4:e e4:e f4:e g4:e a4:e b4:s b4:s c5:e |",
        1,
    );
    let original = humanized(&format!("{HEAD}{LEAD}"));
    let edited = humanized(&format!("{HEAD}{edited}"));
    let second_bar = |tones: &[(u64, f64, f32)]| -> Vec<(u64, f64, f32)> {
        tones.iter().copied().filter(|t| t.1 > 1.9).collect()
    };
    assert_eq!(second_bar(&original).len(), 8);
    assert_eq!(second_bar(&original), second_bar(&edited));
}

/// `(code, source text under the span)` of every performance diagnostic.
fn located(src: &str) -> Vec<(String, String)> {
    performance_diagnostics(&compile(src))
        .into_iter()
        .map(|d| {
            assert_eq!(d.file, "piece.mz", "{d:?}");
            let text = &src[d.span.start as usize..d.span.end as usize];
            (d.code.to_string(), text.to_owned())
        })
        .collect()
}

#[test]
fn W_vm_a_clamp_at_the_start_points_at_the_modifier_that_asked_for_it() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with humanize(time = 1ms), pocket(-4ms)\n}}\n"
    );
    assert_eq!(
        located(&src),
        [("W0358".to_owned(), "pocket(-4ms)".to_owned())]
    );
    // The same through a pattern value's `.with(...)`: the pattern expression is the item.
    let src = format!(
        "{HEAD}part lead in a : Poly = seq([note(C4, 1beats), note(D4, 1beats)]).with(pocket(-4ms))\n"
    );
    let found = located(&src);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "W0358");
    assert!(found[0].1.contains("pocket(-4ms)"), "{found:?}");
}

#[test]
fn W_vm_a_stolen_voice_points_at_the_declaration_that_wrote_the_note() {
    let src = format!(
        "{HEAD}part pad in a : Poly {{\n  score {{ | c4:w | }}\n}}\npart lead in a : Poly {{\n  score {{ | [c3 d3 e3 f3 g3 a3 b3 c4 d4 e4 f4 g4 a4 b4 c5 d5 e5]:w | }}\n}}\n"
    );
    let found = located(&src);
    assert!(!found.is_empty());
    for (code, text) in &found {
        assert_eq!(code, "W0359");
        assert_eq!(text, "lead");
    }
    // The span is the second declaration's name, not the first part's.
    let d = performance_diagnostics(&compile(&src));
    assert!(d[0].span.start as usize > src.find("part lead").unwrap());
}
