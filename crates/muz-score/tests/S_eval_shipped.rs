//! Every shipped `.mz` file compiles under the strict evaluator: each example
//! (single files, directories and their part files), and every `std/` and
//! `packs/` module when imported.
#![allow(non_snake_case)]

use muz_score::compile_target;
use muz_types::Diagnostic;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn mz_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "mz"))
        .collect();
    files.sort();
    files
}

/// `file:line: code message` for each diagnostic, so a failure names its source line.
fn describe(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .map(|d| {
            let line = std::fs::read_to_string(&d.file)
                .map(|src| {
                    let end = (d.span.start as usize).min(src.len());
                    src.as_bytes()[..end]
                        .iter()
                        .filter(|&&b| b == b'\n')
                        .count()
                        + 1
                })
                .unwrap_or(0);
            format!("\n  {}:{line}: {} {}", d.file, d.code, d.message)
        })
        .collect()
}

#[test]
fn every_example_compiles() {
    let examples = repo_root().join("examples");
    let mut targets = mz_files(&examples);
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&examples)
        .expect("examples directory")
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        // A multi-file piece directory (carrying `spine.mz`) is compiled both
        // as a whole directory and per part file; a collection directory of
        // standalone pieces (such as `examples/strings/`) is compiled per file.
        let is_multi_file_piece = dir.join("spine.mz").is_file();
        targets.extend(
            mz_files(&dir)
                .into_iter()
                .filter(|p| !p.ends_with("spine.mz")),
        );
        if is_multi_file_piece {
            targets.push(dir);
        }
    }
    assert!(
        targets.len() >= 4,
        "expected the shipped examples, found {targets:?}"
    );

    let failures: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            let errors = compile_target(target).err()?;
            Some(format!("{}:{}", target.display(), describe(&errors)))
        })
        .collect();
    assert!(
        failures.is_empty(),
        "examples that do not compile:\n{}",
        failures.join("\n")
    );
}

/// The `with` preset helpers of `std/perform.mz` and `std/vocals.mz` only run
/// when a piece calls them, so importing the module does not exercise them.
#[test]
fn std_modifier_presets_evaluate_to_modifiers() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let piece = tmp.path().join("presets.mz");
    let presets = [
        "perf.humanize_tight()",
        "perf.humanize_live()",
        "perf.pocket_groove()",
        "perf.groove_swing()",
        "perf.strum_down()",
        "perf.strum_up()",
        "perf.legato_feel()",
        "perf.accent_meter()",
        "vox.vibrato_intimate()",
        "vox.vibrato_warm_lead()",
        "vox.vibrato_soaring()",
    ];
    let body: String = presets
        .iter()
        .enumerate()
        .map(|(i, call)| format!("let m{i} = note(c4, 1beats).with({call})\n"))
        .collect();
    std::fs::write(
        &piece,
        format!(
            "piece presets\nuse \"std/perform.mz\" as perf\nuse \"std/vocals.mz\" as vox\ntempo 120bpm\nmeter 4/4\nform a:1\n\
             {body}part p in a {{\n  score {{ | c4:w | }}\n}}\ntrack t = p -> synth.studio() -> master\n"
        ),
    )
    .expect("write piece");
    if let Err(errors) = compile_target(&piece) {
        panic!("std presets do not evaluate:{}", describe(&errors));
    }
}

/// `arpeggiate`, `pedal` and `max_simultaneous` read `group_by` as a list of
/// groups. When it returned a record they produced MIDI-0 notes, a single
/// pedal-up event and a vacuous `true`.
#[test]
fn std_functions_built_on_group_by_work() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let piece = tmp.path().join("groups.mz");
    std::fs::write(
        &piece,
        "piece groups\nuse \"std/patterns.mz\" as pat\nuse \"std/piano.mz\" as piano\n\
         use \"std/checks.mz\" as chk\ntempo 120bpm\nmeter 4/4\nform a:1\n\
         let ch = seq([chord([c4, e4, g4, b4], 2beats), chord([d4, f4, a4, c5], 2beats)])\n\
         let arp = pat.arpeggiate(ch, [0, 2, 1, 3], 0.5beats)\n\
         check len(notes(arp)) == 8\n\
         check map(notes(arp), fn(n) => n.pitch) == [60, 67, 64, 71, 62, 69, 65, 72]\n\
         check map(notes(arp), fn(n) => n.at) == map(range(8), fn(i) => i * 0.5beats)\n\
         check !chk.max_simultaneous(ch, 1)\ncheck chk.max_simultaneous(ch, 4)\n\
         let ped = piano.pedal(ch)\n\
         part p = stack([arp, ped])\ntrack t = p -> synth.studio() -> master\n",
    )
    .expect("write piece");
    let ws = match compile_target(&piece) {
        Ok(ws) => ws,
        Err(errors) => panic!("std group_by users fail:{}", describe(&errors)),
    };
    assert_eq!(ws.check_assertions.len(), 5);
    // A pedal lift and catch on each of the two chord changes, then the final lift.
    assert_eq!(ws.parts["p"].performance.gestures.len(), 5);
}

