//! The offline render pipeline shared by `mz render`, `mz stems`, `mz check
//! --audio` and (later) the daemon worker and the desk's offline renders:
//! compiled score -> renderable topology -> performed events (modifiers and
//! vocals included) -> `muz-graph` executor through its fallible API ->
//! master, track stems, bus outputs and node captures.
//!
//! A request renders the full piece, a section exactly (state restored from
//! the checkpoint store, or the prefix rendered from the start), or a section
//! as an explicitly approximate preview. Errors are typed ([`RenderError`]);
//! things the caller should hear about but that do not stop the render are
//! [`RenderWarning`]s.

mod assets;
mod capture;
mod coverage;
mod error;
mod prepare;
mod receipt;
pub use receipt::{file_sha256, recording_identity};
mod render;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod timeline;
mod topology;
pub mod vocals;

pub use assets::asset_source_digest;
pub use capture::{
    AudioFileKind, AudioFileWriter, Capture, CaptureFiles, CaptureSink, MemoryCaptures,
    SampleFormat, WrittenFile, write_audio_file,
};
pub use coverage::{CoverageIssue, CoverageKind, instrument_coverage, planned_coverage};
pub use error::{KeyswitchMiss, PluginFailure, RenderError, RenderWarning};
pub use prepare::{
    LivePlugins, LiveRender, PerformFailures, PluginHostCommand, PluginHosting, PluginLoader,
    PrepareOptions, PreparedRender, VocalFallback, VocalPolicy, synthesize_vocal_part,
};
pub use render::{
    Checkpoints, Exactness, PREVIEW_PRE_ROLL_SECONDS, RenderOnly, RenderOutput, RenderProgress,
    RenderRequest, RenderScope, SectionMode, Selection, StemCaching, downstream,
};
pub use timeline::{
    DEFAULT_SAMPLE_RATE, RENDER_TAIL_SECONDS, TAIL_SILENCE_PEAK, TAIL_SILENCE_SECONDS,
    explicit_tail_seconds, piece_tail_policy, song_end_frame, total_piece_frames,
};
pub use topology::{bus_output_node, ensure_renderable_topology, resolve_section};

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_live_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_render_verify_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_render_plugin_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_render_coverage_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_render_capture_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_sem_tail_ring_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod X_sem_vocal_meta_tests;
