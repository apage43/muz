//! A CLAP plugin's latency change is served in place through the real FFI:
//! the processor stops, the plugin is deactivated and activated again, and
//! the same kernel reports the new latency.

use super::*;
use crate::PluginRestart;

#[test]
fn a_clap_latency_change_is_restarted_in_place() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(4), 9)
        .unwrap();
    assert_eq!(block(&mut kernel, &[], 64), 0.25);
    assert_eq!(kernel.latency_frames(), 64);
    take_log();

    LATENCY_FRAMES.set(128);
    let clap_host = &instance.shared.host;
    // SAFETY: the host vtable outlives the instance.
    unsafe { clap_host.request_restart.unwrap()(clap_host) };
    assert!(kernel.restart_requested());
    assert_eq!(
        host.restart_pending_in_place().unwrap(),
        [PluginRestart {
            handle,
            node_id: NodeId(4),
            from_frames: 64,
            to_frames: 128,
        }]
    );
    let log = take_log();
    let stopped = log.iter().position(|l| l == "stop").unwrap();
    let deactivated = log.iter().position(|l| l == "deactivate").unwrap();
    let activated = log
        .iter()
        .position(|l| l == "activate 48000 1 256")
        .unwrap();
    assert!(stopped < deactivated && deactivated < activated, "{log:?}");
    assert_eq!(kernel.latency_frames(), 128);
    assert!(!kernel.restart_requested());
    // The same kernel drives the new processor.
    assert_eq!(block(&mut kernel, &[], 64), 0.25);

    LATENCY_FRAMES.set(64);
    drop(kernel);
    drop(instance);
    host.deactivate(handle).unwrap();
    host.unload(handle).unwrap();
    take_log();
}

fn announce_latency(instance: &ClapInstance, latency: u32) {
    LATENCY_FRAMES.set(latency);
    let host = &instance.shared.host;
    // SAFETY: the host vtable and its extensions outlive the instance.
    unsafe {
        let ext = &*host.get_extension.unwrap()(host, CLAP_EXT_LATENCY.as_ptr())
            .cast::<clap_host_latency>();
        ext.changed.unwrap()(host);
    }
}

/// `latency.changed` from a plugin that is active (not allowed by CLAP, done
/// by JUCE-wrapped plugins from `process`) is no restart request: the plugin
/// runs with the new latency already and reactivating it may put the old one
/// back, so the latency is read and the plugin left alone.
#[test]
fn a_clap_latency_announced_while_active_is_read_without_reactivating() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(4), 9)
        .unwrap();
    assert_eq!(block(&mut kernel, &[], 64), 0.25);
    assert_eq!(kernel.latency_frames(), 64);
    take_log();

    announce_latency(&instance, 128);
    assert!(kernel.restart_requested());
    assert_eq!(
        host.restart_pending_in_place().unwrap(),
        [PluginRestart {
            handle,
            node_id: NodeId(4),
            from_frames: 64,
            to_frames: 128,
        }]
    );
    let log = take_log();
    assert!(
        !log.iter()
            .any(|l| l == "stop" || l == "deactivate" || l.starts_with("activate")),
        "{log:?}"
    );
    assert_eq!(kernel.latency_frames(), 128);
    assert!(!kernel.restart_requested());
    assert!(host.pending_restarts().unwrap().is_empty());
    assert!(host.restart_pending_in_place().unwrap().is_empty());
    assert_eq!(block(&mut kernel, &[], 64), 0.25);

    // Announced together with a restart request, it is a restart.
    announce_latency(&instance, 96);
    let clap_host = &instance.shared.host;
    // SAFETY: the host vtable outlives the instance.
    unsafe { clap_host.request_restart.unwrap()(clap_host) };
    assert!(host.take_latency_changes().unwrap().is_empty());
    assert_eq!(host.pending_restarts().unwrap(), [handle]);
    assert_eq!(
        host.restart_pending_in_place().unwrap(),
        [PluginRestart {
            handle,
            node_id: NodeId(4),
            from_frames: 128,
            to_frames: 96,
        }]
    );
    assert!(take_log().iter().any(|l| l == "deactivate"));
    assert_eq!(kernel.latency_frames(), 96);
    assert!(!kernel.restart_requested());

    LATENCY_FRAMES.set(64);
    drop(kernel);
    drop(instance);
    host.deactivate(handle).unwrap();
    host.unload(handle).unwrap();
    take_log();
}
