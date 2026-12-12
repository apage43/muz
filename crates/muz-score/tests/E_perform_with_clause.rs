//! `with` clauses and `automate` values: a mistake is a diagnostic at the item, never a
//! silent default, clamp or skip.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, PerformModifier, compile_source_str, compile_target};
use muz_types::{Diagnostic, DiagnosticSeverity, ScoreTick, TickSpan};

/// Section `a` occurs twice, so a part declared `in a` is lowered twice.
const HEAD: &str = "piece with_demo\nmeter 4/4\ntempo 120bpm\nform a:1 a:1 b:1\n";

fn part_with(with: &str) -> String {
    format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\n"
    )
}

/// `(code, message, source text under the span)` of every error.
fn errors(src: &str) -> Vec<(String, String, String)> {
    let diagnostics: Vec<Diagnostic> = match compile_source_str("with_demo.mz", src) {
        Ok(_) => Vec::new(),
        Err(d) => d,
    };
    diagnostics
        .iter()
        .map(|d| {
            assert_eq!(d.severity, DiagnosticSeverity::Error);
            let at = &src[d.span.start as usize..d.span.end as usize];
            (d.code.to_string(), d.message.clone(), at.to_owned())
        })
        .collect()
}

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("with_demo.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

/// The single error a `with` clause raises: its code and the item it points at.
fn with_error(with: &str) -> (String, String) {
    let found = errors(&part_with(with));
    assert_eq!(found.len(), 1, "one error, once: {found:#?}");
    (found[0].0.clone(), found[0].2.clone())
}

#[test]
fn a_with_item_that_is_not_a_modifier_is_an_error() {
    assert_eq!(with_error("swing(62%), 42"), ("E0353".into(), "42".into()));
    assert_eq!(
        with_error("swing(62%), \"loud\""),
        ("E0353".into(), "\"loud\"".into())
    );
    // A record is a set of vocal synthesis options; any other key is a mistake.
    assert_eq!(
        with_error("{ no_such_option: 1 }"),
        ("E0356".into(), "{ no_such_option: 1 }".into())
    );
}

#[test]
fn modifier_arguments_are_checked_by_name_count_and_unit() {
    let item = |text: &str| text.to_owned();
    assert_eq!(
        with_error("humanize(tmie = 30ms)"),
        ("E0323".into(), item("humanize(tmie = 30ms)"))
    );
    assert_eq!(
        with_error("humanize(time = 3ms, time = 4ms)"),
        ("E0324".into(), item("time = 4ms"))
    );
    assert_eq!(
        with_error("humanize(3ms, time = 4ms)"),
        ("E0324".into(), item("humanize(3ms, time = 4ms)"))
    );
    assert_eq!(
        with_error("swing(62%, 0.5beats, 3)"),
        ("E0325".into(), item("swing(62%, 0.5beats, 3)"))
    );
    // Beats must not leak into a time as raw ticks, nor a level into a ratio.
    assert_eq!(
        with_error("displace(0.5beats)"),
        ("E0346".into(), item("displace(0.5beats)"))
    );
    assert_eq!(
        with_error("humanize(time = 3ms, vel = -6dB)"),
        ("E0346".into(), item("humanize(time = 3ms, vel = -6dB)"))
    );
    assert_eq!(
        with_error("humanize(time = \"tight\")"),
        ("E0327".into(), item("humanize(time = \"tight\")"))
    );
    assert_eq!(with_error("roll(2.5)"), ("E0347".into(), item("roll(2.5)")));
    assert_eq!(
        with_error("strum(\"sideways\", 4ms)"),
        ("E0327".into(), item("strum(\"sideways\", 4ms)"))
    );
    // An unknown name, as a modifier or as an argument, is never dropped or defaulted.
    // Which error it is depends on how the evaluator reads unknown names.
    let (code, at) = with_error("swing(62%), bogus_modifier(3)");
    assert_eq!(code, "E0321");
    assert_eq!(at, "bogus_modifier(3)");
    // The evaluator points at the innermost failure: the unbound name itself.
    let (code, at) = with_error("humanize(time = nosuchname)");
    assert_eq!(code, "E0320");
    assert_eq!(at, "nosuchname");
}

#[test]
fn out_of_range_values_are_errors_not_clamps() {
    for with in [
        "swing(162%)",
        "humanize(time = -5ms)",
        "humanize(seed = -3)",
        "roll(1)",
        "gate(300%)",
        "pedal(cc = 200)",
        "pedal(level = 150%)",
        "rubato(20ms, 0beats)",
    ] {
        let found = errors(&part_with(with));
        assert_eq!(found.len(), 1, "`{with}`: {found:#?}");
        assert_eq!(found[0].0, "E0347", "`{with}`: {found:#?}");
    }
    // Not finite: this used to switch off every timing modifier of the part.
    let found = errors(&part_with("displace(exp(1000))"));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0335", "{found:#?}");
    let (_, message, _) = errors(&part_with("swing(162%)")).remove(0);
    assert_eq!(
        message,
        "`swing` `ratio` must be between 0 and 1, found 1.62"
    );
}

#[test]
fn well_formed_clauses_still_compile() {
    let ws = compile(&part_with(
        "strum(down 4ms), gate(78%), humanize(time = 6ms, vel = 8%, seed = 3), swing(60%, 0.5beats), groove([0ms, 12ms], [100%, 90%], 0.5), pocket(-4ms), rubato(20ms, 8beats), flam(25ms, 50%), roll(3, 0.6, 1.0), dynamics(0.7, 1.0), pedal(gap = 30ms, level = 80%, cc = 64), releases(offset = 12st, velocity = 0.4, dur = 50ms), vibrato(rate = 5.4Hz, depth = 32c, delay = 220ms), slur(20ms), accent_bar_start(12%)",
    ));
    let scopes = &ws.parts["lead"].performance.scopes;
    assert_eq!(scopes[0].modifiers.len(), 15);
    assert!(scopes[0].modifiers.contains(&PerformModifier::Vibrato {
        rate_hz: 5.4,
        depth_cents: 32.0,
        delay_s: 0.22
    }));
    assert!(scopes[0].modifiers.contains(&PerformModifier::Swing {
        ratio: 0.6,
        grid_beats: 0.5,
        anchor: muz_score::SwingAnchor::Bar,
        phase_beats: 0.0,
    }));
}

#[test]
fn a_built_in_modifier_name_wins_in_with_position() {
    // A library that defines pattern helpers under the same names is in scope.
    let src = format!(
        "{HEAD}fn flam(pattern, spread = 0.04beats, grace = 0.5) = pattern\nfn roll(pattern, step = 0.25beats) = pattern\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with flam(30ms), roll(2)\n}}\n"
    );
    let ws = compile(&src);
    assert_eq!(
        ws.parts["lead"].performance.scopes[0].modifiers,
        vec![
            PerformModifier::Flam {
                grace_offset_s: 0.03,
                velocity_scale: 0.55
            },
            PerformModifier::Roll {
                subdivisions: 2,
                start_vel_scale: 0.5,
                end_vel_scale: 1.0
            },
        ]
    );
    // A helper under its own name still returns a modifier through ordinary evaluation.
    let src = format!(
        "{HEAD}fn tight() = humanize(time = 3ms, vel = 4%)\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with tight()\n}}\n"
    );
    assert_eq!(
        compile(&src).parts["lead"].performance.scopes[0]
            .modifiers
            .len(),
        1
    );
}

#[test]
fn a_pattern_with_call_rejects_what_is_not_a_modifier() {
    let src = format!("{HEAD}part lead in a : Poly = seq([note(C4, 1beats)]).with(42)\n");
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].1.contains("expects a modifier"), "{found:#?}");

    let src = format!("{HEAD}part lead in a : Poly = seq([note(C4, 1beats)]).with(swing(162%))\n");
    let found = errors(&src);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].1.contains("`swing` `ratio`"), "{found:#?}");
}

