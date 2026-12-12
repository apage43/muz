//! Pure `.mz` functions in `with` position: lowered to the same VM code as the built-ins,
//! or refused with a diagnostic naming the reason.
#![allow(non_snake_case)]

use muz_perform::{PerformError, PerformedPart, lower_part_performed};
use muz_score::perform_fn::FnFault;
use muz_score::{CompiledWorkspace, PerformModifier, compile_source_str};

const HEAD: &str = "piece user_fn\nmeter 4/4\ntempo 120bpm\nform a:1\n";

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("piece.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn perform(ws: &CompiledWorkspace, part: &str) -> Result<PerformedPart, PerformError> {
    lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        &ws.topology.spine,
    )
}

/// `(pitch, onset ms, release ms, velocity)` of every tone, by onset then pitch.
fn sounding(part: &PerformedPart) -> Vec<(f64, f64, f64, f32)> {
    let ms = |s: f64| (s * 1e6).round() / 1e3;
    let mut out: Vec<_> = part
        .tones
        .iter()
        .map(|t| (t.pitch_midi, ms(t.onset.0), ms(t.release.0), t.velocity))
        .collect();
    out.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0)));
    out
}

/// A part `lead` playing `c4 d4 e4 f4` in quarters with the clause `with`.
fn lead(defs: &str, with: &str) -> String {
    format!(
        "{HEAD}{defs}\npart lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n  with {with}\n}}\n"
    )
}

/// The diagnostics compiling `src` gives, as `(code, spanned text)`.
fn diagnostics(src: &str) -> Vec<(String, String)> {
    let errors = compile_source_str("piece.mz", src).unwrap_err();
    errors
        .iter()
        .map(|d| {
            let span = d.span;
            (
                d.code.to_string(),
                src[span.start as usize..span.end as usize].to_owned(),
            )
        })
        .collect()
}

#[test]
fn W_vm_a_pure_function_accents_downbeats() {
    let defs = "fn accent(n) {\n  let scale = if n.in_bar == 0beats { 1.25 } else { 0.5 }\n  { velocity: clamp(n.velocity * scale, 0.0, 1.0) }\n}";
    let ws = compile(&lead(defs, "accent"));
    assert!(matches!(
        ws.parts["lead"].performance.scopes[0].modifiers[..],
        [PerformModifier::Function(_)]
    ));
    let unaccented =
        format!("{HEAD}part lead in a : Poly {{\n  score {{ | c4:q d4:q e4:q f4:q | }}\n}}\n");
    let plain = sounding(&perform(&compile(&unaccented), "lead").unwrap());
    let accented = sounding(&perform(&ws, "lead").unwrap());
    let v = plain[0].3;
    assert_eq!(
        accented.iter().map(|t| t.3).collect::<Vec<_>>(),
        [
            (f64::from(v) * 1.25).min(1.0) as f32,
            (f64::from(v) * 0.5) as f32,
            (f64::from(v) * 0.5) as f32,
            (f64::from(v) * 0.5) as f32,
        ]
    );
    // Timing and pitch are untouched.
    for (a, p) in accented.iter().zip(&plain) {
        assert_eq!((a.0, a.1, a.2), (p.0, p.1, p.2));
    }
}

