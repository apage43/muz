//! `Muz2.clap` processes as the engine does: subnormal floats are zero, and
//! host parameter changes glide with the engine's live policy.

use crate::*;
use muz_types::*;

const RATE: u32 = 48_000;

fn fx(type_id: &str) -> Muz2ClapInstance {
    let mut plugin = Muz2ClapInstance::new(Muz2PluginKind::Fx, RATE).unwrap();
    let mut state = plugin.state();
    state.type_id = type_id.to_owned();
    state.params.clear();
    plugin.load_device_state(state).unwrap();
    plugin
}

/// The engine runs every kernel with flush-to-zero and denormals-are-zero,
/// so a subnormal input is silence to it. The plugin must hear it the same
/// way, whatever float mode the host's audio thread is in.
#[test]
fn subnormal_input_is_silence_as_in_the_engine() {
    let mut plugin = fx("fx.gain");
    let input = vec![1.0e-40_f32; 512];
    let (mut left, mut right) = (vec![1.0_f32; 512], vec![1.0_f32; 512]);
    plugin.process(&[], Some([&input, &input]), None, [&mut left, &mut right]);
    assert!(
        left.iter().chain(&right).all(|&v| v == 0.0),
        "subnormal input reached the output"
    );
}

const FRAMES: usize = 4096;
/// Frame of the host's parameter change, inside the third 512-frame block.
const CHANGE: usize = 1100;

/// `fx.gain` on a constant input, with the host changing `param` to `value`
/// at `at`; plays in 512-frame blocks.
fn hosted_gain(at: usize, param: u16, value: f64) -> Vec<f32> {
    let mut plugin = fx("fx.gain");
    let input = vec![0.5_f32; FRAMES];
    let mut out = vec![0.0_f32; FRAMES];
    let mut right = vec![0.0_f32; FRAMES];
    for start in (0..FRAMES).step_by(512) {
        let events: Vec<Muz2Event> = (start..start + 512)
            .contains(&at)
            .then(|| Muz2Event {
                offset: (at - start) as u32,
                kind: Muz2EventKind::ParamValue {
                    param: ParamIdx(param),
                    value,
                },
            })
            .into_iter()
            .collect();
        plugin.process(
            &events,
            Some([&input[start..start + 512], &input[start..start + 512]]),
            None,
            [&mut out[start..start + 512], &mut right[start..start + 512]],
        );
    }
    out
}

/// The same input through the bare kernel, sent `kind` at `at` in one call.
fn native_gain(at: usize, kind: GestureKind) -> Vec<f32> {
    let spec = muz_types::builtin_device_spec("fx.gain").unwrap();
    let instance = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "fx.gain".into(),
        spec,
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let mut kernel = muz_kernels::instantiate_kernel(&instance, RATE).unwrap();
    kernel.reset(RATE);
    let input = vec![0.5_f32; FRAMES];
    let (mut left, mut right) = (vec![0.0_f32; FRAMES], vec![0.0_f32; FRAMES]);
    kernel.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: 0,
            frames: FRAMES as u32,
        },
        &[GestureEvent {
            sample_offset: at as u32,
            kind,
        }],
        &mut muz_rt::AudioBlock {
            inputs: &[&input, &input],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: FRAMES,
            sample_rate: RATE,
        },
    );
    left
}

