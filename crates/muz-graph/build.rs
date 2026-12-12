//! Identify the code which can change rendered audio, independently of
//! executable name, deployment location or modification time.
use sha2::{Digest, Sha256};
use std::{env, fs, path::Path, process::Command};

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn add(hash: &mut Sha256, root: &Path, path: &Path) {
    if path.is_symlink() && path.is_dir() {
        return;
    }
    if path.is_dir() {
        let mut paths = fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<Vec<_>>();
        paths.sort();
        for child in paths {
            add(hash, root, &child);
        }
    } else if path.extension().is_some_and(|ext| ext == "rs")
        || matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("Cargo.toml" | "Cargo.lock")
        )
    {
        let relative = path.strip_prefix(root).unwrap().to_str().unwrap();
        field(hash, relative.as_bytes());
        field(hash, &fs::read(path).unwrap());
    }
}

fn main() {
    let root = Path::new("../..");
    let mut dsp = Sha256::new();
    field(&mut dsp, b"mz-dsp-v1");
    for name in [
        "muz-types",
        "muz-rt",
        "muz-perform",
        "muz-kernels",
        "muz-graph",
        "muz-plugins",
        "muz-render",
    ] {
        for item in ["Cargo.toml", "src"] {
            let path = root.join("crates").join(name).join(item);
            println!("cargo:rerun-if-changed={}", path.display());
            add(&mut dsp, root, &path);
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    let dsp = dsp.finalize();
    println!("cargo:rustc-env=MZ_DSP_ID={dsp:x}");
    let mut build = Sha256::new();
    field(&mut build, b"mz-build-v1");
    field(&mut build, &dsp);
    for name in ["Cargo.toml", "Cargo.lock"] {
        let path = root.join(name);
        println!("cargo:rerun-if-changed={}", path.display());
        add(&mut build, root, &path);
    }
    for name in [
        "TARGET",
        "PROFILE",
        "OPT_LEVEL",
        "DEBUG",
        "CARGO_CFG_TARGET_FEATURE",
        "CARGO_ENCODED_RUSTFLAGS",
    ] {
        field(&mut build, name.as_bytes());
        field(&mut build, env::var(name).unwrap_or_default().as_bytes());
    }
    let version = Command::new(env::var_os("RUSTC").unwrap())
        .arg("-vV")
        .output()
        .unwrap();
    assert!(version.status.success());
    field(&mut build, &version.stdout);
    println!("cargo:rustc-env=MZ_AUDIO_BUILD_ID={:x}", build.finalize());
}
