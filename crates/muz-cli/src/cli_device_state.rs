//! `mz devices state <plugin>`: writes the state an external CLAP or VST3 plugin saves, the
//! bytes a project's `state = "..."` file holds.
//!
//! The plugin is loaded headlessly as a project would load it (an alias's default state file
//! included), optionally given another state file with `--load`, and asked for its state,
//! which is written verbatim: CLAP `clap.state` bytes, or for VST3 the `MZV3` frame of the
//! component and controller states that `muz-plugins` reads back. Loading and saving through
//! the plugin is how a state is checked: a file the plugin rejects is an error.

use anyhow::{Context, Result, anyhow, bail};
use muz_kernels::builtin_device_specs;
use muz_plugins::{MainThreadHost, PluginFormat, PluginHandle, resolve_plugin};
use std::path::Path;

/// `mz devices state`.
pub(crate) fn run(
    alias_or_path: &str,
    class: Option<&str>,
    load: Option<&Path>,
    out: &Path,
) -> Result<String> {
    if builtin_device_specs()
        .iter()
        .any(|spec| spec.type_id == alias_or_path)
    {
        bail!(
            "`{alias_or_path}` is a built-in device; its settings are the arguments written in the `.mz` source"
        );
    }
    let mut resolved = resolve_plugin(alias_or_path)
        .map_err(|e| anyhow!("unknown external plugin `{alias_or_path}`: {e}"))?;
    if !resolved.path.exists() {
        bail!(
            "external plugin `{alias_or_path}` path does not exist: {}",
            resolved.path.display()
        );
    }
    if let Some(class) = class {
        resolved.plugin_id = Some(class.to_owned());
    }
    let mut host = MainThreadHost::new();
    let handle = host
        .load_resolved(&resolved)
        .map_err(|e| anyhow!("failed loading external plugin `{alias_or_path}`: {e}"))?;
    let state = capture(&mut host, handle, load);
    host.unload(handle)
        .map_err(|e| anyhow!("failed unloading external plugin `{alias_or_path}`: {e}"))?;
    let state = state?;
    write_atomically(out, &state)?;
    let format = match resolved.format {
        PluginFormat::Clap => "CLAP",
        PluginFormat::Vst3 => "VST3",
    };
    Ok(format!(
        "wrote {}-byte {format} state of `{alias_or_path}` ({}) to {}",
        state.len(),
        resolved.path.display(),
        out.display()
    ))
}

/// The state of the loaded plugin `handle`, after loading `load` into it when given.
pub(crate) fn capture(
    host: &mut MainThreadHost,
    handle: PluginHandle,
    load: Option<&Path>,
) -> Result<Vec<u8>> {
    if let Some(path) = load {
        host.load_state_file(handle, path)
            .map_err(|e| anyhow!("the plugin refused the state in `{}`: {e}", path.display()))?;
    }
    host.save_state(handle)
        .map_err(|e| anyhow!("the plugin failed to save its state: {e}"))
}

/// Writes `bytes` beside `out` and renames them over it, so `out` is never half written (and
/// `--load` and `-o` may name the same file).
fn write_atomically(out: &Path, bytes: &[u8]) -> Result<()> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = out
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("`{}` has no file name", out.display()))?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("failed writing `{}`", tmp.display()))?;
    std::fs::rename(&tmp, out).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("failed writing `{}`: {e}", out.display())
    })
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_cli_device_state_tests.rs"]
mod X_cli_device_state_tests;
