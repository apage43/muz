//! Embeds the shipped library modules (`std/*.mz` and `packs/*.mz` at the repository root) in
//! the compiler, so an installed `mz` resolves `use "std/..."` and `use "packs/..."` with no
//! source tree beside it. See `library.rs`.

use std::{env, fmt::Write as _, fs, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let repo = manifest.join("..").join("..");
    let mut modules: Vec<(String, PathBuf)> = Vec::new();
    for dir in ["std", "packs"] {
        let root = repo.join(dir);
        println!("cargo:rerun-if-changed={}", root.display());
        let entries = fs::read_dir(&root)
            .unwrap_or_else(|e| panic!("cannot read library directory {}: {e}", root.display()));
        for entry in entries {
            let path = entry.expect("library directory entry").path();
            if path.is_file() && path.extension().is_some_and(|e| e == "mz") {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .expect("UTF-8 library file name");
                let path = path.canonicalize().expect("canonical library path");
                modules.push((format!("{dir}/{name}"), path));
            }
        }
    }
    modules.sort();

    // FNV-1a over every module's name and text: the directory the modules are written to is
    // named after it, so two builds with different library texts never share one.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    let mut table = String::from("pub(crate) const EMBEDDED_MODULES: &[(&str, &str)] = &[\n");
    for (rel, path) in &modules {
        let text = fs::read(path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        feed(rel.as_bytes());
        feed(&[0]);
        feed(&(text.len() as u64).to_le_bytes());
        feed(&text);
        writeln!(
            table,
            "    ({rel:?}, include_str!({:?})),",
            path.display().to_string()
        )
        .expect("write table");
    }
    table.push_str("];\n");
    writeln!(
        table,
        "pub(crate) const EMBEDDED_DIGEST: &str = \"{hash:016x}\";"
    )
    .expect("write digest");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR")).join("embedded_library.rs");
    fs::write(&out, table).expect("write embedded library table");
}
