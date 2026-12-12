//! Private score, module, controls and process trace for the silent live test.
use anyhow::{Context, Result, ensure};
use muz_score::CompiledWorkspace;
use muz_types::NodeId;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) struct Plugin(PathBuf);

impl Plugin {
    pub(super) fn build(root: &Path) -> Result<Self> {
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        build_module(&root.join("probe.clap"))?;
        fs::write(root.join("probe.state"), [7])?;
        fs::write(root.join("probe.log"), [])?;
        fs::write(
            root.join("probe.mz"),
            r#"piece supervised
meter 4/4
tempo 120bpm
form main:4
part lead : Mono { score { | a3:w | e4:w | c4:w | d4:w | } }
track keys = lead -> synth.studio() -> [plugin("probe.clap", { state: "probe.state" })] -> master @ -12dB
"#,
        )?;
        let fixture = Self(root);
        fixture.mode("ok")?;
        Ok(fixture)
    }

    pub(super) fn workspace(&self) -> Result<CompiledWorkspace> {
        muz_score::compile_target(&self.0.join("probe.mz"))
            .map_err(|errors| anyhow::anyhow!("{errors:?}"))
    }

    pub(super) fn node(&self, ws: &CompiledWorkspace) -> NodeId {
        ws.topology.tracks[0].insert_nodes[0]
    }

    /// A fault is consumed before exiting or hanging, so the replacement
    /// worker immediately sees a healthy module with the same fingerprint.
    pub(super) fn mode(&self, mode: &str) -> Result<()> {
        ensure!(
            matches!(mode, "ok" | "die" | "hang" | "close"),
            "unknown probe mode"
        );
        let staged = self.0.join("probe.next");
        fs::write(&staged, mode)?;
        fs::rename(staged, self.0.join("probe.mode"))?;
        Ok(())
    }

    pub(super) fn log(&self) -> Result<String> {
        Ok(fs::read_to_string(self.0.join("probe.log"))?)
    }
}

/// Reuse the CLAP bindings already built for muz-plugins. A second Cargo
/// invocation here would contend for the active target directory.
fn build_module(path: &Path) -> Result<()> {
    let exe = std::env::current_exe()?;
    // The fixture launcher may have hard-linked this binary into a private
    // directory immediately below the test executable's original directory.
    let deps = exe
        .ancestors()
        .find(|p| p.file_name().is_some_and(|name| name == "deps"))
        .context("locating the integration test's dependency directory")?;
    let mut bindings = Vec::new();
    for entry in fs::read_dir(deps)? {
        let entry = entry?;
        let file = entry.file_name();
        let name = file.to_string_lossy();
        if name.starts_with("libclap_sys-") && name.ends_with(".rlib") {
            bindings.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    bindings.sort_unstable();
    ensure!(!bindings.is_empty(), "missing clap-sys test dependency");
    let mut diagnostics = String::new();
    for (_, binding) in bindings.into_iter().rev() {
        let mut linkage = std::ffi::OsString::from("clap_sys=");
        linkage.push(binding);
        let result = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "--edition=2024",
                "--crate-type=cdylib",
                "-Cpanic=abort",
                "--extern",
            ])
            .arg(linkage)
            .arg("tests/F3_live_engine/plugin.rs")
            .arg("-o")
            .arg(path)
            .output()
            .context("building the test CLAP module")?;
        if result.status.success() {
            return Ok(());
        }
        diagnostics.push_str(&String::from_utf8_lossy(&result.stderr));
    }
    anyhow::bail!("could not build test CLAP module\n{diagnostics}")
}
