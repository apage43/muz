pub mod analysis;
pub mod attach;
pub mod client;
pub mod control;
pub mod daemon;
pub mod live;
pub mod live_process;
pub mod paths;
pub mod shm;
pub mod store;
pub mod worker;

/// Vocal request construction lives with the render pipeline.
pub use muz_render::vocals;

pub use attach::{
    AttachError, AttachScope, Attached, DaemonChoice, DaemonMode, DaemonSpawn, attach_or_spawn,
};
pub use client::{ClientConfig, ClientError, DaemonClient, Fallback, Session};
pub use control::{
    DaemonProcess, DaemonReport, RestartError, Restarted, StopError, StopMethod, StopOptions,
    Stopped, daemon_report, restart_daemon, stop_daemon,
};
pub use daemon::{
    BindError, DaemonError, DaemonHandle, DaemonServer, DaemonState, ErrorCode, LeaseKind,
};
pub use paths::*;
pub use shm::{TelemetryRead, TelemetryShmReader, TelemetryShmWriter, telemetry_shm_path};
pub use store::{CollaborationStore, generate_ulid};
pub use vocals::{
    CANONICAL_VOCAL_SAMPLE_RATE, CANONICAL_VOCAL_TAIL_SECONDS, DEFAULT_VOCAL_VIBRATO_DELAY_S,
    DEFAULT_VOCAL_VIBRATO_DEPTH_CENTS, DEFAULT_VOCAL_VIBRATO_RATE_HZ, build_vocal_synth_request,
    build_vocal_synth_requests, build_vocal_synth_requests_canonical, vocal_piece_frames,
    vocal_song_end_frame,
};
pub use worker::{SupervisedWorkerPool, WorkerFailure};

#[cfg(test)]
#[allow(non_snake_case)]
mod D_daemon_tests;
#[cfg(test)]
#[allow(non_snake_case)]
mod X_cli_store_messages;
#[cfg(test)]
mod tests;
