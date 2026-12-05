//! `mz devices state`: a loaded plugin's state, after an optional `--load`.

use super::{capture, run, write_atomically};
use muz_plugins::{
    Activation, ActivationConfig, EditorError, HostError, MainThreadHost, ParamSlot,
    ParentWindowHandle, PluginController, PluginEditorSession,
};
use muz_types::{DeviceCategory, DeviceSpec};
use std::sync::Arc;

/// A plugin whose state is whatever was last loaded into it; it refuses states starting with
/// `bad`.
struct StatefulPlugin {
    spec: DeviceSpec,
    state: Vec<u8>,
}

impl PluginController for StatefulPlugin {
    fn spec(&self) -> &DeviceSpec {
        &self.spec
    }
    fn param_slots(&self) -> Arc<[ParamSlot]> {
        Arc::from(Vec::new())
    }
    fn activate(&mut self, _: ActivationConfig) -> Result<Activation, HostError> {
        Err(HostError::ActivateFailed)
    }
    fn processor_attached(&self) -> bool {
        false
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        Ok(self.state.clone())
    }
    fn load_state(&mut self, state: &[u8]) -> Result<(), HostError> {
        if state.starts_with(b"bad") {
            return Err(HostError::StateFailed);
        }
        self.state = state.to_vec();
        Ok(())
    }
    fn open_editor(&mut self, _: ParentWindowHandle) -> Result<PluginEditorSession, HostError> {
        Err(EditorError::NoGui.into())
    }
}

fn plugin(state: &[u8]) -> Box<StatefulPlugin> {
    Box::new(StatefulPlugin {
        spec: DeviceSpec {
            type_id: "probe".into(),
            category: DeviceCategory::ExternalPlugin,
            audio_in_channels: 0,
            audio_out_channels: 2,
            sidechain_in_channels: 0,
            params: Vec::new(),
            supports_exact_checkpoint: false,
        },
        state: state.to_vec(),
    })
}

#[test]
fn X_cli_device_state_is_the_plugin_state_after_an_optional_load() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = MainThreadHost::new();
    let handle = host.attach(plugin(b"factory")).unwrap();
    assert_eq!(capture(&mut host, handle, None).unwrap(), b"factory");

    let preset = dir.path().join("preset.state");
    std::fs::write(&preset, b"user preset").unwrap();
    assert_eq!(
        capture(&mut host, handle, Some(&preset)).unwrap(),
        b"user preset"
    );

    let bad = dir.path().join("bad.state");
    std::fs::write(&bad, b"bad bytes").unwrap();
    let err = capture(&mut host, handle, Some(&bad))
        .unwrap_err()
        .to_string();
    assert!(err.contains("refused the state in"), "{err}");
    let missing = dir.path().join("missing.state");
    assert!(capture(&mut host, handle, Some(&missing)).is_err());
    host.unload(handle).unwrap();
}

#[test]
fn X_cli_device_state_writes_whole_files_and_refuses_what_is_no_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.state");
    std::fs::write(&out, b"old").unwrap();
    write_atomically(&out, b"new state").unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), b"new state");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

    let err = run("fx.gain", None, None, &out).unwrap_err().to_string();
    assert!(err.contains("is a built-in device"), "{err}");
    let missing = dir.path().join("absent.clap");
    let err = run(missing.to_str().unwrap(), None, None, &out)
        .unwrap_err()
        .to_string();
    assert!(err.contains("absent.clap"), "{err}");
    assert_eq!(std::fs::read(&out).unwrap(), b"new state");
}
