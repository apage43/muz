//! Type annotations must name a type: `let x: Bogus = 5` used to be read as
//! "any type" and pass.
#![allow(non_snake_case)]

use muz_sema::QueryDb;

fn type_errors(src: &str) -> Vec<String> {
    QueryDb::check_source_once("types.mz", src)
        .diagnostics
        .iter()
        .filter(|d| d.code == "E0250")
        .map(|d| format!("{} @{}..{}", d.message, d.span.start, d.span.end))
        .collect()
}

#[test]
fn an_unknown_type_name_is_an_error_in_every_annotation_position() {
    for src in [
        "let x: Bogus = 5\n",
        "fn f(x: Bogus) = x\n",
        "fn f(x) : Bogus = x\n",
        "fn f() {\n  let y: Bogus = 2\n  y\n}\n",
        "let g = fn(x: Bogus) => x\n",
        "patch p(cutoff: Bogus = 1kHz) : Instrument {\n  node o = osc.sine(note.freq)\n  out stereo(o)\n}\n",
    ] {
        let errors = type_errors(src);
        assert_eq!(errors.len(), 1, "{src}: {errors:?}");
        assert!(errors[0].contains("unknown type `Bogus`"), "{errors:?}");
    }
}

#[test]
fn a_misspelled_type_name_suggests_the_nearest_types() {
    let errors = type_errors("let f: Frq = 440Hz\n");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("did you mean `Freq`"), "{errors:?}");
    let src = "let p: Instrumnt = synth.studio()\n";
    let errors = type_errors(src);
    assert!(errors[0].contains("`Instrument`"), "{errors:?}");
    // The span covers the type name.
    let start = src.find("Instrumnt").unwrap();
    assert!(
        errors[0].ends_with(&format!("@{start}..{}", start + "Instrumnt".len())),
        "{errors:?}"
    );
}

#[test]
fn every_documented_type_name_is_accepted() {
    for ty in [
        "Freq",
        "Time",
        "Db",
        "Ratio",
        "Int",
        "Float",
        "Semitones",
        "Bpm",
        "Pitch",
        "Bool",
        "String",
        "Pattern",
        "Curve",
        "Instrument",
        "Fx",
        "Device",
        "Modifier",
        "List",
        "Record",
        "Fn",
        "Beats",
        "Seconds",
        "Any",
    ] {
        assert!(
            type_errors(&format!("fn f(x: {ty}) = x\n")).is_empty(),
            "{ty}"
        );
    }
}