fn largest_step(signal: &[f32]) -> f32 {
    signal
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// A host's move of a continuous parameter glides over the live ramp, as a
/// desk knob does, instead of stepping as a bare `ParamSet` would.
#[test]
fn a_host_parameter_change_glides_like_a_live_move() {
    let hosted = hosted_gain(CHANGE, 0, -24.0);
    let stepped = native_gain(
        CHANGE,
        GestureKind::ParamSet {
            param: ParamIdx(0),
            value: -24.0,
        },
    );
    let jump = largest_step(&stepped);
    assert!(jump > 0.4, "the bare set should step ({jump})");
    assert!(
        // The glide spreads the move over the live ramp, so no sample
        // moves by more than a small fraction of the step.
        largest_step(&hosted) < jump / 100.0,
        "the host change steps by {} (a bare set steps by {jump})",
        largest_step(&hosted)
    );
    // Exactly the shared live policy, sample for sample.
    let spec = muz_types::builtin_device_spec("fx.gain").unwrap();
    let live = native_gain(
        CHANGE,
        live_param_gesture(Some(spec.params[0].scale), ParamIdx(0), -24.0, RATE),
    );
    assert_eq!(hosted, live);
    // Both reach the same level.
    assert_eq!(hosted[FRAMES - 1], stepped[FRAMES - 1]);
}

/// A toggle switches at once, and a value set before anything plays is the
/// starting state, not a glide.
#[test]
fn toggles_and_starting_values_are_set_at_once() {
    let invert = |value: f32| GestureKind::ParamSet {
        param: ParamIdx(1),
        value,
    };
    assert_eq!(
        hosted_gain(CHANGE, 1, 1.0),
        native_gain(CHANGE, invert(1.0))
    );
    let start = GestureKind::ParamSet {
        param: ParamIdx(0),
        value: -24.0,
    };
    assert_eq!(hosted_gain(0, 0, -24.0), native_gain(0, start));
}

/// `fx.gain` on a constant input in 512-frame blocks from frame `from` to
/// `to`, with `before` called on the plugin ahead of the block at `at`.
fn gain_blocks(
    plugin: &mut Muz2ClapInstance,
    from: usize,
    to: usize,
    at: usize,
    mut before: impl FnMut(&mut Muz2ClapInstance) -> Vec<Muz2Event>,
) -> Vec<f32> {
    let input = vec![0.5_f32; 512];
    let mut out = Vec::new();
    for start in (from..to).step_by(512) {
        let events = if start == at {
            before(plugin)
        } else {
            Vec::new()
        };
        let (mut left, mut right) = (vec![0.0_f32; 512], vec![0.0_f32; 512]);
        plugin.process(
            &events,
            Some([&input, &input]),
            None,
            [&mut left, &mut right],
        );
        out.extend(left);
    }
    out
}

/// A change the host flushes between blocks (`params.flush`) glides as one
/// sent inside a block does.
#[test]
fn a_flushed_parameter_change_glides_like_a_live_move() {
    let mut plugin = fx("fx.gain");
    let hosted = gain_blocks(&mut plugin, 0, FRAMES, 1024, |p| {
        p.queue_param(ParamIdx(0), -24.0);
        Vec::new()
    });
    let spec = muz_types::builtin_device_spec("fx.gain").unwrap();
    let live = native_gain(
        1024,
        live_param_gesture(Some(spec.params[0].scale), ParamIdx(0), -24.0, RATE),
    );
    assert_eq!(hosted, live);
}

/// A device restored from a snapshot continues exactly as the one it was
/// taken from: a later host change glides on both (the restored device is
/// not at the start of its stream), and a glide still queued when the
/// snapshot was taken plays on the restored device.
#[test]
fn a_restored_snapshot_continues_host_changes_as_the_original() {
    const TAKEN: usize = 1536;
    let change = |_: &mut Muz2ClapInstance| {
        vec![Muz2Event {
            offset: 0,
            kind: Muz2EventKind::ParamValue {
                param: ParamIdx(0),
                value: -24.0,
            },
        }]
    };
    let none = |_: &mut Muz2ClapInstance| Vec::new();
    let restore = |original: &Muz2ClapInstance| {
        let mut restored = Muz2ClapInstance::new(Muz2PluginKind::Fx, RATE).unwrap();
        restored
            .load_state(&original.save_state_with_snapshot().unwrap())
            .unwrap();
        restored
    };

    let mut original = fx("fx.gain");
    gain_blocks(&mut original, 0, TAKEN, usize::MAX, none);
    let mut restored = restore(&original);
    let a = gain_blocks(&mut original, TAKEN, FRAMES, TAKEN, change);
    let b = gain_blocks(&mut restored, TAKEN, FRAMES, TAKEN, change);
    assert!(largest_step(&a) < 0.01, "the original steps");
    assert_eq!(a, b);

    let mut original = fx("fx.gain");
    gain_blocks(&mut original, 0, TAKEN, usize::MAX, none);
    original.queue_param(ParamIdx(0), -24.0);
    let mut restored = restore(&original);
    let a = gain_blocks(&mut original, TAKEN, FRAMES, usize::MAX, none);
    let b = gain_blocks(&mut restored, TAKEN, FRAMES, usize::MAX, none);
    assert!(largest_step(&a) < 0.01, "the queued change steps");
    assert!(a[a.len() - 1] < 0.1, "the queued change is lost");
    assert_eq!(a, b);
}
