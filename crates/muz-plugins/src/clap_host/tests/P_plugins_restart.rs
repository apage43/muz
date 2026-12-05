//! A plugin's restart request reaches the graph owner and is honoured by a
//! safe deactivate / activate cycle that reads the new latency.

use super::*;

fn request_restart(instance: &ClapInstance, latency: u32) {
    LATENCY_FRAMES.set(latency);
    let host = &instance.shared.host;
    // SAFETY: the host vtable outlives the instance.
    unsafe { host.request_restart.unwrap()(host) };
}

#[test]
fn latency_change_is_surfaced_and_reactivation_reads_it() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let mut kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(4), 9)
        .unwrap();
    assert_eq!(kernel.latency_frames(), 64);
    assert!(!kernel.restart_requested());
    assert!(host.pending_restarts().unwrap().is_empty());
    take_log();

    request_restart(&instance, 128);
    // Visible to the audio side without allocating, and to the main thread.
    let mut seen = false;
    assert_eq!(heap_ops_during(|| seen = kernel.restart_requested()), 0);
    assert!(seen);
    assert_eq!(host.pending_restarts().unwrap(), [handle]);
    // The old kernel keeps processing its old configuration meanwhile.
    assert_eq!(block(&mut kernel, &[], 64), 0.25);
    assert_eq!(kernel.latency_frames(), 64);

    // Never reconfigured while its processor is alive.
    assert_eq!(
        host.reactivate(handle).err(),
        Some(HostError::KernelAttached)
    );
    take_log();
    drop(kernel);
    let mut kernel = host.reactivate(handle).unwrap();
    let log = take_log();
    let deactivated = log.iter().position(|l| l == "deactivate").unwrap();
    let activated = log
        .iter()
        .position(|l| l == "activate 48000 1 256")
        .unwrap();
    assert!(deactivated < activated, "{log:?}");
    assert_eq!(kernel.latency_frames(), 128);
    assert_eq!(kernel.node_id(), NodeId(4));
    assert!(!kernel.restart_requested());
    assert!(host.pending_restarts().unwrap().is_empty());
    assert_eq!(block(&mut kernel, &[], 64), 0.25);

    LATENCY_FRAMES.set(64);
    drop(kernel);
    drop(instance);
    host.deactivate(handle).unwrap();
    host.unload(handle).unwrap();
    take_log();
}

#[test]
fn a_parameter_info_rescan_also_requests_a_restart() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(1), 0)
        .unwrap();
    // SAFETY: the host answers with the vtable for this id.
    let params = unsafe {
        let host = &instance.shared.host;
        &*host.get_extension.unwrap()(host, CLAP_EXT_PARAMS.as_ptr()).cast::<clap_host_params>()
    };
    let host_ptr: *const clap_host = &instance.shared.host;
    // SAFETY: the host outlives the call.
    unsafe { params.rescan.unwrap()(host_ptr, clap_sys::ext::params::CLAP_PARAM_RESCAN_VALUES) };
    assert!(
        !kernel.restart_requested(),
        "a value rescan needs no restart"
    );
    unsafe { params.rescan.unwrap()(host_ptr, CLAP_PARAM_RESCAN_INFO) };
    assert!(kernel.restart_requested());
    assert_eq!(host.pending_restarts().unwrap(), [handle]);
    drop(kernel);
    drop(instance);
    host.reactivate(handle).unwrap();
    take_log();
}

#[test]
fn a_latency_announced_during_activation_is_no_restart_request() {
    let mut host = MainThreadHost::new();
    let controller = ClapController::from_module(module(), "test.gain").unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    // CLAP allows `latency.changed` only inside `activate`, which is where
    // plugins call it; the host reads the latency right afterwards.
    ANNOUNCE_LATENCY.set(true);
    LATENCY_FRAMES.set(96);
    let kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(2), 0)
        .unwrap();
    assert_eq!(kernel.latency_frames(), 96);
    assert!(
        !kernel.restart_requested(),
        "an announcement inside activate must not ask for another activation"
    );
    assert!(host.pending_restarts().unwrap().is_empty());
    // Reactivating does not start an endless restart cycle either.
    drop(kernel);
    let kernel = host.reactivate(handle).unwrap();
    assert!(!kernel.restart_requested());
    assert!(host.pending_restarts().unwrap().is_empty());

    // A request made after activation is still surfaced.
    request_restart(&instance, 96);
    assert!(kernel.restart_requested());

    ANNOUNCE_LATENCY.set(false);
    LATENCY_FRAMES.set(64);
    drop(kernel);
    drop(instance);
    host.deactivate(handle).unwrap();
    host.unload(handle).unwrap();
    take_log();
}
