//! `with` position on the pattern method path, and per-declaration modifier scopes on
//! pattern values.
#![allow(non_snake_case)]

use muz_score::{CompiledWorkspace, PerformModifier, compile_source_str, compile_target};

const HEAD: &str = "piece with_demo\nmeter 4/4\ntempo 120bpm\nform a:1 a:1 b:1\n";

fn compile(src: &str) -> CompiledWorkspace {
    compile_source_str("with_demo.mz", src).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn flam() -> PerformModifier {
    PerformModifier::Flam {
        grace_offset_s: 0.03,
        velocity_scale: 0.55,
    }
}

fn roll() -> PerformModifier {
    PerformModifier::Roll {
        subdivisions: 2,
        start_vel_scale: 0.5,
        end_vel_scale: 1.0,
    }
}

#[test]
fn W_vm_a_built_in_modifier_name_wins_on_the_pattern_method_path() {
    // An imported library defines pattern helpers under the built-in names.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("lib.mz"),
        "fn flam(pattern, spread = 0.04beats, grace = 0.5) = pattern\nfn roll(pattern, step = 0.25beats) = pattern\n",
    )
    .unwrap();
    let piece = dir.path().join("piece.mz");
    std::fs::write(
        &piece,
        format!(
            "{HEAD}use \"lib.mz\"\npart lead in a : Poly = seq([note(C4, 1beats), note(D4, 1beats)]).with(flam(30ms), roll(2))\n"
        ),
    )
    .unwrap();
    let ws = compile_target(&piece).unwrap_or_else(|d| panic!("{d:#?}"));
    assert_eq!(
        ws.parts["lead"].performance.scopes[0].modifiers,
        vec![flam(), roll()]
    );

    // The same with a function of the piece itself.
    let src = format!(
        "{HEAD}fn flam(pattern, spread = 0.04beats) = pattern\npart lead in a : Poly = seq([note(C4, 1beats)]).with(flam(30ms))\n"
    );
    assert_eq!(
        compile(&src).parts["lead"].performance.scopes[0].modifiers,
        vec![flam()]
    );
    // Away from `with` position the binding is still what a call means.
    let src = format!(
        "{HEAD}fn flam(pattern, spread = 0.04beats) = pattern\npart lead in a : Poly = flam(seq([note(C4, 1beats)]))\n"
    );
    assert!(compile(&src).parts["lead"].performance.scopes.is_empty());
}

#[test]
fn W_vm_a_named_argument_to_pattern_with_is_an_error() {
    let src =
        format!("{HEAD}part lead in a : Poly = seq([note(C4, 1beats)]).with(mod = swing(60%))\n");
    let errors = compile_source_str("with_demo.mz", &src).unwrap_err();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].code, "E0323", "{errors:#?}");
}
