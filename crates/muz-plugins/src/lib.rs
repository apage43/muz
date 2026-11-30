//! Single dedicated main-thread CLAP & VST3 plugin host, dense `ParamIdx`
//! event adapters, X11/Wayland editor embed bridge, bounded content-addressed
//! stem and vocal caches, and the JSON-stdio vocal synthesis runner.

use muz_types::DeviceSpec;

pub mod clap_host;
pub mod editor;
pub mod host;
mod lru;
pub mod stem_cache;
mod vocal_formant;
pub mod vocal_runner;
pub mod vst3_host;

pub use editor::{
    EditorError, EditorMode, EditorRect, EditorView, ParentWindowHandle, PluginEditorSession,
};
pub use host::{
    Activation, ActivationConfig, BlockTransport, HostError, HostedPluginKernel, MainThreadGuard,
    MainThreadHost, NoteRef, ParamEvent, ParamMapping, ParamSlot, PluginBlock, PluginController,
    PluginEvent, PluginFormat, PluginHandle, PluginProcessor, TimedEvent, scan_plugin_paths,
};
pub use stem_cache::{StemCache, StemCacheError, StemKey, StemRender, StereoStem};
pub use vocal_runner::{
    VOCAL_BACKEND_ENV, VocalBackend, VocalCache, VocalError, VocalRenderOutput, VocalSource,
    synthesize_vocals, synthesize_vocals_with,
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
