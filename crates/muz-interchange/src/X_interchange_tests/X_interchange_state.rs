//! A patch's state carries the parameter schemas `Muz2.clap` hosts it with:
//! the scales, ranges and defaults the compiler gave it, not ones guessed
//! from the saved values.

use super::*;

const PIECE: &str = r#"piece schema
meter 4/4
tempo 120bpm
key C major
form a:1

patch reed(cutoff: Freq = 1.8kHz, level: Db = -6dB, drive: Ratio = 20%) : Instrument {
  node flt = filter.svf_lp(osc.saw(note.freq), cutoff, q = 0.9)
  out stereo(tanh(flt * (1 + drive)) * db_to_lin(level) * note.vel)
}

part line in a : Poly {
  score {
    | c4:q e4:q g4:h |
  }
}

track line_trk = line -> reed(cutoff = 2.4kHz) -> master
"#;

fn patch_instance(ws: &CompiledWorkspace) -> &DeviceInstanceSpec {
    ws.topology
        .devices
        .iter()
        .find(|d| d.patch.is_some())
        .expect("the patch device")
}

#[test]
fn a_patch_state_carries_its_parameter_schemas() {
    let ws = compile(PIECE);
    let instance = patch_instance(&ws);
    let state = DeviceState::from_instance(instance);
    let loaded = DeviceState::from_chunk(&state.to_chunk().unwrap()).unwrap();
    assert_eq!(loaded, state);
    let hosted = loaded.host_spec(true);
    assert_eq!(hosted.category, DeviceCategory::Instrument);
    assert_eq!(hosted.params, instance.spec.params);
    assert!(matches!(
        hosted.params[0].scale,
        ParamScale::LogHz { max_hz, .. } if max_hz > 2_400.0
    ));
    assert!(matches!(hosted.params[1].scale, ParamScale::Decibel { .. }));

    // A built-in type's schema is the catalogue's.
    let builtin = ws
        .topology
        .devices
        .iter()
        .find(|d| d.patch.is_none() && builtin_device_spec(&d.spec.type_id).is_some())
        .unwrap();
    let state = DeviceState::from_instance(builtin);
    assert!(state.param_specs.is_empty());
    assert_eq!(state.host_spec(false).params, builtin.spec.params);
}

#[test]
fn a_patch_state_without_a_parameter_schema_is_refused() {
    let ws = compile(PIECE);
    let mut state = DeviceState::from_instance(patch_instance(&ws));
    state.param_specs.retain(|p| p.id != "level");
    assert_eq!(
        state.to_chunk(),
        Err(DeviceStateError::MissingParamSpec { index: 1 })
    );

    let mut builtin = DeviceState::from_instance(patch_instance(&ws));
    builtin.type_id = "fx.gain".into();
    builtin.patch = None;
    builtin.params.clear();
    assert_eq!(
        builtin.validate(),
        Err(DeviceStateError::BuiltinParamSpecs {
            type_id: "fx.gain".into()
        })
    );
}

#[test]
fn beat_bindings_survive_device_state_and_only_change_the_time_control() {
    let ws = compile(
        "piece timed\ntempo 137bpm\nform a:1\npart p = note(C4, 1beats)\ntrack t = p -> synth.studio() -> [fx.delay(time = 1beats), fx.stutter(slice = 0.5beats)] -> master\n",
    );
    let mut count = 0;
    for dev in &ws.topology.devices {
        if !matches!(dev.spec.type_id.as_str(), "fx.delay" | "fx.stutter") {
            continue;
        }
        count += 1;
        let state = DeviceState::from_instance(dev);
        assert_eq!(state.param_specs.len(), 1);
        let mut loaded = DeviceState::from_chunk(&state.to_chunk().unwrap()).unwrap();
        let mut target = dev.clone();
        target.spec = builtin_device_spec(&state.type_id).unwrap();
        loaded.apply_to_instance(&mut target).unwrap();
        assert_eq!(target.spec, dev.spec);
        assert_eq!(loaded.host_spec(false), dev.spec);
        assert_eq!(target.param_values, dev.param_values);
        loaded.param_specs[0].id.push_str("_edited");
        assert!(matches!(
            loaded.validate(),
            Err(DeviceStateError::BuiltinParamSpecs { .. })
        ));
    }
    assert_eq!(count, 2);
}