#[test]
fn W_vm_a_function_reads_its_neighbours_at_a_fixed_distance() {
    // Each note is held to the next one's onset; the last is left alone. The `if` keeps
    // the read of `notes[i + 1]` to the notes that have one.
    let defs = "fn legato(n, i, notes) = if i + 1 < len(notes) { { release: notes[i + 1].onset } } else { n }";
    let ws = compile(&format!(
        "{HEAD}{defs}\npart lead in a : Poly {{\n  score {{ | c4:e r:e d4:e r:e e4:q f4:e r:e | }}\n  with legato\n}}\n"
    ));
    let tones = sounding(&perform(&ws, "lead").unwrap());
    assert_eq!(
        tones.iter().map(|t| (t.1, t.2)).collect::<Vec<_>>(),
        [
            (0.0, 500.0),
            (500.0, 1000.0),
            (1000.0, 1500.0),
            (1500.0, 1730.0)
        ]
    );
    // An anonymous function, and a factory that returns one, are lowered the same way.
    let anon = compile(&lead("", "fn(n) => { pitch: n.pitch + 12 }"));
    let factory = compile(&lead(
        "fn transpose(by) = fn(n) => { pitch: n.pitch + by }",
        "transpose(12)",
    ));
    let up = |ws: &CompiledWorkspace| {
        sounding(&perform(ws, "lead").unwrap())
            .iter()
            .map(|t| t.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(up(&anon), [72.0, 74.0, 76.0, 77.0]);
    assert_eq!(up(&factory), up(&anon));
}

#[test]
fn W_vm_a_function_on_a_pattern_value_performs_its_own_notes() {
    let src = format!(
        "{HEAD}fn late(n) = {{ onset: n.onset + 10ms, release: n.release + 10ms }}\npart g in a : Poly = stack([seq([note(C4, 1beats)]).with(late), seq([note(E4, 1beats)])])\n"
    );
    let ws = compile(&src);
    let tones = sounding(&perform(&ws, "g").unwrap());
    assert_eq!(
        tones.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(),
        [(64.0, 0.0), (60.0, 10.0)]
    );
}

#[test]
fn W_vm_a_function_that_cannot_run_per_note_names_the_reason() {
    let cases: &[(&str, &str, &str, &str)] = &[
        // Not pure.
        (
            "fn loud(n) {\n  warn(\"loud\")\n  { velocity: 1.0 }\n}",
            "loud",
            "E0552",
            "loud",
        ),
        // Too many parameters.
        ("fn f(n, i, notes, extra) = n", "f", "E0552", "f"),
        // A neighbour at no fixed distance.
        (
            "fn f(n, i, notes) = { velocity: notes[floor(n.velocity * 4.0)].velocity }",
            "f",
            "E0553",
            "notes[floor(n.velocity * 4.0)]",
        ),
        // Further than the radius.
        (
            "fn f(n, i, notes) = { velocity: notes[i + 9].velocity }",
            "f",
            "E0553",
            "notes[i + 9]",
        ),
        // Not a note change.
        ("fn f(n) = n.velocity * 2.0", "f", "E0554", "f"),
        // A field that cannot change.
        ("fn f(n) = { at: n.at + 1beats }", "f", "E0554", "f"),
        // A field notes do not have.
        ("fn f(n) = { volume: 0.5 }", "f", "E0554", "f"),
        // A field in the wrong unit.
        ("fn f(n) = { onset: n.in_bar }", "f", "E0554", "f"),
    ];
    for &(defs, with, code, text) in cases {
        let src = lead(defs, with);
        assert_eq!(
            diagnostics(&src),
            [(code.to_owned(), text.to_owned())],
            "{defs}"
        );
    }
}

#[test]
fn W_vm_a_function_that_faults_on_a_note_stops_the_performance() {
    // Division by the note's own position, zero on the downbeat.
    let src = lead(
        "fn f(n) = { velocity: clamp(1beats / n.in_bar * 0.1, 0.0, 1.0) }",
        "f",
    );
    let ws = compile(&src);
    let err = perform(&ws, "lead").unwrap_err();
    assert_eq!(err.code(), "E0555");
    // `mz check` points at the `with` item.
    let found = muz_perform::performance_diagnostics(&ws);
    assert_eq!(found.len(), 1, "{found:#?}");
    let span = found[0].span;
    assert_eq!(
        (
            found[0].code.as_str(),
            &src[span.start as usize..span.end as usize]
        ),
        ("E0555", "f")
    );
    assert!(
        matches!(
            err.cause(),
            PerformError::Fault {
                fault: FnFault::DivisionByZero,
                ..
            }
        ),
        "{err:?}"
    );
    // A velocity outside 0..=1.
    let ws = compile(&lead("fn f(n) = { velocity: n.velocity * 4.0 }", "f"));
    let err = perform(&ws, "lead").unwrap_err();
    assert!(
        matches!(
            err.cause(),
            PerformError::Fault {
                fault: FnFault::VelocityRange,
                ..
            }
        ),
        "{err:?}"
    );
    // A guarded read is fine where the guard holds, and faults where it does not.
    let ws = compile(&lead(
        "fn f(n, i, notes) = { velocity: notes[i + 1].velocity }",
        "f",
    ));
    let err = perform(&ws, "lead").unwrap_err();
    assert!(
        matches!(
            err.cause(),
            PerformError::Fault {
                fault: FnFault::MissingNote(1),
                ..
            }
        ),
        "{err:?}"
    );
}

#[test]
fn W_vm_the_lowering_limits_are_the_vm_limits() {
    use muz_score::perform_fn::{MAX_PERFORM_RADIUS, PERFORM_REGISTERS};
    assert_eq!(MAX_PERFORM_RADIUS, muz_perform::MAX_RADIUS);
    assert_eq!(PERFORM_REGISTERS, muz_perform::REGISTERS);
}

#[test]
fn W_vm_functions_in_a_with_list_are_lowered_item_by_item() {
    let defs = "fn up(n) = { pitch: n.pitch + 12 }\nlet both = [up, displace(10ms)]";
    let ws = compile(&lead(defs, "both"));
    let tones = sounding(&perform(&ws, "lead").unwrap());
    assert_eq!(
        tones.iter().map(|t| (t.0, t.1)).collect::<Vec<_>>(),
        [(72.0, 10.0), (74.0, 510.0), (76.0, 1010.0), (77.0, 1510.0)]
    );
}

#[test]
fn modifier_math_checks_the_units_of_note_fields_and_captured_values() {
    let ws = compile(&lead("fn late(n) = { onset: n.onset + 1 / 100Hz }", "late"));
    assert_eq!(sounding(&perform(&ws, "lead").unwrap())[0].1, 10.0);
    for expr in ["n.onset + 1", "min(n.onset, 0)", "n.onset + 1Hz"] {
        let src = lead(&format!("fn late(n) = {{ onset: {expr} }}"), "late");
        assert!(
            diagnostics(&src).iter().any(|(code, _)| code == "E0342"),
            "{expr}"
        );
    }
}
