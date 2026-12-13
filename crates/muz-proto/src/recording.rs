//! Evidence for a single render, independent of the location of its WAV.
use crate::JobExactness;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingIdentity {
    pub source_sha256: String,
    pub imports_sha256: String,
    pub timeline_sha256: String,
    pub audio_build: String,
    pub dsp: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub device: String,
    pub kind: String,
    pub name: String,
    pub fingerprint: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheDecision {
    pub kind: String,
    pub key: String,
    pub lookup: String,
    pub action: String,
    /// Complete stereo float32 processing stream, including priming and flush.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcm_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingReceipt {
    pub version: u32,
    pub identity: RecordingIdentity,
    pub sample_rate: u32,
    pub block_frames: u64,
    pub start_frame: u64,
    pub end_frame: u64,
    pub tail_frames: u64,
    pub exactness: JobExactness,
    pub checkpoints_written: u64,
    pub checkpoint: String,
    #[serde(default)]
    pub requested_prefix: Option<String>,
    pub realization_sha256: String,
    pub resources: Vec<Resource>,
    pub cache: BTreeMap<String, CacheDecision>,
    pub overrides: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    /// Interleaved little-endian float32 before file conversion or dither.
    pub pcm_sha256: String,
    pub file_sha256: Option<String>,
}