#[test]
fn each_clause_is_scoped_to_its_declaration_and_occurrence() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with humanize(time = 6ms, vel = 8%)\n}}\npart lead in b : Poly {{\n  score {{ | g4:h a4:h | }}\n  with swing(60%)\n}}\noverride a#2 / lead [bars 1..2] {{\n  score {{ | c5:h d5:h | }}\n  with pocket(5ms)\n}}\n"
    );
    let ws = compile(&src);
    let perf = &ws.parts["lead"].performance;
    assert!(
        perf.modifiers.is_empty(),
        "nothing applies to the whole part"
    );
    let bar = 4 * muz_types::CANONICAL_PPQ;
    let span = |from: i64, to: i64| TickSpan {
        start: ScoreTick(from * bar),
        end: ScoreTick(to * bar),
    };
    let summary: Vec<(TickSpan, usize, &'static str)> = perf
        .scopes
        .iter()
        .map(|s| {
            assert_eq!(s.modifiers.len(), 1);
            (s.span, s.tones.len(), s.modifiers[0].name())
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (span(0, 1), 4, "humanize"),
            (span(1, 2), 4, "humanize"),
            (span(2, 3), 2, "swing"),
            (span(1, 2), 2, "displace"),
        ]
    );
    // No tone is claimed by two clauses, and the override's tones are its own.
    let tones = &ws.parts["lead"].score.events;
    assert_eq!(tones.len(), 4 + 2 + 2);
    assert_eq!(perf.all_modifiers().count(), 4);
}

