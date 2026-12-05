//! Single dedicated main-thread CLAP & VST3 plugin host, `plugins.json` alias
//! resolution, plugin state files, dense `ParamIdx` event and MIDI adapters,
//! X11/Wayland editor embed bridge, bounded content-addressed stem and vocal
//! caches, the phrase-batched JSON-stdio vocal synthesis runner and song-time
//! vocal playback.

use muz_types::DeviceSpec;

pub mod clap_host;
pub mod config;
pub mod editor;
pub mod host;
pub mod isolation;
mod lru;
pub mod midi;
pub mod state;
pub mod stem_cache;
mod vocal_formant;
pub mod vocal_playback;
pub mod vocal_runner;
pub mod vst3_host;

pub use config::{
    AliasIssue, PLUGIN_CONFIG_ENV, ResolvedPlugin, plugin_config_paths, resolve_plugin,
    resolve_plugin_in,
};
pub use editor::{
    EditorError, EditorMode, EditorRect, EditorView, ParentWindowHandle, PluginEditorSession,
};
pub use host::{
    Activation, ActivationConfig, BlockTransport, HostError, HostedPluginKernel, MainThreadGuard,
    MainThreadHost, NoteExpressionKind, NoteRef, ParamEvent, ParamMapping, ParamSlot, PluginBlock,
    PluginController, PluginDeviceOptions, PluginError, PluginEvent, PluginFormat, PluginHandle,
    PluginParamSummary, PluginProcessor, PluginRestart, RenderMode, TimedEvent,
    inspect_plugin_params, parse_clap_param_key, plugin_input_fingerprint,
    resolve_external_automations, resolve_param_key, scan_plugin_paths,
};
pub use isolation::{
    IsolatedPluginKernel, IsolationError, PLUGIN_HOST_BIN, PLUGIN_HOST_ENV, PLUGIN_ISOLATION_ENV,
    PluginHealth, isolation_requested_from_env, isolation_requested_with, locate_plugin_host,
    serve_plugin_host, serve_plugin_host_stdio,
};
pub use midi::{BendRange, KeyswitchMode};
pub use state::{encode_nih_plug_state, read_state_file};
pub use stem_cache::{StemCache, StemCacheError, StemKey, StemRender, StereoStem};
pub use vocal_playback::{VocalAudioBuffer, VocalPlaybackKernel};
pub use vocal_runner::{
    DEFAULT_VOCAL_CACHE_BYTES, ResolvedVoiceConfig, VOCAL_ALLOW_FALLBACK_ENV, VOCAL_BACKEND_ENV,
    VOCAL_CACHE_DIR_ENV, VOCAL_CACHE_MAX_BYTES_ENV, VOCAL_CONFIG_ENV, VOCAL_PIECE_ROOT_ENV,
    VocalBackend, VocalBackendIdentity, VocalBackendOrigin, VocalBackendResolution, VocalCache,
    VocalConfigProblem, VocalError, VocalFallbackPolicy, VocalFallbackReason, VocalPhrase,
    VocalPhraseRender, VocalRenderOutput, VocalSource, VocalSynthOutcome, WORKER_PROTOCOL_VERSION,
    default_vocal_cache_dir, default_vocal_cache_max_bytes, discover_piece_vocal_config,
    mix_vocal_renders, plan_vocal_phrases, plan_vocal_phrases_for, plan_vocal_phrases_for_piece,
    resolve_voice_config_for_piece, resolve_voice_prompt, resolve_voice_prompt_for_piece,
    synthesize_vocals, synthesize_vocals_builtin, synthesize_vocals_cached_or_preview,
    synthesize_vocals_cached_or_preview_as, synthesize_vocals_cached_or_preview_for_piece,
    synthesize_vocals_cached_or_preview_with, synthesize_vocals_for_piece,
    synthesize_vocals_resolved, synthesize_vocals_resolved_for_piece,
    synthesize_vocals_resolved_with_policy, synthesize_vocals_with, synthesize_vocals_with_piece,
};

#[derive(Clone, Debug)]
pub struct DiscoveredPlugin {
    pub bundle_id: String,
    pub path: String,
    pub spec: DeviceSpec,
}

impl DiscoveredPlugin {
    pub fn format(&self) -> Option<PluginFormat> {
        PluginFormat::from_path(std::path::Path::new(&self.path))
    }
}

#[cfg(test)]
mod test_alloc;
