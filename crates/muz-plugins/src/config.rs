//! User plugin aliases (`plugins.json`), which keep machine paths and plugin
//! class identifiers out of project sources.
//!
//! The file is one JSON object of `name -> entry`:
//!
//! | key | meaning |
//! | --- | --- |
//! | `path` | `.clap` / `.vst3` file or bundle (required) |
//! | `format` | `"clap"` or `"vst3"`; inferred from `path` when absent |
//! | `plugin_id` (or `class`, `class_id`) | CLAP plugin id or VST3 class id; the first plugin when absent |
//! | `default_state_path` (or `state`) | state file loaded after creation |
//! | `params` | `{key: value}` applied after the state |
//! | `extra_args` | strings carried through for supervisors |
//! | `bend_range` | semitones, or `{"up": n, "down": n}` |
//! | `keyswitch_mode` | `"transient"` or `"latched"` |
//!
//! Relative paths resolve against the directory holding the file. Unknown keys
//! are ignored.

use crate::host::{PluginError, PluginFormat};
use crate::midi::{BendRange, KeyswitchMode};
use serde_json::{Map, Value};
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Environment variable naming the only alias file to read.
pub const PLUGIN_CONFIG_ENV: &str = "MZ_PLUGIN_CONFIG";
const MAX_CONFIG_BYTES: u64 = 8 << 20;

/// A plugin reference after alias resolution.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedPlugin {
    /// The alias name or path that was asked for.
    pub reference: String,
    pub path: PathBuf,
    pub format: PluginFormat,
    pub plugin_id: Option<String>,
    pub default_state_path: Option<PathBuf>,
    /// `(parameter key, plugin-native value)`.
    pub params: Vec<(String, f64)>,
    pub extra_args: Vec<String>,
    pub bend_range: Option<BendRange>,
    pub keyswitch_mode: Option<KeyswitchMode>,
}

impl ResolvedPlugin {
    fn direct(reference: &str, format: PluginFormat) -> Self {
        Self {
            reference: reference.to_owned(),
            path: reference.into(),
            format,
            plugin_id: None,
            default_state_path: None,
            params: Vec::new(),
            extra_args: Vec::new(),
            bend_range: None,
            keyswitch_mode: None,
        }
    }
}

/// Why one alias entry cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AliasIssue {
    NotAnObject,
    MissingPath,
    /// No `format`, and `path` ends in neither `.clap` nor `.vst3`.
    UnknownFormat,
    /// A key holding a value of the wrong type or out of range.
    InvalidField(&'static str),
}

/// Alias files in priority order: `$MZ_PLUGIN_CONFIG` alone when set, otherwise
/// `$XDG_CONFIG_HOME/mz/plugins.json` (default `~/.config/mz/plugins.json`)
/// followed by the `muz/plugins.json` files of earlier installations.
pub fn plugin_config_paths() -> Vec<PathBuf> {
    config_paths_from(|name| std::env::var_os(name))
}

fn config_paths_from(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    if let Some(explicit) = var(PLUGIN_CONFIG_ENV).filter(|v| !v.is_empty()) {
        return vec![explicit.into()];
    }
    // The XDG specification ignores relative values.
    let absolute = |name| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let xdg = absolute("XDG_CONFIG_HOME");
    let home = absolute("HOME").map(|h| h.join(".config"));
    let mut paths: Vec<PathBuf> = xdg
        .iter()
        .chain(&home)
        .take(1)
        .map(|base| base.join("mz").join("plugins.json"))
        .collect();
    for base in xdg.iter().chain(&home) {
        let legacy = base.join("muz").join("plugins.json");
        if !paths.contains(&legacy) {
            paths.push(legacy);
        }
    }
    paths
}

/// Resolves an alias name or a plugin path using the user's alias files.
pub fn resolve_plugin(alias_or_path: &str) -> Result<ResolvedPlugin, PluginError> {
    resolve_plugin_in(alias_or_path, &plugin_config_paths())
}

