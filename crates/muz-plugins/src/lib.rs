//! Single dedicated main-thread CLAP & VST3 plugin host, dense `ParamIdx`
//! event adapters, and X11/Wayland editor embed bridge.

use muz_types::DeviceSpec;

#[derive(Clone, Debug)]
pub struct DiscoveredPlugin {
    pub bundle_id: String,
    pub path: String,
    pub spec: DeviceSpec,
}
