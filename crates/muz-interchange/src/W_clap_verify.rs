//! Native devices whose `DAWProject` hand-off through `Muz2.clap` would not
//! sound as rendered are reported, so `--strict` refuses them.

use crate::*;
use muz_score::{CompiledWorkspace, compile_source_str};

fn compile(source: &str) -> CompiledWorkspace {
    compile_source_str("probe.mz", source).expect("fixture compiles")
}

fn report(ws: &CompiledWorkspace) -> FidelityReport {
    let dir = tempfile::tempdir().unwrap();
    export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &DawProjectOptions::default(),
        &dir.path().join("x.dawproject"),
    )
    .unwrap()
}

fn losses(report: &FidelityReport) -> Vec<(&str, &str)> {
    report
        .non_exact()
        .iter()
        .map(|i| (i.code.as_str(), i.node_path.as_str()))
        .collect()
}

/// A rack's branches live outside the parameters, voice mode, patch and
/// asset path the `Muz2.clap` state carries; hosted, it would be an empty rack.
#[test]
fn a_rack_built_from_branches_is_reported_as_unhosted() {
    let ws = compile(
        r#"piece racks
meter 4/4
tempo 120bpm
key C major
form a:1

let boost = rack([[fx("fx.gain", { gain_db: 6dB })]], mods = [], mix = 1.0)
part line in a : Poly = score { | c4:q e4:q g4:q c5:q | }

track line_trk = line -> synth.studio () -> boost -> master @ 0dB
"#,
    );
    let rack = ws
        .topology
        .devices
        .iter()
        .find(|d| d.spec.type_id == "fx.rack")
        .expect("the rack is a device");
    assert!(rack.extra.as_ref().is_some_and(|e| e.rack.is_some()));
    // The state really does lose the branches.
    let mut restored = rack.clone();
    restored.extra = None;
    DeviceState::from_instance(rack)
        .apply_to_instance(&mut restored)
        .unwrap();
    assert!(restored.extra.is_none());

    let report = report(&ws);
    assert_eq!(
        losses(&report),
        [("device.unhosted_spec", rack.path.as_str())]
    );
    assert!(!report.passes_strict());
}

/// The renderer steps a per-note curve; a host ramps between its points. A
/// curve on a lane the device reads is reported; a flat curve, or one on a
/// lane the device ignores, sounds the same either way.
#[test]
fn ramped_note_expression_on_a_lane_the_device_reads_is_reported() {
    let ws = compile(
        r#"piece ramps
meter 4/4
tempo 120bpm
key C major
form a:1

part swell in a : Poly = score { | c4:h e4:h | }.express({ volume: [[0, 0.3], [1, 0.9]] })
part flat in a : Poly = score { | c4:h e4:h | }.express({ volume: [[0, 0.6], [1, 0.6]] })
part ignored in a : Poly = score { | c4:h e4:h | }.express({ brightness: [[0, 0.2], [1, 0.9]] })
part bright in a : Poly = score { | c4:h e4:h | }.express({ brightness: [[0, 0.2], [1, 0.9]] })
part ext in a : Poly = score { | c4:h e4:h | }.express({ volume: [[0, 0.3], [1, 0.9]] })

track swell_trk = swell -> synth.studio () -> master @ 0dB
track flat_trk = flat -> synth.studio () -> master @ 0dB
track ignored_trk = ignored -> synth.studio () -> master @ 0dB
track bright_trk = bright -> synth.bowed_string () -> master @ 0dB
track ext_trk = ext -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    let report = report(&ws);
    let mut ramped: Vec<_> = losses(&report)
        .into_iter()
        .filter(|(code, _)| *code == "note.expression_ramped")
        .map(|(_, part)| part)
        .collect();
    ramped.dedup();
    assert_eq!(ramped, ["swell", "bright"]);
}

/// Renders two notes of `spec` whose tones are numbered from `first_tone`;
/// `None` for an instrument that cannot be built without an asset (those
/// export as `device.asset_external` anyway).
fn render_tones(spec: &muz_types::DeviceSpec, first_tone: u64) -> Option<Vec<f32>> {
    use muz_types::*;
    const FRAMES: usize = 9_600;
    let instance = DeviceInstanceSpec {
        node_id: NodeId(1),
        path: "probe".into(),
        spec: spec.clone(),
        param_values: Vec::new(),
        voice_mode: VoiceMode::Poly,
        patch: None,
        asset_path: None,
        plugin_bundle_id: None,
        extra: None,
    };
    let mut kernel = muz_kernels::instantiate_kernel(&instance, 48_000).ok()?;
    kernel.reset(48_000);
    let mut gestures = Vec::new();
    for (slot, pitch) in [(0u16, 38.0), (1, 60.0)] {
        let tone = DefId(first_tone + u64::from(slot));
        gestures.push(GestureEvent {
            sample_offset: 0,
            kind: GestureKind::NoteOn {
                voice_slot: slot,
                voicing_id: tone,
                tone_id: tone,
                pitch_midi: pitch,
                velocity: 0.8,
            },
        });
        gestures.push(GestureEvent {
            sample_offset: 4_800,
            kind: GestureKind::NoteOff {
                voice_slot: slot,
                tone_id: tone,
                release_velocity: 0.0,
            },
        });
    }
    gestures.sort_by_key(|g| g.sample_offset);
    let silence = vec![0.0; FRAMES];
    let (mut left, mut right) = (vec![0.0; FRAMES], vec![0.0; FRAMES]);
    kernel.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: 0,
            frames: FRAMES as u32,
        },
        &gestures,
        &mut muz_rt::AudioBlock {
            inputs: &[&silence, &silence],
            sidechain: &[],
            outputs: &mut [&mut left, &mut right],
            frames: FRAMES,
            sample_rate: 48_000,
        },
    );
    left.extend(right);
    Some(left)
}

