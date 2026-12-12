//! Repairs found while verifying `CompileSession`: inputs of a memoised result that its
//! key did not cover.

#![allow(non_snake_case)]

use muz_score::{CompileSession, CompiledWorkspace, compile_source_str};
use muz_types::Diagnostic;

type Outcome = Result<CompiledWorkspace, Vec<Diagnostic>>;

fn shown(r: &Outcome) -> String {
    format!("{r:?}")
}

/// Compiles `versions` in order through one session and checks each against a cold
/// compile.
fn session_matches_cold(versions: &[String]) {
    let mut s = CompileSession::new();
    for (i, src) in versions.iter().enumerate() {
        let warm = s.compile_source_str("repair.mz", src);
        let cold = compile_source_str("repair.mz", src);
        assert_eq!(shown(&warm), shown(&cold), "version {i} differs:\n{src}");
    }
}

const HEAD: &str = "piece repair_probe\n\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:2 b:2\n\n";

#[test]
fn W_query_repair_body_reading_a_part_named_by_a_string() {
    let v = |lead: &str| {
        format!(
            "{HEAD}part lead in a : Poly {{\n  score {{ | {lead} | d4:w | }}\n}}\n\n\
             part echo in b : Poly {{\n  score {{ | #{{transpose(\"lead\", 12st)}} | }}\n}}\n"
        )
    };
    let a = v("c4:w");
    let cold = compile_source_str("repair.mz", &a);
    assert!(cold.is_ok(), "{cold:?}");
    session_matches_cold(&[a, v("e4:w"), v("g4:w")]);
}

#[test]
fn W_query_repair_body_reading_a_part_through_a_string_binding() {
    let v = |lead: &str| {
        format!(
            "{HEAD}let who = \"lead\"\n\n\
             part lead in a : Poly {{\n  score {{ | {lead} | d4:w | }}\n}}\n\n\
             part echo in b : Poly {{\n  score {{ | #{{transpose(who, 7st)}} | }}\n}}\n"
        )
    };
    let a = v("c4:w");
    assert!(compile_source_str("repair.mz", &a).is_ok());
    session_matches_cold(&[a, v("f4:w"), v("a4:w")]);
}

fn pitches(src: &str, part: &str) -> Vec<f64> {
    let ws = compile_source_str("repair.mz", src).unwrap_or_else(|e| panic!("{e:?}"));
    let mut out = Vec::new();
    for ev in &ws.parts[part].score.events {
        let muz_score::ScoreEvent::Voicing { tones, .. } = ev;
        for t in tones {
            if let muz_score::PitchSpec::Midi(m) = t.pitch {
                out.push(m);
            }
        }
    }
    out
}

#[test]
fn W_query_repair_a_later_declaration_reads_the_part_so_far_by_its_name() {
    let src = format!(
        "{HEAD}part lead in a : Poly {{\n  score {{ | c4:w | d4:w | }}\n}}\n\n\
         part lead in b : Poly = transpose(\"lead\", 12st)\n"
    );
    assert_eq!(pitches(&src, "lead"), vec![60.0, 62.0, 72.0, 74.0]);
}

/// The memo hashes the project root; a root whose name is not UTF-8 compiles like a cold
/// compile instead of panicking.
#[cfg(unix)]
#[test]
fn W_query_repair_session_under_a_root_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let base = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let dir = base.join(std::ffi::OsStr::from_bytes(b"W_query_root_\xff"));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("piece.mz");
    let src = format!("{HEAD}part lead in a : Poly {{\n  score {{ | c4:w | d4:w | }}\n}}\n");
    std::fs::write(&file, &src).unwrap();
    let mut s = CompileSession::new();
    let warm = s.compile_target(&file);
    let cold = muz_score::compile_target(&file);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(shown(&warm), shown(&cold));
}