/// A sample argument for a required parameter, from its type annotation or,
/// for the common pattern-taking helpers, its name. `None` when no sensible
/// sample exists, in which case the function is not probed.
fn sample_argument(param: &muz_syntax::ParamDecl) -> Option<&'static str> {
    if let Some(ty) = &param.ty {
        return match ty.name.as_str() {
            "Pattern" => Some("__probe_pattern"),
            "Int" => Some("2"),
            "Db" => Some("-6dB"),
            // `Time` is a duration in seconds, as for patch parameters.
            "Time" => Some("7ms"),
            "Bpm" => Some("120bpm"),
            "Freq" => Some("440Hz"),
            "Ratio" => Some("50%"),
            _ => None,
        };
    }
    match param.name.name.as_str() {
        "pattern" | "p" | "pat" | "motif" | "mel" | "melody" | "phrase" | "line" | "ch"
        | "chords" => Some("__probe_pattern"),
        "harmony" => Some("__probe_pattern"),
        "syllables" => Some("[\"la\", \"~\", \"di\"]"),
        "base_curve" => Some("-6dB"),
        "windows" => Some("[[1beats, 2beats], { start: 4beats, end: 6beats }]"),
        "low_midi" => Some("48"),
        "high_midi" => Some("84"),
        "max_beats" | "expected_beats" => Some("4beats"),
        _ => None,
    }
}

/// Calls every `fn` and `patch` of every `std/` and `packs/` module that can be
/// called with its defaults (or with a sample pattern for its pattern
/// parameter). Importing a module evaluates none of its function bodies, so
/// without this a body that relied on the old lenient evaluator (reading a
/// field of a non-record, calling a misspelled builtin) would only fail in a
/// user's piece.
#[test]
fn every_std_and_packs_function_evaluates_with_sample_arguments() {
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut failures = Vec::new();
    let mut probed = 0;
    for library in ["std", "packs"] {
        for module in mz_files(&root.join(library)) {
            let name = module
                .file_name()
                .and_then(|n| n.to_str())
                .expect("module name");
            let src = std::fs::read_to_string(&module).expect("read module");
            let parsed = muz_syntax::parse(name, &src);
            let mut calls = Vec::new();
            for item in &parsed.file.items {
                let (fn_name, params) = match item {
                    muz_syntax::Item::Fn(f) => (&f.name.name, &f.params),
                    muz_syntax::Item::Patch(p) => (&p.name.name, &p.params),
                    _ => continue,
                };
                if fn_name.starts_with('_') {
                    continue;
                }
                let args: Option<Vec<&str>> = params
                    .iter()
                    .filter(|p| p.default.is_none())
                    .map(sample_argument)
                    .collect();
                if let Some(args) = args {
                    calls.push(format!("lib.{fn_name}({})", args.join(", ")));
                }
            }
            if calls.is_empty() {
                continue;
            }
            probed += calls.len();
            let lets: String = calls
                .iter()
                .enumerate()
                .map(|(i, call)| format!("let probe_{i} = {call}\n"))
                .collect();
            let piece = tmp.path().join(format!("calls_{library}_{name}"));
            std::fs::write(
                &piece,
                format!(
                    "piece call_probe\nuse \"{library}/{name}\" as lib\ntempo 120bpm\nmeter 4/4\nkey C major\n\
                     form a:2\nharmony a = | Cmaj7 | G7 |\n\
                     let __probe_pattern = seq([chord([c4, e4, g4], 1beats), note(d4, 1beats), note(e4, 2beats)])\n\
                     {lets}part p in a {{\n  score {{ | c4:w | c4:w | }}\n}}\n\
                     track t = p -> synth.studio() -> master\n"
                ),
            )
            .expect("write probe piece");
            if let Err(errors) = compile_target(&piece) {
                let src = std::fs::read_to_string(&piece).unwrap_or_default();
                for d in errors {
                    let line = src[..(d.span.start as usize).min(src.len())]
                        .matches('\n')
                        .count();
                    let call = src.lines().nth(line).unwrap_or("");
                    failures.push(format!(
                        "{library}/{name}: `{call}`: {} {}",
                        d.code, d.message
                    ));
                }
            }
        }
    }
    assert!(
        probed >= 200,
        "expected to probe the shipped library, probed {probed}"
    );
    assert!(
        failures.is_empty(),
        "library functions that fail:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_std_and_packs_module_imports() {
    let root = repo_root();
    let tmp = tempfile::tempdir().expect("temp dir");
    let mut failures = Vec::new();
    let mut count = 0;
    for library in ["std", "packs"] {
        for module in mz_files(&root.join(library)) {
            count += 1;
            let name = module
                .file_name()
                .and_then(|n| n.to_str())
                .expect("module name");
            let piece = tmp.path().join(format!("import_{library}_{name}"));
            std::fs::write(
                &piece,
                format!(
                    "piece import_probe\nuse \"{library}/{name}\" as lib\ntempo 120bpm\nmeter 4/4\nform a:1\n\
                     part p in a {{\n  score {{ | c4:w | }}\n}}\ntrack t = p -> synth.studio() -> master\n"
                ),
            )
            .expect("write probe piece");
            match compile_target(&piece) {
                Ok(ws) => assert!(
                    ws.source
                        .loaded_files
                        .iter()
                        .any(|f| f.ends_with(format!("{library}/{name}"))),
                    "{library}/{name} was not loaded"
                ),
                Err(errors) => failures.push(format!("{library}/{name}:{}", describe(&errors))),
            }
        }
    }
    assert!(
        count >= 20,
        "expected the shipped std and packs modules, found {count}"
    );
    assert!(
        failures.is_empty(),
        "modules that do not import:\n{}",
        failures.join("\n")
    );
}
