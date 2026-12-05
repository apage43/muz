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
