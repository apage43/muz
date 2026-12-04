pub mod daemon;
pub mod paths;
pub mod shm;
pub mod store;
pub mod vocals;
pub mod worker;

pub use daemon::{DaemonClient, DaemonServer, DaemonState};
pub use paths::*;
pub use shm::{TelemetryShmReader, TelemetryShmWriter};
pub use store::{CollaborationStore, generate_ulid};
pub use vocals::{
    CANONICAL_VOCAL_SAMPLE_RATE, CANONICAL_VOCAL_TAIL_SECONDS, DEFAULT_VOCAL_VIBRATO_DELAY_S,
    DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS, DEFAULT_VOCAL_VIBRATO_RATE_HZ, build_vocal_synth_request,
    build_vocal_synth_requests, build_vocal_synth_requests_canonical, vocal_piece_frames,
    vocal_song_end_frame,
};
pub use worker::SupervisedWorkerPool;

#[cfg(test)]
mod tests;
