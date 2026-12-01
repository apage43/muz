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
    PluginParamSummary, PluginProcessor, RenderMode, TimedEvent, inspect_plugin_params,
    parse_clap_param_key, plugin_input_fingerprint, resolve_external_automations,
    resolve_param_key, scan_plugin_paths,
};
pub use midi::{BendRange, KeyswitchMode};
pub use state::{encode_nih_plug_state, read_state_file};
pub use stem_cache::{StemCache, StemCacheError, StemKey, StemRender, StereoStem};
pub use vocal_playback::{VocalAudioBuffer, VocalPlaybackKernel};
pub use vocal_runner::{
    VOCAL_BACKEND_ENV, VocalBackend, VocalCache, VocalError, VocalPhrase, VocalPhraseRender,
    VocalRenderOutput, VocalSource, plan_vocal_phrases, synthesize_vocals, synthesize_vocals_with,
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
