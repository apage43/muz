//! An `mz` with no source tree near it resolves `use "std/..."` and `use "packs/..."` from
//! the library built into the binary.

#![allow(non_snake_case)]

use std::path::{Path, PathBuf};
use std::process::Command;

/// A link to (or copy of) the `mz` binary deeper than the executable-ancestor search reaches,
/// so no `std/` beside the build is found from it.
fn detached_mz(scratch: &Path) -> PathBuf {
    let mut dir = scratch.to_path_buf();
    for level in ["a", "b", "c", "d", "e", "f", "g"] {
        dir.push(level);
    }
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("mz");
    let _ = std::fs::remove_file(&exe);
    if std::fs::hard_link(env!("CARGO_BIN_EXE_mz"), &exe).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_mz"), &exe).unwrap();
    }
    exe
}

const PIECE: &str = r#"piece detached
use "std/mix.mz" as mix
use "std/piano.mz" as piano
meter 4/4
tempo 120bpm
form a:1

part lead in a : Poly {
  score { | c4:q e4:q g4:q c5:q | }
}

track lead_trk = lead -> synth.studio() -> master @ mix.track_headroom_db
"#;

#[test]
fn X_cli_a_detached_binary_compiles_std_imports_from_its_built_in_library() {
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("X_cli_std_embedded_{}", std::process::id()));
    let mz = detached_mz(&scratch);
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("piece.mz"), PIECE).unwrap();
    let home = project.path().join(".home");
    let cache = project.path().join(".xdg/cache");
    let run = |args: &[&str]| {
        let out = Command::new(&mz)
            .args(args)
            .current_dir(project.path())
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", &cache)
            .env("XDG_DATA_HOME", project.path().join(".xdg/data"))
            .env("XDG_CONFIG_HOME", project.path().join(".xdg/config"))
            .env("XDG_RUNTIME_DIR", project.path().join(".xdg/run"))
            .env_remove("MZ_STD_DIR")
            .env_remove("MZ_PROFILE")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let (ok, stdout, stderr) = run(&["check", "piece.mz"]);
    assert!(ok, "{stdout}\n{stderr}");

    let (ok, stdout, stderr) = run(&["eval", "piece.mz", "--json"]);
    assert!(ok, "{stdout}\n{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let loaded: Vec<String> = json["loaded_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_owned())
        .collect();
    let library = cache.join("mz").join("library");
    // std/piano.mz imports std/voicings.mz, which imports std/gestures.mz.
    for module in [
        "std/mix.mz",
        "std/piano.mz",
        "std/voicings.mz",
        "std/gestures.mz",
    ] {
        let path = loaded
            .iter()
            .find(|p| p.ends_with(module))
            .unwrap_or_else(|| panic!("{module} not loaded: {loaded:?}"));
        assert!(
            Path::new(path).starts_with(&library),
            "{module} came from {path}, not the built-in library"
        );
        assert!(
            json["membership"]["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == *path
                    && f["role"] == "embedded_library"
                    && !f["imported_by"].as_array().unwrap().is_empty())
        );
        let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(module);
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            std::fs::read_to_string(shipped).unwrap()
        );
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
