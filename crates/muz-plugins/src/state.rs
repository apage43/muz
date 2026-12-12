//! Plugin state files. Accepted encodings:
//!
//! * the plugin's own raw bytes (CLAP `clap.state`, VST3 component state);
//! * DAWproject `.clap-preset` files (CLAP), verified by the file loader;
//! * `.vstpreset` containers (VST3);
//! * the length-prefixed `MZV3` component/controller frame written by
//!   `save_state` for VST3;
//! * a JSON envelope carrying base64, either `{"state_base64": "..."}` or
//!   `{"format": "mz-plugin-state", "component": "...", "controller": "..."}`.
//!
//! Plugins may themselves save JSON, so only an object made exclusively of the
//! envelope's keys is unwrapped.

use crate::host::{HostError, PluginError};
use std::borrow::Cow;
use std::io::{self, Read};
use std::path::Path;

/// Largest plugin state accepted from a file or a save stream.
pub(crate) const MAX_STATE_BYTES: usize = 256 << 20;
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"MZV3";
const PRESET_MAGIC: &[u8; 4] = b"VST3";
const PRESET_HEADER: usize = 48;
/// Magic of VST2 `.fxp` / `.fxb` presets, which neither format can load.
const LEGACY_MAGIC: &[u8; 4] = b"CcnK";
const ENVELOPE_FORMAT: &str = "mz-plugin-state";
const ENVELOPE_KEYS: [&str; 9] = [
    "format",
    "version",
    "plugin_id",
    "class",
    "component",
    "controller",
    "state",
    "state_base64",
    "controller_base64",
];

/// Reads a state file without decoding it.
pub fn read_state_file(path: &Path) -> Result<Vec<u8>, PluginError> {
    let error = |e: io::Error| PluginError::StateRead {
        path: path.into(),
        kind: e.kind(),
    };
    let file = std::fs::File::open(path).map_err(error)?;
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(error(io::ErrorKind::FileTooLarge.into()));
    }
    Ok(bytes)
}

/// Frames a UTF-8 JSON document for `nih-plug` CLAP state loading:
/// `[8-byte little-endian u64 byte length][UTF-8 JSON]`.
pub fn encode_nih_plug_state(json: &str) -> Vec<u8> {
    let bytes = json.as_bytes();
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Component state plus the optional separate controller state.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StateChunks<'a> {
    pub(crate) component: Cow<'a, [u8]>,
    pub(crate) controller: Option<Cow<'a, [u8]>>,
}

fn reject_legacy(bytes: &[u8]) -> Result<(), HostError> {
    if bytes.starts_with(LEGACY_MAGIC) {
        Err(HostError::LegacyPresetState)
    } else {
        Ok(())
    }
}

/// The bytes to hand to a CLAP plugin's state loader.
pub(crate) fn decode_clap(bytes: &[u8]) -> Result<Cow<'_, [u8]>, HostError> {
    let state = match decode_envelope(bytes)? {
        Some(chunks) => chunks.component,
        None => Cow::Borrowed(bytes),
    };
    reject_legacy(&state)?;
    Ok(state)
}

pub(crate) fn decode_vst3(bytes: &[u8]) -> Result<StateChunks<'_>, HostError> {
    let Some(envelope) = decode_envelope(bytes)? else {
        return decode_container(bytes);
    };
    // An envelope may itself carry one of the binary containers.
    let component = envelope.component;
    if component.starts_with(FRAME_MAGIC) || component.starts_with(PRESET_MAGIC) {
        let inner = decode_container(&component)?;
        Ok(StateChunks {
            component: Cow::Owned(inner.component.into_owned()),
            controller: envelope
                .controller
                .or_else(|| inner.controller.map(|c| Cow::Owned(c.into_owned()))),
        })
    } else {
        reject_legacy(&component)?;
        Ok(StateChunks {
            component,
            controller: envelope.controller,
        })
    }
}

