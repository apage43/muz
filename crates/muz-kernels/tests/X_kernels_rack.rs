//! Automation reaches devices inside an `fx.rack` through the rack's
//! flattened (branch, device, parameter) index.
#![allow(non_snake_case)]

use muz_kernels::RackKernel;
use muz_rt::{AudioBlock, AudioKernel};
use muz_types::devices::param::{fx_gain, fx_rack};
use muz_types::*;

const RATE: u32 = 48_000;

fn gain(node: u32) -> DeviceInstanceSpec {
    DeviceInstanceSpec {
        node_id: NodeId(node),
        path: format!("g{node}"),
        spec: builtin_device_spec(fx_gain::TYPE_ID).unwrap(),
        param_values: vec![],
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    }
}

/// Two parallel branches of unity gain: branch 0 holds two gains, branch 1 one.
fn rack() -> RackSpec {
    RackSpec {
        branches: vec![
            RackBranchSpec {
                devices: vec![gain(1), gain(2)],
                ..RackBranchSpec::default()
            },
            RackBranchSpec {
                devices: vec![gain(3)],
                ..RackBranchSpec::default()
            },
        ],
        ..RackSpec::default()
    }
}

fn process(kernel: &mut RackKernel, events: &[GestureEvent], frames: usize) -> Vec<f32> {
    let input = vec![0.5; frames];
    let (mut l, mut r) = (vec![0.; frames], vec![0.; frames]);
    let _ = kernel.process(
        TransportSlice {
            start_frame: 0,
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            frames: frames as u32,
        },
        events,
        &mut AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut [&mut l, &mut r],
            frames,
        },
    );
    assert_eq!(l, r);
    l
}

#[test]
fn X_kernels_rack_parameters_flatten_branch_by_branch() {
    let spec = rack();
    let base = RackSpec::INNER_PARAM_BASE;
    assert_eq!(usize::from(base), fx_rack::COUNT);
    let gain_db = ParamIdx(fx_gain::GAIN_DB as u16);
    let invert = ParamIdx(fx_gain::INVERT as u16);
    let width = fx_gain::COUNT as u16;
    assert_eq!(spec.inner_param(0, 0, gain_db), Some(ParamIdx(base)));
    assert_eq!(
        spec.inner_param(0, 1, invert),
        Some(ParamIdx(base + width + 1))
    );
    assert_eq!(
        spec.inner_param(1, 0, gain_db),
        Some(ParamIdx(base + 2 * width))
    );
    for (b, d, p) in [(0, 0, gain_db), (0, 1, invert), (1, 0, gain_db)] {
        let flat = spec.inner_param(b, d, p).unwrap();
        assert_eq!(spec.locate_inner_param(flat), Some((b, d, p)));
    }
    // No such device or parameter; the rack's own parameters; past the end.
    assert_eq!(spec.inner_param(1, 1, gain_db), None);
    assert_eq!(spec.inner_param(0, 0, ParamIdx(9)), None);
    assert_eq!(
        spec.locate_inner_param(ParamIdx(fx_rack::GAIN_DB as u16)),
        None
    );
    assert_eq!(spec.locate_inner_param(ParamIdx(base + 3 * width)), None);
}

#[test]
fn X_kernels_automation_reaches_a_device_inside_a_rack() {
    let spec = rack();
    let mut kernel = RackKernel::from_spec(NodeId(10), RATE, &spec).unwrap();
    kernel.reset(RATE);
    // Both branches pass the input: 0.5 + 0.5.
    let steady = process(&mut kernel, &[], 512);
    assert!((steady[511] - 1.0).abs() < 1e-6, "{}", steady[511]);

    // Silence the gain in branch 1 at frame 300 of a 600-frame block (it
    // spans more than one internal tile), then ramp the first gain of branch 0
    // up 6 dB from frame 400.
    let silence = spec
        .inner_param(1, 0, ParamIdx(fx_gain::GAIN_DB as u16))
        .unwrap();
    let boost = spec
        .inner_param(0, 0, ParamIdx(fx_gain::GAIN_DB as u16))
        .unwrap();
    let events = [
        GestureEvent {
            sample_offset: 300,
            kind: GestureKind::ParamSet {
                param: silence,
                value: -160.,
            },
        },
        GestureEvent {
            sample_offset: 400,
            kind: GestureKind::ParamLinearRamp {
                param: boost,
                target: 20. * 2f32.log10(),
                duration_frames: 100,
            },
        },
    ];
    let mut kernel = RackKernel::from_spec(NodeId(10), RATE, &spec).unwrap();
    kernel.reset(RATE);
    let out = process(&mut kernel, &events, 600);
    assert!(
        (out[299] - 1.0).abs() < 1e-6,
        "before the set: {}",
        out[299]
    );
    assert!((out[300] - 0.5).abs() < 1e-6, "at the set: {}", out[300]);
    assert!((out[399] - 0.5).abs() < 1e-6, "{}", out[399]);
    assert!(
        (out[599] - 1.0).abs() < 1e-4,
        "after the ramp: {}",
        out[599]
    );
}