/// Like [`resolve_plugin`] with explicit alias files, highest priority first.
/// A path containing a separator and ending in a plugin extension is used as
/// is; anything else is looked up as an alias before being treated as a file.
pub fn resolve_plugin_in(
    alias_or_path: &str,
    configs: &[PathBuf],
) -> Result<ResolvedPlugin, PluginError> {
    if alias_or_path.is_empty() {
        return Err(PluginError::MissingPluginReference);
    }
    let direct = PluginFormat::from_path(Path::new(alias_or_path));
    if let Some(format) = direct
        && alias_or_path.contains('/')
    {
        return Ok(ResolvedPlugin::direct(alias_or_path, format));
    }
    for config in configs {
        // A later file is only read when earlier ones do not name the alias.
        if let Some(entry) =
            read_aliases(config)?.and_then(|mut entries| entries.remove(alias_or_path))
        {
            return parse_entry(alias_or_path, config, &entry);
        }
    }
    direct
        .map(|format| ResolvedPlugin::direct(alias_or_path, format))
        .ok_or_else(|| PluginError::UnknownAlias {
            reference: alias_or_path.to_owned(),
            searched: configs.to_vec(),
        })
}

/// `None` when the file does not exist.
fn read_aliases(path: &Path) -> Result<Option<Map<String, Value>>, PluginError> {
    let read_error = |error: io::Error| PluginError::ConfigRead {
        path: path.into(),
        kind: error.kind(),
    };
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(read_error(e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(read_error(io::ErrorKind::FileTooLarge.into()));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| PluginError::ConfigParse {
            path: path.into(),
            detail: e.to_string(),
        })
}

fn parse_entry(name: &str, config: &Path, entry: &Value) -> Result<ResolvedPlugin, PluginError> {
    let invalid = |issue| PluginError::InvalidAlias {
        reference: name.to_owned(),
        config: config.into(),
        issue,
    };
    let entry = entry
        .as_object()
        .ok_or_else(|| invalid(AliasIssue::NotAnObject))?;
    let field = |keys: &[&'static str]| {
        keys.iter()
            .find_map(|&key| Some((key, entry.get(key).filter(|v| !v.is_null())?)))
    };
    let text = |keys: &[&'static str]| match field(keys) {
        None => Ok(None),
        Some((key, value)) => value
            .as_str()
            .map(|s| Some(s).filter(|s| !s.is_empty()))
            .ok_or_else(|| invalid(AliasIssue::InvalidField(key))),
    };
    let base = config.parent().unwrap_or(Path::new("."));
    let path = base.join(text(&["path"])?.ok_or_else(|| invalid(AliasIssue::MissingPath))?);
    let format = match text(&["format"])? {
        None => PluginFormat::from_path(&path).ok_or_else(|| invalid(AliasIssue::UnknownFormat))?,
        Some(f) if f.eq_ignore_ascii_case("clap") => PluginFormat::Clap,
        Some(f) if f.eq_ignore_ascii_case("vst3") => PluginFormat::Vst3,
        Some(_) => return Err(invalid(AliasIssue::InvalidField("format"))),
    };
    let params = match field(&["params"]) {
        None => Vec::new(),
        Some((key, value)) => value
            .as_object()
            .and_then(|map| {
                map.iter()
                    .map(|(name, v)| {
                        let number = v
                            .as_f64()
                            .or_else(|| v.as_bool().map(|b| f64::from(u8::from(b))));
                        Some((name.clone(), number?))
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| invalid(AliasIssue::InvalidField(key)))?,
    };
    let extra_args = match field(&["extra_args"]) {
        None => Vec::new(),
        Some((key, value)) => value
            .as_array()
            .and_then(|list| {
                list.iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| invalid(AliasIssue::InvalidField(key)))?,
    };
    let bend_range = match field(&["bend_range"]) {
        None => None,
        Some((key, value)) => {
            let semitones = |v: &Value| v.as_f64().map(|v| v as f32);
            let range = semitones(value).map(BendRange::symmetric).or_else(|| {
                Some(BendRange {
                    up: semitones(value.get("up")?)?,
                    down: semitones(value.get("down")?)?,
                })
            });
            Some(
                range
                    .filter(|r| r.is_valid())
                    .ok_or_else(|| invalid(AliasIssue::InvalidField(key)))?,
            )
        }
    };
    let keyswitch_mode = match text(&["keyswitch_mode"])? {
        None => None,
        Some("transient") => Some(KeyswitchMode::Transient),
        Some("latched") => Some(KeyswitchMode::Latched),
        Some(_) => return Err(invalid(AliasIssue::InvalidField("keyswitch_mode"))),
    };
    Ok(ResolvedPlugin {
        reference: name.to_owned(),
        format,
        plugin_id: text(&["plugin_id", "class", "class_id"])?.map(str::to_owned),
        default_state_path: text(&["default_state_path", "state"])?.map(|s| base.join(s)),
        params,
        extra_args,
        bend_range,
        keyswitch_mode,
        path,
    })
}

#[cfg(test)]
mod tests;