#[test]
fn a_part_used_as_a_pattern_carries_its_clause_once_as_written() {
    // `lead` is lowered once per occurrence of `a`; `echo` reuses it as a pattern value.
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with displace(5ms), displace(5ms)\n}}\npart echo : Poly = lead\n"
    );
    let ws = compile(&src);
    let echo = &ws.parts["echo"].performance;
    // One scope per occurrence of `lead`, as `lead` itself performs it, each reaching only
    // the notes of that occurrence and reported at `lead`'s clause.
    assert_eq!(echo.scopes.len(), 2);
    for scope in &echo.scopes {
        assert_eq!(
            scope.modifiers,
            vec![PerformModifier::Displace { offset_s: 0.005 }; 2]
        );
        assert_eq!(scope.tones.len(), 4);
        assert_eq!(scope.parent, None);
        let at = scope.item_spans[0];
        assert_eq!(&src[at.start as usize..at.end as usize], "displace(5ms)");
    }
    assert!(echo.scopes[0].tones.is_disjoint(&echo.scopes[1].tones));
}

#[test]
fn shipped_examples_carry_each_with_clause_once_per_occurrence() {
    for (file, part, humanizes) in [
        ("centrifuge_band.mz", "drums_main", 6),
        ("midnight_arpeggio.mz", "arp", 2),
    ] {
        let path = format!("{}/../../examples/{file}", env!("CARGO_MANIFEST_DIR"));
        let ws = compile_target(std::path::Path::new(&path)).unwrap_or_else(|d| panic!("{d:#?}"));
        let perf = &ws.parts[part].performance;
        assert!(perf.modifiers.is_empty(), "{file}");
        assert_eq!(
            perf.scopes.len(),
            humanizes,
            "{file}: one scope per occurrence"
        );
        for (i, scope) in perf.scopes.iter().enumerate() {
            let count = scope
                .modifiers
                .iter()
                .filter(|m| matches!(m, PerformModifier::Humanize { .. }))
                .count();
            assert_eq!(count, 1, "{file}: scope {i} has one humanize");
            // No two scopes share a tone, so nothing is humanized twice.
            for other in &perf.scopes[i + 1..] {
                assert!(scope.tones.is_disjoint(&other.tones), "{file}");
            }
        }
    }
}

const TRACK: &str = "part lead in a : Poly {\n  score { | c4:w | }\n}\ntrack t = lead -> synth.studio() -> master\n";

fn automate(line: &str) -> String {
    format!("{HEAD}{TRACK}{line}\n")
}

#[test]
fn automation_ramp_shapes_lower_to_breakpoints() {
    let bar = 4 * muz_types::CANONICAL_PPQ;
    let lowered = |shape: &str| {
        let ws = compile(&automate(&format!(
            "automate t.instrument.cutoff_hz in a#1 [bars 1..2]: 200Hz -> 1kHz {shape}"
        )));
        let a = ws.topology.automations[0].clone();
        assert_eq!((a.from_value, a.to_value), (200.0, 1000.0));
        (a.smooth, a.waypoints)
    };
    let ramp = vec![(ScoreTick(0), 200.0, true), (ScoreTick(bar), 1000.0, true)];
    assert_eq!(lowered("linear"), (false, ramp.clone()));
    assert_eq!(lowered(""), (false, ramp.clone()));
    assert_eq!(lowered("smooth"), (true, ramp));
    assert_eq!(
        lowered("step"),
        (
            false,
            vec![
                (ScoreTick(0), 200.0, false),
                (ScoreTick(bar), 1000.0, false)
            ]
        )
    );
}

#[test]
fn an_undefined_or_empty_automation_curve_is_an_error() {
    let one = |line: &str| {
        let found = errors(&automate(line));
        assert_eq!(found.len(), 1, "`{line}`: {found:#?}");
        (found[0].0.clone(), found[0].2.clone())
    };
    // A misspelled curve function must not pass as "no automation".
    let (code, at) =
        one("automate t.instrument.cutoff_hz = no_such_function([[0, 0.0], [4, -12.0]])");
    assert_eq!(code, "E0321");
    assert_eq!(at, "no_such_function([[0, 0.0], [4, -12.0]])");

    assert_eq!(
        one("automate t.instrument.cutoff_hz = curve([])"),
        ("E0339".into(), "curve([])".into())
    );
    assert_eq!(
        one("automate t.instrument.cutoff_hz = 800Hz"),
        ("E0338".into(), "800Hz".into())
    );
    // A ramp endpoint that is not a number used to fall back to 0 or 1.
    assert_eq!(
        one("fn closed() = \"closed\"\nautomate t.instrument.cutoff_hz: closed() -> 1kHz linear"),
        ("E0327".into(), "closed()".into())
    );
    assert_eq!(
        one("fn pair() = [200Hz, 1kHz]\nautomate t.instrument.cutoff_hz: 200Hz -> pair() smooth"),
        ("E0338".into(), "pair()".into())
    );
}

