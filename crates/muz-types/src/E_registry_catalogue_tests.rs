#![allow(non_snake_case)]
//! Structural checks on the built-in device catalogue.

use crate::devices::param;
use crate::*;
use alloc::collections::BTreeSet;

#[test]
fn type_ids_and_param_ids_are_unique() {
    let mut ids = BTreeSet::new();
    for d in BUILTIN_DEVICES {
        assert!(ids.insert(d.type_id), "duplicate type_id {}", d.type_id);
        let mut names = BTreeSet::new();
        for p in d.params {
            assert!(
                names.insert(p.id),
                "{}: duplicate param {}",
                d.type_id,
                p.id
            );
        }
        assert!(!d.params.is_empty(), "{} has no parameters", d.type_id);
    }
}

#[test]
fn specs_follow_the_table() {
    let specs = builtin_device_specs();
    assert_eq!(specs.len(), BUILTIN_DEVICES.len());
    for (spec, d) in specs.iter().zip(BUILTIN_DEVICES) {
        assert_eq!(spec.type_id, d.type_id);
        assert_eq!(spec.category, d.category);
        assert_eq!(spec.sidechain_in_channels, d.sidechain_in_channels);
        assert_eq!(spec.audio_out_channels, 2);
        let instrument = matches!(
            d.category,
            DeviceCategory::Instrument | DeviceCategory::VocalSynth
        );
        assert_eq!(spec.audio_in_channels, if instrument { 0 } else { 2 });
        assert_eq!(spec.params.len(), d.params.len());
        for (i, (ps, p)) in spec.params.iter().zip(d.params).enumerate() {
            assert_eq!(ps.index, ParamIdx(i as u16));
            assert_eq!(ps.id, p.id);
            assert_eq!(ps.default_value.to_bits(), p.default_value.to_bits());
            assert_eq!(ps.scale, p.scale);
            assert_eq!(ps.automatable, p.automatable);
            assert_eq!(d.param(p.id).map(|(idx, _)| idx), Some(ps.index));
        }
        assert_eq!(builtin_device_spec(d.type_id).as_ref(), Some(spec));
        assert!(is_builtin_device(d.type_id));
    }
    assert!(!is_builtin_device("fx.nonexistent"));
    assert!(builtin_device_type_ids().eq(BUILTIN_DEVICES.iter().map(|d| d.type_id)));
}

#[test]
fn defaults_lie_inside_their_scales() {
    for d in BUILTIN_DEVICES {
        for p in d.params {
            let v = p.default_value;
            let ok = v.is_finite()
                && match p.scale {
                    ParamScale::Linear { min, max } => (min..=max).contains(&v),
                    ParamScale::LogHz { min_hz, max_hz } => (min_hz..=max_hz).contains(&v),
                    ParamScale::Decibel { min_db, max_db } => (min_db..=max_db).contains(&v),
                    ParamScale::Stepped { steps } => {
                        v >= 0. && v < f32::from(steps) && v.fract() == 0.
                    }
                    ParamScale::Boolean => v == 0. || v == 1.,
                };
            assert!(
                ok,
                "{}.{} default {v} outside {:?}",
                d.type_id, p.id, p.scale
            );
        }
    }
}

#[test]
fn max_param_count_covers_every_device() {
    let max = BUILTIN_DEVICES
        .iter()
        .map(|d| d.params.len())
        .max()
        .unwrap();
    assert_eq!(MAX_BUILTIN_PARAMS, max);
}

