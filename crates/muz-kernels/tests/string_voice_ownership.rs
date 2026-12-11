use muz_gates::strings::{F0Search, PartialPeak, analyze_vibrato, estimate_f0, measure_partials};
use muz_kernels::{
    builtin_device_specs,
    string_instrument::{RawBowCommand, StringInstrumentKernel},
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_types::devices::param::synth_string_instrument as p;
use muz_types::{
    BowDirection, DefId, GestureEvent, GestureKind, NodeId, ParamIdx, ScoreTick, StringConstraint,
    StringHarmonic, StringLaneTarget, StringStroke, StringTechnique, TransportSlice,
};

const SR: u32 = 48_000;
const D: u8 = 2;
const G: u8 = 1;
const A: u8 = 3;
const PITCH_TOLERANCE_CENTS: f64 = 25.0;
type Timed = (usize, GestureKind);

fn frames(seconds: f64) -> usize {
    (seconds * f64::from(SR)).round() as usize
}

fn hz(pitch: f64) -> f64 {
    440.0 * 2f64.powf((pitch - 69.0) / 12.0)
}

fn engine(players: u8, vibrato: f32) -> StringInstrumentKernel {
    engine_with_mute(players, vibrato, 0.0)
}

fn engine_with_mute(players: u8, vibrato: f32, mute_grams: f32) -> StringInstrumentKernel {
    let spec = builtin_device_specs()
        .into_iter()
        .find(|s| s.type_id == p::TYPE_ID)
        .unwrap();
    let mut params = spec
        .params
        .iter()
        .map(|param| param.default_value)
        .collect::<Vec<_>>();
    params[p::FAMILY] = 2.0;
    params[p::TIER] = 0.0;
    params[p::PLAYERS] = f32::from(players);
    params[p::ROSIN] = 0.0;
    params[p::VIBRATO_DEPTH] = vibrato;
    params[p::MUTE_GRAMS] = mute_grams;
    params[p::ENSEMBLE_SPREAD] = 0.0;
    params[p::ENSEMBLE_DETUNE] = 0.0;
    params[p::ENSEMBLE_TIMING_MS] = 0.0;
    StringInstrumentKernel::with_params(NodeId(1), SR, &params)
}

fn on(at: f64, slot: u16, id: u64, pitch_midi: f64) -> Timed {
    (
        frames(at),
        GestureKind::NoteOn {
            voice_slot: slot,
            tone_id: DefId(id),
            voicing_id: DefId(71),
            pitch_midi,
            velocity: 0.8,
        },
    )
}

fn off(at: f64, slot: u16, id: u64) -> Timed {
    (
        frames(at),
        GestureKind::NoteOff {
            voice_slot: slot,
            tone_id: DefId(id),
            release_velocity: 0.0,
        },
    )
}

fn glide(
    at: f64,
    slot: u16,
    predecessor: u64,
    id: u64,
    target_pitch_midi: f64,
    seconds: f64,
) -> Timed {
    (
        frames(at),
        GestureKind::NoteGlide {
            voice_slot: slot,
            tone_id: DefId(id),
            voicing_id: DefId(72),
            target_pitch_midi,
            predecessor_tone_id: DefId(predecessor),
            glide_frames: frames(seconds) as u32,
            velocity: 0.8,
        },
    )
}

fn technique(
    at: f64,
    id: u64,
    constraint: StringConstraint,
    harmonic: StringHarmonic,
    stroke: StringStroke,
) -> Timed {
    (
        frames(at),
        GestureKind::StringTechniqueSet {
            tone_id: DefId(id),
            technique: StringTechnique {
                stroke: Some(stroke),
                string_constraint: constraint,
                harmonic,
                ..StringTechnique::default()
            },
        },
    )
}

fn arco(at: f64, id: u64, string: u8) -> Timed {
    technique(
        at,
        id,
        StringConstraint::Required(string),
        StringHarmonic::None,
        StringStroke::Legato,
    )
}

fn lane(at: f64, target: StringLaneTarget, param: usize, value: f32, seconds: f64) -> Timed {
    (
        frames(at),
        GestureKind::StringLaneRamp {
            target,
            param: ParamIdx(param as u16),
            value,
            duration_frames: frames(seconds) as u32,
        },
    )
}

fn render(
    kernel: &mut StringInstrumentKernel,
    from: usize,
    to: usize,
    block: usize,
    events: &[Timed],
) -> Vec<f32> {
    render_channel(kernel, from, to, block, events, false)
}

fn render_channel(
    kernel: &mut StringInstrumentKernel,
    from: usize,
    to: usize,
    block: usize,
    events: &[Timed],
    right: bool,
) -> Vec<f32> {
    let mut at = from;
    let mut signal = vec![0.0; to - from];
    let mut scratch = vec![0.0; block];
    let mut gestures = Vec::with_capacity(events.len());
    while at < to {
        let n = (to - at).min(block);
        gestures.clear();
        gestures.extend(events.iter().filter(|(t, _)| *t >= at && *t < at + n).map(
            |&(t, kind)| GestureEvent {
                sample_offset: (t - at) as u32,
                kind,
            },
        ));
        gestures.sort_by_key(|e| e.sample_offset);
        let output = &mut signal[at - from..at - from + n];
        let mut outputs: [&mut [f32]; 2] = if right {
            [&mut scratch[..n], output]
        } else {
            [output, &mut scratch[..n]]
        };
        let mut audio = AudioBlock {
            frames: n,
            inputs: &[],
            sidechain: &[],
            outputs: &mut outputs,
        };
        let ticks = |f: usize| ScoreTick(f as i64 * 40);
        let _ = kernel.process(
            TransportSlice {
                start_frame: at as u64,
                start_tick: ticks(at),
                end_tick: ticks(at + n),
                frames: n as u32,
            },
            &gestures,
            &mut audio,
        );
        at += n;
    }
    signal
}

fn partial(signal: &[f32], pitch: f64) -> PartialPeak {
    let expected = hz(pitch);
    measure_partials(signal, SR, &[expected], 0.038 * expected)[0]
}

fn band(signal: &[f32], pitch: f64) -> f64 {
    partial(signal, pitch).amplitude
}

fn window(samples: &[f32], start: f64, end: f64) -> &[f32] {
    &samples[frames(start)..frames(end)]
}

fn pitch_is_present(samples: &[f32], expected: f64) {
    let peak = partial(samples, expected);
    let cents = 1200.0 * (peak.hz / hz(expected)).log2();
    assert!(
        peak.amplitude > 4e-6 && cents.abs() < PITCH_TOLERANCE_CENTS,
        "{expected} MIDI: {peak:?}, {cents:+.1} cents"
    );
}

#[test]
fn held_dyad_uses_both_strings_and_releases_either_independently() {
    let isolated = [
        render(
            &mut engine(1, 0.0),
            0,
            frames(0.48),
            157,
            &[arco(0.0, 101, G), on(0.0, 0, 101, 47.0)],
        ),
        render(
            &mut engine(1, 0.0),
            0,
            frames(0.48),
            157,
            &[arco(0.0, 102, D), on(0.0, 1, 102, 52.0)],
        ),
    ];
    for (released, released_slot, gone, kept) in [(101, 0, 47.0, 52.0), (102, 1, 52.0, 47.0)] {
        let events = [
            arco(0.0, 102, D),
            on(0.0, 0, 101, 47.0),
            arco(0.0, 101, G),
            on(0.0, 1, 102, 52.0),
            off(0.50, released_slot, released),
        ];
        let audio = render(&mut engine(1, 0.0), 0, frames(0.98), 127, &events);
        let dyad = window(&audio, 0.20, 0.48);
        pitch_is_present(dyad, 47.0);
        pitch_is_present(dyad, 52.0);
        for (index, pitch) in [47.0, 52.0].into_iter().enumerate() {
            let other_leakage = band(window(&isolated[1 - index], 0.20, 0.48), pitch);
            let isolated_peak = band(window(&isolated[index], 0.20, 0.48), pitch);
            assert!(band(dyad, pitch) > (4.0 * other_leakage).max(0.15 * isolated_peak));
        }
        let tail = window(&audio, 0.70, 0.98);
        pitch_is_present(tail, kept);
        assert!(band(tail, kept) > 0.2 * band(dyad, kept));
        assert!(band(tail, gone) < 0.5 * band(dyad, gone));
    }
}

#[test]
fn held_drone_keeps_sounding_through_adjacent_glide_and_conflicting_third() {
    let events = [
        arco(0.0, 101, G),
        on(0.0, 0, 101, 47.0),
        arco(0.0, 102, D),
        on(0.0, 1, 102, 52.0),
        arco(0.45, 103, D),
        glide(0.45, 1, 102, 103, 55.0, 0.14),
        arco(0.47, 104, D),
        on(0.47, 2, 104, 62.0),
        off(0.55, 1, 102),
        off(0.63, 2, 104),
    ];
    let audio = render(&mut engine(1, 0.0), 0, frames(1.02), 193, &events);
    let before = window(&audio, 0.17, 0.44);
    pitch_is_present(before, 47.0);
    pitch_is_present(before, 52.0);
    let after = window(&audio, 0.75, 1.02);
    pitch_is_present(after, 47.0);
    pitch_is_present(after, 55.0);
    assert!(band(after, 62.0) < 0.12 * band(after, 55.0));
}

#[test]
fn constrained_unison_owns_two_strings_but_below_open_is_not_substituted() {
    let invalid = [arco(0.0, 51, D), on(0.0, 0, 51, 47.0)];
    let silent = render(&mut engine(1, 0.0), 0, frames(0.18), 167, &invalid);
    assert!(silent.iter().all(|&x| x == 0.0));
    let events = [
        technique(
            0.0,
            52,
            StringConstraint::Open,
            StringHarmonic::None,
            StringStroke::Legato,
        ),
        technique(
            0.0,
            53,
            StringConstraint::Stopped,
            StringHarmonic::None,
            StringStroke::Legato,
        ),
        on(0.0, 0, 52, 50.0),
        on(0.0, 1, 53, 50.0),
        lane(
            0.20,
            StringLaneTarget::ToneExpression(DefId(53)),
            3,
            2.0,
            0.05,
        ),
        off(0.48, 0, 52),
    ];
    let mut k = engine(1, 0.0);
    let audio = render(&mut k, 0, frames(0.78), 173, &events);
    let split = window(&audio, 0.29, 0.47);
    pitch_is_present(split, 50.0);
    pitch_is_present(split, 52.0);
    let surviving = window(&audio, 0.59, 0.78);
    pitch_is_present(surviving, 52.0);
    // A released open string can keep ringing, but the hair now bears only
    // on the stopped G string, whose independent bend still sounds.
    let bow = k.section().player(0).telemetry();
    assert_eq!(bow.string, usize::from(G));
    assert!(bow.bow_normal_force_n > 0.0);
}

#[test]
fn section_uses_disjoint_seats_then_regroups_and_drops_stale_commands() {
    for second_at in [0.0, 0.19] {
        let common = [
            arco(0.0, 101, G),
            on(0.0, 0, 101, 47.0),
            lane(
                second_at,
                StringLaneTarget::Tone(DefId(102)),
                p::VIBRATO_DEPTH,
                12.0,
                0.0,
            ),
            lane(
                second_at,
                StringLaneTarget::ToneExpression(DefId(102)),
                3,
                2.0,
                0.0,
            ),
            on(second_at, 1, 102, 52.0),
            arco(second_at, 102, D),
            arco(0.38, 103, A),
            on(0.38, 2, 103, 61.0),
            off(0.49, 1, 102),
            arco(0.49, 104, D),
            on(0.49, 1, 104, 55.0),
            off(0.75, 0, 101),
        ];
        let mut stale = common.to_vec();
        stale.extend([
            off(0.54, 1, 102),
            lane(
                0.56,
                StringLaneTarget::ToneExpression(DefId(102)),
                3,
                -4.0,
                0.12,
            ),
            lane(
                0.59,
                StringLaneTarget::Tone(DefId(102)),
                p::VIBRATO_DEPTH,
                60.0,
                0.0,
            ),
        ]);
        let reference = render(&mut engine(2, 0.0), 0, frames(1.18), 181, &common);
        let mut section = engine(2, 0.0);
        let checked = render(&mut section, 0, frames(1.18), 93, &stale);
        assert_eq!(reference, checked, "an ended tone altered the reused slot");
        let pair = window(&checked, 0.29, 0.48);
        pitch_is_present(pair, 47.0);
        pitch_is_present(pair, 54.0);
        assert!(band(pair, 61.0) < 0.1 * band(pair, 54.0));
        let swapped = window(&checked, 0.58, 0.74);
        pitch_is_present(swapped, 47.0);
        pitch_is_present(swapped, 55.0);
        let regrouped = window(&checked, 0.98, 1.18);
        pitch_is_present(regrouped, 55.0);
        assert!(section.section().player(0).telemetry().bow_normal_force_n > 0.0);
        assert!(section.section().player(1).telemetry().bow_normal_force_n > 0.0);
    }
}

#[test]
fn delayed_vibrato_shades_only_the_tones_nonzero_section_seat() {
    let mut events = [
        lane(
            0.0,
            StringLaneTarget::ToneExpression(DefId(121)),
            1,
            -1.0,
            0.0,
        ),
        lane(
            0.16,
            StringLaneTarget::ToneExpression(DefId(122)),
            1,
            1.0,
            0.0,
        ),
        arco(0.0, 121, G),
        on(0.0, 0, 121, 47.0),
        arco(0.16, 122, D),
        on(0.16, 1, 122, 53.0),
        lane(
            0.45,
            StringLaneTarget::Tone(DefId(122)),
            p::VIBRATO_DEPTH,
            40.0,
            0.10,
        ),
    ];
    let run = |right: bool, events: &[Timed]| {
        render_channel(&mut engine(2, 0.0), 0, frames(1.22), 193, events, right)
    };
    let wide = [run(false, &events), run(true, &events)];
    events[6] = lane(
        0.45,
        StringLaneTarget::Tone(DefId(122)),
        p::VIBRATO_DEPTH,
        0.0,
        0.10,
    );
    let flat = [run(false, &events), run(true, &events)];
    assert_eq!(
        wide[0], flat[0],
        "the unchanged section seat received the ramp"
    );
    assert_eq!(wide[1][..frames(0.45)], flat[1][..frames(0.45)]);
    let extent =
        |signal: &[f32]| analyze_vibrato(window(signal, 0.64, 1.22), SR, hz(53.0)).extent_cents_pp;
    let (wide, flat) = (extent(&wide[1]), extent(&flat[1]));
    assert!(
        wide > flat + 35.0 && wide > 45.0,
        "written vibrato {wide:.1} cents vs {flat:.1} flat"
    );
}

#[test]
fn chased_dual_onset_and_in_flight_lane_restore_are_block_invariant() {
    let events = [
        lane(
            0.0,
            StringLaneTarget::ToneExpression(DefId(112)),
            3,
            1.0,
            0.0,
        ),
        on(0.0, 1, 112, 52.0),
        arco(0.0, 111, G),
        on(0.0, 0, 111, 47.0),
        arco(0.0, 112, D),
        lane(
            0.10,
            StringLaneTarget::ToneExpression(DefId(112)),
            3,
            2.0,
            0.35,
        ),
        off(0.52, 0, 111),
    ];
    let mut live = engine(1, 0.0);
    let cut = frames(0.278);
    render(&mut live, 0, cut, 71, &events);
    let mut checkpoint = vec![0; live.snapshot_byte_len()];
    assert_eq!(
        live.write_snapshot(SR, &mut checkpoint).unwrap(),
        checkpoint.len()
    );
    let mut restored = engine(1, 0.0);
    restored.read_snapshot(SR, &checkpoint).unwrap();
    let expected = render(&mut live, cut, frames(0.81), 127, &events);
    assert_eq!(
        expected,
        render(&mut restored, cut, frames(0.81), 257, &events)
    );
    pitch_is_present(window(&expected, 0.09, 0.23), 47.0);
    pitch_is_present(window(&expected, 0.31, 0.52), 54.0);
}

#[test]
fn an_ended_glide_cannot_resurrect_or_replace_a_reused_slot() {
    let score = [
        arco(0.0, 111, D),
        on(0.0, 0, 111, 52.0),
        off(0.20, 0, 111),
        arco(0.38, 112, D),
        on(0.38, 0, 112, 55.0),
        off(0.78, 0, 112),
    ];
    let mut delayed = score.to_vec();
    delayed.extend([
        arco(0.24, 113, G),
        glide(0.24, 0, 111, 113, 57.0, 0.08),
        arco(0.61, 114, G),
        glide(0.61, 0, 111, 114, 57.0, 0.08),
    ]);
    let reference = render(&mut engine(1, 0.0), 0, frames(0.98), 113, &score);
    let actual = render(&mut engine(1, 0.0), 0, frames(0.98), 173, &delayed);
    assert_eq!(actual, reference);
    pitch_is_present(window(&actual, 0.53, 0.78), 55.0);
}

#[test]
fn live_expression_can_precede_its_note_without_a_technique_event() {
    let note = on(0.0, 4, 111, 53.0);
    let pan = lane(
        0.0,
        StringLaneTarget::ToneExpression(DefId(111)),
        1,
        1.0,
        0.0,
    );
    let wrong_pan = lane(
        0.0,
        StringLaneTarget::ToneExpression(DefId(112)),
        1,
        -1.0,
        0.0,
    );
    let before = [pan, note, wrong_pan];
    let after = [note, pan];
    let run = |events: &[Timed], right| {
        render_channel(&mut engine(1, 0.0), 0, frames(0.39), 127, events, right)
    };
    assert!(run(&before, false).iter().all(|&sample| sample == 0.0));
    let right = run(&before, true);
    assert_eq!(right, run(&after, true));
    pitch_is_present(window(&right, 0.16, 0.39), 53.0);
}

#[test]
fn a_chased_predecessor_can_glide_at_the_same_frame() {
    let events = [
        arco(0.0, 111, D),
        on(0.0, 0, 111, 52.0),
        arco(0.0, 112, D),
        glide(0.0, 0, 111, 112, 55.0, 0.18),
    ];
    let audio = render(&mut engine(1, 0.0), 0, frames(0.57), 127, &events);
    pitch_is_present(window(&audio, 0.30, 0.57), 55.0);
}

#[test]
fn simultaneous_dyad_resolves_before_either_tones_same_frame_glide() {
    let starts = [on(0.0, 0, 101, 57.0), on(0.0, 1, 102, 43.0)];
    let run = |events: &[Timed], block| render(&mut engine(1, 0.0), 0, frames(0.68), block, events);
    // A provisional A string for the higher note would block the open G.
    // The shared bow needs the moving stop on D instead.
    let baseline = run(&starts, 127);
    let stale = [starts[0], glide(0.0, 0, 999, 1000, 59.0, 0.12), starts[1]];
    assert_eq!(baseline, run(&stale, 173));
    let held = window(&baseline, 0.37, 0.67);
    pitch_is_present(held, 43.0);
    pitch_is_present(held, 57.0);
    let chased = [starts[0], glide(0.0, 0, 101, 1000, 59.0, 0.12), starts[1]];
    let moved = run(&chased, 157);
    let held = window(&moved, 0.37, 0.67);
    pitch_is_present(held, 43.0);
    pitch_is_present(held, 59.0);
}

#[test]
fn scheduled_bow_actions_end_with_the_articulation_that_owns_them() {
    for old in [StringStroke::Staccato, StringStroke::TremoloUnmeasured] {
        let mut k = engine(1, 0.0);
        let events = [
            technique(
                0.0,
                111,
                StringConstraint::Required(D),
                StringHarmonic::None,
                old,
            ),
            on(0.0, 0, 111, 53.0),
            arco(0.045, 112, D),
            glide(0.045, 0, 111, 112, 55.0, 0.06),
        ];
        let audio = render(&mut k, 0, frames(0.40), 131, &events);
        let t = k.section().player(0).telemetry();
        assert!(
            t.bow_normal_force_n > 0.0 && t.bow_speed_m_s > 0.0,
            "{old:?}: {t:?}"
        );
        pitch_is_present(window(&audio, 0.17, 0.40), 55.0);
    }
    let mut k = engine(1, 0.0);
    let into = [
        arco(0.0, 111, D),
        on(0.0, 0, 111, 55.0),
        technique(
            0.20,
            112,
            StringConstraint::Required(D),
            StringHarmonic::None,
            StringStroke::TremoloUnmeasured,
        ),
        glide(0.20, 0, 111, 112, 55.0, 0.0),
    ];
    render(&mut k, 0, frames(0.32), 127, &into);
    assert!(k.section().player(0).telemetry().bow_speed_m_s < 0.0);

    // The released G was the primary of the dyad and the only owner of
    // the repeating turn. Its first turn was still pending at release.
    let dyad = [
        technique(
            0.0,
            111,
            StringConstraint::Required(G),
            StringHarmonic::None,
            StringStroke::TremoloUnmeasured,
        ),
        on(0.0, 0, 111, 47.0),
        arco(0.0, 112, D),
        on(0.0, 1, 112, 55.0),
        off(0.045, 0, 111),
    ];
    let mut k = engine(1, 0.0);
    let audio = render(&mut k, 0, frames(0.43), 173, &dyad);
    let t = k.section().player(0).telemetry();
    assert!(t.bow_speed_m_s > 0.0 && t.bow_normal_force_n > 0.0, "{t:?}");
    pitch_is_present(window(&audio, 0.19, 0.43), 55.0);
}

#[test]
fn release_frees_the_d_strings_harmonic_touch_before_bowing_another_string() {
    let events = [
        technique(
            0.0,
            131,
            StringConstraint::Required(D),
            StringHarmonic::Natural(2),
            StringStroke::Legato,
        ),
        on(0.0, 0, 131, 62.0),
        off(0.28, 0, 131),
        arco(0.29, 132, A),
        on(0.29, 0, 132, 59.0),
        off(0.52, 0, 132),
    ];
    let run = |before: &[Timed]| {
        let mut k = engine(1, 0.0);
        render(&mut k, 0, frames(0.78), 157, before);
        // Raw bow does not touch the left hand. Any abandoned harmonic
        // finger remains in the actual feedback loop if release missed it.
        k.section().player(0).rest_raw_bow(RawBowCommand {
            speed_m_s: 0.14,
            force_n: 0.9,
            beta: 0.15,
            string_angle: f64::from(D),
            ..RawBowCommand::default()
        });
        render(&mut k, frames(0.78), frames(1.40), 173, &[])
    };
    let plain = run(&[]);
    let after_harmonic = run(&events);
    let plain = window(&plain, 0.33, 0.61);
    let after = window(&after_harmonic, 0.33, 0.61);
    let search = F0Search {
        min_hz: 130.0,
        max_hz: 310.0,
    };
    let raw = estimate_f0(plain, SR, search);
    let cleared = estimate_f0(after, SR, search);
    assert!(
        (cleared.hz - raw.hz).abs() < 2.0 && (cleared.hz - hz(50.0)).abs() < 2.0,
        "the raw bow on D played {cleared:?} after release, {raw:?} without a prior harmonic"
    );
    assert!(band(after, 50.0) > 0.5 * band(plain, 50.0));
}

#[test]
fn harmonic_touch_tracks_the_resolved_string_and_clears_on_plain_tie() {
    let natural = [
        technique(
            0.0,
            131,
            StringConstraint::Auto,
            StringHarmonic::Natural(2),
            StringStroke::Legato,
        ),
        on(0.0, 0, 131, 62.0),
    ];
    let mut octave = engine(1, 28.0);
    let audio = render(&mut octave, 0, frames(0.51), 181, &natural);
    let held = window(&audio, 0.25, 0.51);
    pitch_is_present(held, 62.0);
    assert!(band(held, 62.0) > 1.8 * band(held, 50.0));
    assert_eq!(octave.section().player(0).telemetry().string, D as usize);

    let artificial = StringHarmonic::Artificial(5);
    let (start_pitch, glide_pitch, tuning_semitones) = (76.0, 78.0, 1.0);
    let (glide_at, glide_s, tune_at, tune_s) = (0.29, 0.15, 0.34, 0.16);
    let events = [
        technique(
            0.0,
            132,
            StringConstraint::Required(D),
            artificial,
            StringStroke::Legato,
        ),
        on(0.0, 0, 132, start_pitch),
        technique(
            glide_at,
            133,
            StringConstraint::Required(D),
            artificial,
            StringStroke::Legato,
        ),
        glide(glide_at, 0, 132, 133, glide_pitch, glide_s),
        lane(
            tune_at,
            StringLaneTarget::ToneExpression(DefId(133)),
            3,
            tuning_semitones as f32,
            tune_s,
        ),
        arco(0.80, 134, D),
        glide(0.80, 0, 133, 134, 55.0, 0.06),
    ];
    let rendered = render(&mut engine(1, 0.0), 0, frames(1.18), 127, &events);
    let cut = frames(0.371) + 1;
    let mut live = engine(1, 0.0);
    let head = render(&mut live, 0, cut, 71, &events);
    assert_eq!(
        head,
        rendered[..cut],
        "harmonic motion depends on block boundaries"
    );
    let mut checkpoint = vec![0; live.snapshot_byte_len()];
    live.write_snapshot(SR, &mut checkpoint).unwrap();
    let mut restored = engine(1, 0.0);
    restored.read_snapshot(SR, &checkpoint).unwrap();
    assert_eq!(
        render(&mut restored, cut, frames(1.18), 257, &events),
        rendered[cut..],
        "restoring mid-node interpolation changed harmonic motion",
    );
    // A spectral peak of a swept tone need not coincide with its pitch at
    // window center. The glide eases the *length*, so interpolate reciprocal
    // frequency; the independent tuning lane multiplies it linearly in cents.
    let frequency_at = |seconds: f64| {
        let t = ((seconds - glide_at) / glide_s).clamp(0.0, 1.0);
        let ease = 0.5 - 0.5 * (std::f64::consts::PI * t).cos();
        let length = (1.0 - ease) / hz(start_pitch) + ease / hz(glide_pitch);
        let tuning = ((seconds - tune_at) / tune_s).clamp(0.0, 1.0) * tuning_semitones;
        2f64.powf(tuning / 12.0) / length
    };
    let tolerance = 2f64.powf(PITCH_TOLERANCE_CENTS / 1200.0);
    let mut previous = hz(start_pitch);
    for (from, to) in [(0.345, 0.385), (0.395, 0.435)] {
        let (low, high) = (frequency_at(from), frequency_at(to));
        let center = 0.5 * (low + high);
        // Search beyond the acceptance bounds so a peak can actually miss
        // them. The long 3/4 branch's second mode is at 2/3 of the fourth partial.
        let [wanted, spurious]: [PartialPeak; 2] = measure_partials(
            window(&rendered, from, to),
            SR,
            &[center, (2.0 / 3.0) * center],
            0.5 * (high - low) + 0.038 * center,
        )
        .try_into()
        .unwrap();
        assert!(
            (low / tolerance..=high * tolerance).contains(&wanted.hz)
                && wanted.hz > previous
                && wanted.hz < hz(glide_pitch + tuning_semitones)
                && wanted.amplitude > spurious.amplitude.max(4e-6),
            "{from}..{to}: {wanted:?}; expected {low:.2}..{high:.2} Hz, preceding {previous:.2} Hz, long branch {spurious:?}"
        );
        previous = wanted.hz;
    }
    let harmonic = window(&rendered, 0.56, 0.79);
    pitch_is_present(harmonic, 79.0);
    assert!(band(harmonic, 79.0) > band(harmonic, 55.0));
    pitch_is_present(window(&rendered, 0.97, 1.18), 55.0);

    let target = 53.0 + 12.0 * 3f64.log2();
    let non_fourth = [
        technique(
            0.0,
            135,
            StringConstraint::Required(D),
            StringHarmonic::Artificial(7),
            StringStroke::Legato,
        ),
        on(0.0, 0, 135, target),
    ];
    let audio = render(&mut engine(1, 0.0), 0, frames(0.58), 199, &non_fourth);
    let held = window(&audio, 0.31, 0.57);
    pitch_is_present(held, target);
    assert!(band(held, target) > band(held, 53.0));
}

#[test]
fn held_natural_harmonic_keeps_its_mode_as_the_bridge_mute_moves() {
    let tone = [
        technique(
            0.0,
            146,
            StringConstraint::Auto,
            StringHarmonic::Natural(2),
            StringStroke::Legato,
        ),
        on(0.0, 0, 146, 62.0),
    ];
    let mute = |at, duration| {
        lane(
            at,
            StringLaneTarget::Tone(DefId(146)),
            p::MUTE_GRAMS,
            12.0,
            duration,
        )
    };
    let mut k = engine(1, 0.0);
    let moved = render(
        &mut k,
        0,
        frames(0.93),
        151,
        &[tone[0], tone[1], mute(0.32, 0.14)],
    );
    let reference = render(
        &mut engine_with_mute(1, 0.0, 12.0),
        0,
        frames(0.93),
        173,
        &tone,
    );
    let free = render(&mut engine(1, 0.0), 0, frames(0.93), 113, &tone);
    assert_eq!(free[..frames(0.32)], moved[..frames(0.32)]);
    assert_ne!(window(&free, 0.61, 0.93), window(&moved, 0.61, 0.93));
    let settled = window(&moved, 0.61, 0.93);
    let reference = window(&reference, 0.61, 0.93);
    pitch_is_present(reference, 62.0);
    pitch_is_present(settled, 62.0);
    let retained = band(settled, 62.0);
    assert!(retained > (0.5 * band(reference, 62.0)).max(2.0 * band(settled, 50.0)));
    assert_eq!(k.section().player(0).telemetry().string, usize::from(D));
}

#[test]
fn a_natural_harmonic_and_stopped_neighbor_share_one_bow() {
    let notes = [
        arco(0.0, 151, G),
        technique(
            0.0,
            152,
            StringConstraint::Required(D),
            StringHarmonic::Natural(2),
            StringStroke::Legato,
        ),
        on(0.0, 0, 151, 47.0),
        on(0.0, 1, 152, 62.0),
        off(0.60, 0, 151),
    ];
    let mut k = engine(1, 0.0);
    let audio = render(&mut k, 0, frames(1.00), 149, &notes);
    let shared = window(&audio, 0.24, 0.59);
    pitch_is_present(shared, 47.0);
    pitch_is_present(shared, 62.0);
    assert!(band(shared, 62.0) > band(shared, 50.0));
    let surviving = window(&audio, 0.75, 1.00);
    pitch_is_present(surviving, 62.0);
    assert!(band(surviving, 62.0) > 2.0 * band(surviving, 47.0));
    assert_eq!(k.section().player(0).telemetry().string, usize::from(D));
}

#[test]
fn measured_tremolo_reverses_at_requested_times_not_an_autonomous_rate() {
    for turns_ms in [
        &[125, 250, 375, 500, 625, 750, 875][..],
        &[250, 500, 750, 1000, 1250, 1500, 1750],
        &[125, 250, 375, 500, 750, 1000, 1250],
    ] {
        let mut kernel = engine(1, 0.0);
        let mut events = vec![
            technique(
                0.0,
                141,
                StringConstraint::Required(D),
                StringHarmonic::None,
                StringStroke::TremoloMeasured,
            ),
            on(0.0, 0, 141, 55.0),
        ];
        events.push((
            frames(0.06),
            GestureKind::StringBowTurn {
                tone_id: DefId(99),
                direction: BowDirection::Up,
            },
        ));
        for (i, &ms) in turns_ms.iter().enumerate() {
            events.push((
                frames(0.001 * f64::from(ms)),
                GestureKind::StringBowTurn {
                    tone_id: DefId(141),
                    direction: if i % 2 == 0 {
                        BowDirection::Up
                    } else {
                        BowDirection::Down
                    },
                },
            ));
        }
        let mut sign = true;
        let mut turns = Vec::new();
        let mut current = 0;
        let last = events.last().unwrap().0;
        while current < last + frames(0.18) {
            let end = current + 257;
            render(&mut kernel, current, end, 257, &events);
            let next = kernel.section().player(0).telemetry().bow_speed_m_s > 0.0;
            if next != sign {
                turns.push(end);
                sign = next;
            }
            current = end;
        }
        assert_eq!(turns.len(), turns_ms.len(), "{turns:?}");
        for (&found, &(scheduled, _)) in turns.iter().zip(&events[3..]) {
            assert!(found > scheduled && found < scheduled + frames(0.075));
        }
    }
}
