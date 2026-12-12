//! Cache identity is separate from a checkpoint's serialized reset state.
//! Even a stateless processor can change its output across builds.
use serde::Serialize;
use sha2::{Digest, Sha256};

pub const DSP_ID: &str = env!("MZ_DSP_ID");
pub const AUDIO_BUILD_ID: &str = env!("MZ_AUDIO_BUILD_ID");

/// A versioned, domain-separated encoding of typed audio inputs. Callers
/// supply ordered fields and collections. Stored scores have finite numeric
/// fields. Explicit floating-point bits preserve live controls exactly.
pub fn audio_digest(domain: &str, value: &impl Serialize) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"mz-audio-json-v1");
    hash.update((domain.len() as u64).to_le_bytes());
    hash.update(domain.as_bytes());
    serde_json::to_writer(&mut hash, value).expect("ordered audio input schema");
    hash.finalize().into()
}

pub(crate) fn build_salt() -> u64 {
    u64::from_str_radix(&AUDIO_BUILD_ID[..16], 16).expect("build identity is SHA-256")
}