#[test]
fn index_constants_match_table_positions() {
    let check = |type_id: &str, ids: &[&str], count: usize| {
        let d = builtin_device(type_id).unwrap();
        assert_eq!(count, d.params.len(), "{type_id}");
        assert!(
            ids.iter().copied().eq(d.params.iter().map(|p| p.id)),
            "{type_id}"
        );
    };
    check(
        param::synth_studio::TYPE_ID,
        param::synth_studio::IDS,
        param::synth_studio::COUNT,
    );
    check(
        param::sampler_sfz::TYPE_ID,
        param::sampler_sfz::IDS,
        param::sampler_sfz::COUNT,
    );
    check(
        param::fx_gate::TYPE_ID,
        param::fx_gate::IDS,
        param::fx_gate::COUNT,
    );
    let studio = builtin_device("synth.studio").unwrap();
    assert_eq!(
        studio.param("release_s").unwrap().0,
        ParamIdx(param::synth_studio::RELEASE_S as u16)
    );
    assert_eq!(param::fx_comp::MAX_UP_DB, 10);
    assert_eq!(param::synth_string_instrument::GLIDE_MS, 17);
}

#[test]
fn studio_voiced_devices_share_one_parameter_layout() {
    // StudioSynthKernel serves all three type ids and reads its slots through
    // `param::synth_studio`, so their parameter ids must line up exactly.
    for id in ["sampler.clean_strat", "vocal.synth"] {
        let d = builtin_device(id).unwrap();
        assert!(
            d.params
                .iter()
                .map(|p| p.id)
                .eq(param::synth_studio::IDS.iter().copied()),
            "{id} does not share the synth.studio layout"
        );
    }
}

#[test]
fn native_units_round_trip_through_every_parameter_domain() {
    for device in BUILTIN_DEVICES {
        let spec = device.spec();
        for (decl, param) in device.params.iter().zip(&spec.params) {
            let d = param.domain;
            assert_eq!(d, decl.domain);
            assert_eq!(param.automatable, decl.automatable);
            let native = f64::from(param.default_value);
            for written in [
                None,
                Some(d.storage),
                Some(d.storage.canonical()),
                Some(d.display),
            ] {
                let shown = d.from_storage(native, written, None).unwrap();
                let restored = d.to_storage(shown, written, None).unwrap();
                assert_eq!(
                    restored as f32, param.default_value,
                    "{}.{}",
                    device.type_id, param.id
                );
            }
            if let ParamScale::Stepped { steps } = param.scale
                && !d.labels.choices().is_empty()
            {
                for step in 0..steps {
                    assert!(
                        d.labels.name(f32::from(step)).is_some(),
                        "{}.{} step {step}",
                        device.type_id,
                        param.id
                    );
                }
            }
            for &(label, idx) in d.labels.choices() {
                let ParamScale::Stepped { steps } = param.scale else {
                    panic!("{}", param.id)
                };
                assert!(idx >= 0.0 && idx < f32::from(steps));
                assert_eq!(d.labels.index(label), Some(idx));
                assert_eq!(d.labels.index(d.labels.name(idx).unwrap()), Some(idx));
            }
            if d.time == TimePolicy::Tempo {
                assert_eq!(d.storage, ParamUnit::Seconds);
                assert_eq!(d.to_storage(1.0, Some(ParamUnit::Beats), None), None);
                let value = d
                    .to_storage(1.0, Some(ParamUnit::Beats), Some(120.0))
                    .unwrap();
                assert_eq!(value, 0.5);
                assert_eq!(
                    d.from_storage(value, Some(ParamUnit::Beats), Some(120.0)),
                    Some(1.0)
                );
            }
        }
    }
}

#[test]
fn native_inputs_and_typed_sources_use_reversible_mappings() {
    use ParamUnit::*;
    for (native, written, x, y) in [
        (Millis, Seconds, 0.5, 500.0),
        (Seconds, Millis, 500.0, 0.5),
        (Cents, Semitones, 0.2, 20.0),
        (Cents, Cents, 20.0, 20.0),
        (Semitones, Cents, 20.0, 0.2),
        (Scalar, Percent, 25.0, 0.25),
        (Hz, KHz, 2.0, 2000.0),
    ] {
        let d = ParamDomain::native(native);
        assert_eq!(d.to_storage(y, None, None), Some(y));
        assert_eq!(d.to_storage(x, Some(written), None), Some(y));
        assert_eq!(d.from_storage(y, Some(written), None), Some(x));
    }
}
