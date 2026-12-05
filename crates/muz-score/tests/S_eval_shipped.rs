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
                    src.as_bytes()[..end].iter().filter(|&&b| b == b'\n').count() + 1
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
        // The whole piece, then each part file on its own beside the shared spine.
        targets.extend(mz_files(&dir).into_iter().filter(|p| !p.ends_with("spine.mz")));
        targets.push(dir);
    }
    assert!(targets.len() >= 4, "expected the shipped examples, found {targets:?}");

    let failures: Vec<String> = targets
        .iter()
        .filter_map(|target| {
            let errors = compile_target(target).err()?;
            Some(format!("{}:{}", target.display(), describe(&errors)))
        })
        .collect();
    assert!(failures.is_empty(), "examples that do not compile:\n{}", failures.join("\n"));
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
    assert_eq!(ws.part_performance["p"].gestures.len(), 5);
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
            let name = module.file_name().and_then(|n| n.to_str()).expect("module name");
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
                    ws.loaded_files.iter().any(|f| f.ends_with(format!("{library}/{name}"))),
                    "{library}/{name} was not loaded"
                ),
                Err(errors) => failures.push(format!("{library}/{name}:{}", describe(&errors))),
            }
        }
    }
    assert!(count >= 20, "expected the shipped std and packs modules, found {count}");
    assert!(failures.is_empty(), "modules that do not import:\n{}", failures.join("\n"));
}