/// The exporter's list of instruments that vary notes by tone identity is
/// exactly the set whose output changes when only the tone ids change.
#[test]
fn the_tone_seeded_instruments_are_those_whose_sound_follows_the_tone_id() {
    let mut seeded: Vec<String> = muz_types::builtin_device_specs()
        .into_iter()
        .filter(|spec| spec.category == muz_types::DeviceCategory::Instrument)
        .filter(
            |spec| match (render_tones(spec, 1), render_tones(spec, 0x5eed_0000_0101)) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            },
        )
        .map(|spec| spec.type_id)
        .collect();
    seeded.sort();
    assert_eq!(seeded, crate::dawproject::TONE_SEEDED_DEVICES);
}

/// A host cannot carry the renderer's tone ids, so parts on those
/// instruments are reported; other native instruments are not.
#[test]
fn parts_on_tone_seeded_instruments_are_reported() {
    let ws = compile(
        r#"piece seeds
meter 4/4
tempo 120bpm
key C major
form a:1

part bowed in a : Poly = score { | c4:h e4:h | }
part beat in a : Poly = score { | c2:q d2:q c2:q d2:q | }
part keys in a : Poly = score { | c4:h e4:h | }
part ext in a : Poly = score { | c4:h e4:h | }

track bowed_trk = bowed -> synth.bowed_string () -> master @ 0dB
track beat_trk = beat -> synth.drums () -> master @ 0dB
track keys_trk = keys -> synth.studio () -> master @ 0dB
track ext_trk = ext -> clap("/opt/plugins/Example.clap", {}) -> master @ 0dB
"#,
    );
    let report = report(&ws);
    let seeded: Vec<_> = losses(&report)
        .into_iter()
        .filter(|(code, _)| *code == "note.tone_identity")
        .map(|(_, part)| part)
        .collect();
    assert_eq!(seeded, ["bowed", "beat"]);
}

/// A controller value is exact only when the 7-bit step a host sends reads
/// back as the very value the renderer sends, not merely close to a step.
#[test]
fn a_controller_value_near_a_step_is_still_quantized() {
    let ws = compile(
        r#"piece near_steps
meter 4/4
tempo 120bpm
key C major
form a:1

part near in a : Poly { score { | c4:q@cc(1, 0.50394) e4:q g4:q c5:q | } }
part step in a : Poly { score { | c4:q@cc(1, 0.503937) e4:q g4:q c5:q | } }

track near_trk = near -> synth.studio () -> master @ 0dB
track step_trk = step -> synth.studio () -> master @ 0dB
"#,
    );
    assert_eq!(losses(&report(&ws)), [("gesture.cc_quantized", "near")]);
}