fn decode_container(bytes: &[u8]) -> Result<StateChunks<'_>, HostError> {
    reject_legacy(bytes)?;
    let chunks = if bytes.starts_with(FRAME_MAGIC) {
        let (component, controller) = split_frame(bytes).ok_or(HostError::StateFailed)?;
        (component, Some(controller))
    } else if bytes.starts_with(PRESET_MAGIC) {
        split_preset(bytes).ok_or(HostError::StateFailed)?
    } else {
        (bytes, None)
    };
    Ok(StateChunks {
        component: Cow::Borrowed(chunks.0),
        controller: chunks.1.filter(|c| !c.is_empty()).map(Cow::Borrowed),
    })
}

/// `MZV3 | u32 component length | component | controller`.
fn split_frame(state: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = state.strip_prefix(FRAME_MAGIC)?;
    let (len, rest) = rest.split_first_chunk::<4>()?;
    rest.split_at_checked(u32::from_le_bytes(*len) as usize)
}

pub(crate) fn encode_frame(component: &[u8], controller: &[u8]) -> Vec<u8> {
    let mut state = FRAME_MAGIC.to_vec();
    state.extend_from_slice(&(component.len() as u32).to_le_bytes());
    state.extend_from_slice(component);
    state.extend_from_slice(controller);
    state
}

/// The `Comp` and `Cont` chunks of a `.vstpreset` file.
fn split_preset(bytes: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let number = |at: usize| -> Option<usize> {
        let raw = bytes.get(at..at.checked_add(8)?)?;
        usize::try_from(u64::from_le_bytes(raw.try_into().ok()?)).ok()
    };
    if bytes.len() < PRESET_HEADER {
        return None;
    }
    let list = number(PRESET_HEADER - 8)?;
    let header = bytes.get(list..list.checked_add(8)?)?;
    if &header[..4] != b"List" {
        return None;
    }
    let count = u32::from_le_bytes(header[4..].try_into().ok()?).min(1024) as usize;
    let (mut component, mut controller) = (None, None);
    for i in 0..count {
        let at = list + 8 + i * 20;
        let id = bytes.get(at..at + 4)?;
        let (offset, len) = (number(at + 4)?, number(at + 12)?);
        let target = match id {
            b"Comp" => &mut component,
            b"Cont" => &mut controller,
            _ => continue,
        };
        *target = Some(bytes.get(offset..offset.checked_add(len)?)?);
    }
    Some((component?, controller))
}

/// `None` when `bytes` is not an envelope and must be passed through.
fn decode_envelope(bytes: &[u8]) -> Result<Option<StateChunks<'static>>, HostError> {
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Ok(None);
    }
    let Ok(serde_json::Value::Object(object)) = serde_json::from_slice(bytes) else {
        return Ok(None);
    };
    let tagged = object.get("format").and_then(|v| v.as_str()) == Some(ENVELOPE_FORMAT);
    if !(tagged || object.contains_key("state_base64"))
        || !object.keys().all(|k| ENVELOPE_KEYS.contains(&k.as_str()))
    {
        return Ok(None);
    }
    let blob = |keys: &[&str]| -> Result<Option<Cow<'static, [u8]>>, HostError> {
        let Some(value) = keys.iter().find_map(|&k| object.get(k)) else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        value
            .as_str()
            .and_then(decode_base64)
            .map(|b| Some(Cow::Owned(b)))
            .ok_or(HostError::StateFailed)
    };
    Ok(Some(StateChunks {
        component: blob(&["state_base64", "component", "state"])?.ok_or(HostError::StateFailed)?,
        controller: blob(&["controller_base64", "controller"])?,
    }))
}

/// Standard or URL-safe base64, with optional padding and ASCII whitespace.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut buffer, mut bits, mut symbols, mut padding) = (0_u32, 0_u32, 0_usize, 0_usize);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => {
                padding += 1;
                continue;
            }
            b if b.is_ascii_whitespace() => continue,
            _ => return None,
        };
        if padding > 0 {
            return None;
        }
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        symbols += 1;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    let padded = padding == 0 || (padding <= 2 && (symbols + padding).is_multiple_of(4));
    (symbols % 4 != 1 && padded).then_some(out)
}

#[cfg(test)]
mod tests;
