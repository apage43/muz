//! Runs the `mz` binary on small synthetic pieces in a temporary directory,
//! with every XDG directory inside it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Run {
    pub stdout: String,
    pub stderr: String,
    pub ok: bool,
}

impl Run {
    /// Standard output and standard error together.
    pub fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

pub struct Project {
    pub dir: tempfile::TempDir,
}

impl Project {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("temp dir"),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::write(&path, text).expect("write file");
        path
    }

    /// Runs `mz <args>` from the project directory.
    pub fn mz(&self, args: &[&str]) -> Run {
        let xdg = |sub: &str| self.dir.path().join(".xdg").join(sub);
        let out = Command::new(env!("CARGO_BIN_EXE_mz"))
            .args(args)
            .current_dir(self.dir.path())
            .env("XDG_CACHE_HOME", xdg("cache"))
            .env("XDG_DATA_HOME", xdg("data"))
            .env("XDG_CONFIG_HOME", xdg("config"))
            .env("XDG_RUNTIME_DIR", xdg("run"))
            .env_remove("MZ_PROFILE")
            .output()
            .expect("run mz");
        Run {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            ok: out.status.success(),
        }
    }
}

/// A one-bar piece with one part on a studio synth, followed by `extra`.
pub fn piece(name: &str, bar: &str, extra: &str) -> String {
    format!(
        "piece {name}\nmeter 4/4\ntempo 120bpm\nkey C major\nform a:1\n\n\
         part lead in a : Poly {{\n  score {{\n    | {bar} |\n  }}\n}}\n\n\
         track lead_trk = lead -> synth.studio() -> master @ -6dB\n{extra}"
    )
}

/// The number of times `needle` occurs in `hay`.
pub fn count(hay: &str, needle: &str) -> usize {
    hay.matches(needle).count()
}

pub fn exists(path: &Path) -> bool {
    path.exists()
}
