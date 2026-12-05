//! A VST3 `restartComponent` that needs a new activation reaches the graph
//! owner; one that only refreshes values or titles does not.

use super::*;

#[test]
fn restart_component_flags_decide_whether_a_restart_is_pending() {
    let module = module();
    let mut host = MainThreadHost::new();
    let controller = Vst3Controller::from_module(&module, CID_HEX).unwrap();
    let instance = controller.instance.clone();
    let handle = host.attach(Box::new(controller)).unwrap();
    let kernel = host
        .activate(handle, ActivationConfig::default(), NodeId(6), 0)
        .unwrap();
    assert_eq!(kernel.latency_frames(), 32);
    let handler = &instance.objects.handler;

    // Value, title and MIDI CC refreshes need no new activation.
    for flags in [
        RestartFlags_::kParamValuesChanged,
        RestartFlags_::kParamTitlesChanged,
        RestartFlags_::kMidiCCAssignmentChanged,
    ] {
        // SAFETY: the handler outlives the call.
        assert_eq!(
            unsafe { handler.restartComponent(flags as int32) },
            kResultOk
        );
        assert!(!kernel.restart_requested(), "flags {flags:#x}");
    }
    assert!(host.pending_restarts().unwrap().is_empty());

    // A latency change, combined with a value refresh, does.
    LATENCY_SAMPLES.set(80);
    let flags = RestartFlags_::kLatencyChanged | RestartFlags_::kParamValuesChanged;
    // SAFETY: the handler outlives the call.
    unsafe { handler.restartComponent(flags as int32) };
    let mut seen = false;
    assert_eq!(heap_ops_during(|| seen = kernel.restart_requested()), 0);
    assert!(seen);
    assert_eq!(host.pending_restarts().unwrap(), [handle]);
    assert_eq!(
        host.reactivate(handle).err(),
        Some(HostError::KernelAttached)
    );
    drop(kernel);
    let kernel = host.reactivate(handle).unwrap();
    assert_eq!(kernel.latency_frames(), 80);
    assert_eq!(kernel.node_id(), NodeId(6));
    assert!(!kernel.restart_requested());
    assert!(host.pending_restarts().unwrap().is_empty());

    // So do a bus layout change, a reload and a new parameter id mapping.
    for flags in [
        RestartFlags_::kIoChanged,
        RestartFlags_::kReloadComponent,
        RestartFlags_::kParamIDMappingChanged,
    ] {
        // SAFETY: the handler outlives the call.
        unsafe { handler.restartComponent(flags as int32) };
        assert!(kernel.restart_requested(), "flags {flags:#x}");
        instance
            .objects
            .handler
            .restart_requested
            .store(false, Ordering::Release);
    }

    LATENCY_SAMPLES.set(32);
    drop(kernel);
    drop(instance);
    host.deactivate(handle).unwrap();
    host.unload(handle).unwrap();
    take_log();
}