#[test]
fn a_malformed_curve_is_an_error_not_a_silent_default() {
    let one = |line: &str| {
        let found = errors(&automate(line));
        assert_eq!(found.len(), 1, "`{line}`: {found:#?}");
        (found[0].0.clone(), found[0].1.clone())
    };
    // A misspelled interpolation used to fall back to `linear`.
    let (code, message) =
        one("automate t.instrument.cutoff_hz = curve([[0, 200], [4, 900]], \"smoth\")");
    assert_eq!(code, "E0327");
    assert!(message.contains("interp"), "{message}");
    // A point that is not a pair of numbers used to be skipped or read as zero.
    assert_eq!(
        one("automate t.instrument.cutoff_hz = curve([[0, 200], [4]])").0,
        "E0327"
    );
    assert_eq!(
        one("automate t.instrument.cutoff_hz = curve([[0, 200], [4, \"high\"]])").0,
        "E0327"
    );
    assert_eq!(
        one("automate t.instrument.cutoff_hz = curve([[4, 200], [0, 900]])").0,
        "E0354"
    );
    // Positions are beats; seconds would be read as beats.
    assert_eq!(
        one("automate t.instrument.cutoff_hz = curve([[0s, 200], [2s, 900]])").0,
        "E0346"
    );
    assert_eq!(
        one("automate t.instrument.cutoff_hz in a [bars 2..2]: 200Hz -> 1kHz").0,
        "E0344"
    );
}

#[test]
fn automation_covers_every_occurrence_or_the_whole_form() {
    let bar = 4 * muz_types::CANONICAL_PPQ;
    let spans = |line: &str| -> Vec<(i64, i64)> {
        compile(&automate(line))
            .topology
            .automations
            .iter()
            .map(|a| (a.span.start.0 / bar, a.span.end.0 / bar))
            .collect()
    };
    // No section: one ramp across the whole three-bar form, not the first section only.
    assert_eq!(
        spans("automate t.instrument.cutoff_hz: 200Hz -> 1kHz"),
        [(0, 3)]
    );
    // A curve in a recurring section runs in each occurrence, like a ramp does.
    assert_eq!(
        spans("automate t.instrument.cutoff_hz in a = curve([[0beats, 200Hz], [2beats, 1kHz]])"),
        [(0, 0), (1, 1)]
    );
    let curve = compile(&automate(
        "automate t.instrument.cutoff_hz in a = curve([[0beats, 200Hz], [2beats, 1kHz]])",
    ));
    let second = &curve.topology.automations[1];
    assert_eq!(second.span.start, ScoreTick(bar));
    assert_eq!(
        second.span.end,
        ScoreTick(bar + 2 * muz_types::CANONICAL_PPQ)
    );
}

#[test]
fn automation_breakpoints_may_lie_past_the_end_of_the_form() {
    // The form is 3 bars (12 beats); the fade ends 4 beats into the tail.
    let ws = compile(&automate(
        "automate t.instrument.cutoff_hz = curve([[0beats, 1kHz], [12beats, 1kHz], [16beats, 200Hz]])",
    ));
    let a = &ws.topology.automations[0];
    assert_eq!(
        a.waypoints.last().unwrap().0,
        ScoreTick(16 * muz_types::CANONICAL_PPQ)
    );
    assert_eq!(a.span.end, ScoreTick(16 * muz_types::CANONICAL_PPQ));
}

#[test]
fn strum_direction_is_a_word_even_when_up_and_down_are_bound() {
    let src = format!(
        "{HEAD}fn up(x) = x\nfn down(x) = x\npart lead in a : Poly {{\n  score {{ | [c4 e4 g4]:w | }}\n  with strum(up 5ms)\n}}\n"
    );
    assert_eq!(
        compile(&src).parts["lead"].performance.scopes[0].modifiers,
        vec![PerformModifier::Strum {
            direction: muz_types::StrumDirection::Up,
            step_s: 0.005
        }]
    );
    // Through a pattern's `.with(...)` the word is read from the syntax as well, so the
    // binding cannot turn it into a strum in the other direction.
    let src = format!(
        "{HEAD}fn up(x) = x\npart lead in a : Poly = chord([C4, E4, G4], 4beats).with(strum(up 5ms))\n"
    );
    assert_eq!(
        compile(&src).parts["lead"].performance.scopes[0].modifiers,
        vec![PerformModifier::Strum {
            direction: muz_types::StrumDirection::Up,
            step_s: 0.005
        }]
    );
}
