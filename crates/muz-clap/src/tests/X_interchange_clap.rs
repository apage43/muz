//! `Muz2.clap` processes as the engine does: subnormal floats are zero, and
//! host parameter changes glide with the engine's live policy.

use crate::*;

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
