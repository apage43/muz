//! A written slur must change fingering without starting a new tongue stroke.
use muz_gates::phys_lint::{ContinuityConfig, PhysLintVerdict, analyze_continuity, to_interleaved};
use muz_gates::strings::{F0Search, estimate_f0, midi_hz};
use muz_render::{
    Checkpoints, PrepareOptions, PreparedRender, RenderRequest, StemCaching,
    ensure_renderable_topology,
};

const RATE: u32 = 48_000;

fn clarinet(notes: &str) -> (Vec<f32>, Vec<f32>) {
    // Equal gates and pressure: no written rest or dynamic change to give away the slur.
    let src = format!(
        r#"piece fingering
meter 2/4
tempo 120bpm
tail 0.05s
form a:1
let line = score {{ | {notes} | }}
part solo in a : MonoLegato = line.gate(100%).express({{ pressure: 0.7 }})
track reed = solo -> synth.woodwind(profile = "clarinet", vibrato_depth = 0c, keys = 0%) -> master
"#
    );
    let ws = muz_score::compile_source_str("phrase.mz", &src).unwrap();
    let mut render = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            sample_rate: RATE,
            ..Default::default()
        },
    )
    .unwrap();
    render
        .render(
            &RenderRequest::full()
                .stem_cache(StemCaching::Off)
                .checkpoints(Checkpoints::Off),
        )
        .unwrap()
        .master
}

#[test]
fn clarinet_slur_across_the_break_is_continuous_and_distinct_from_tonguing() {
    let (left, right) = clarinet("(g4:q b4:q)");
    let beat = RATE as usize / 2;
    for (at, midi) in [(0, 67.), (beat, 71.)] {
        let held = &left[at + beat / 2..at + beat * 9 / 10];
        let pitch = estimate_f0(
            held,
            RATE,
            F0Search {
                min_hz: 160.,
                max_hz: 1100.,
            },
        );
        let cents = 1200. * (pitch.hz / midi_hz(midi)).log2();
        assert!(
            cents.abs() < 30. && pitch.clarity > 0.65,
            "MIDI {midi}: {cents:.1} cents, clarity {}",
            pitch.clarity
        );
    }

    let crossing = beat / 2..beat + beat / 2;
    let stereo = to_interleaved(&left[crossing.clone()], &right[crossing]);
    let continuity = analyze_continuity(&stereo, RATE, &ContinuityConfig::default());
    let lint = PhysLintVerdict::new(Default::default()).with_continuity(continuity);
    assert!(lint.passed(), "{continuity:#?}");

    let (detached, _) = clarinet("g4:q b4:q");
    let onset = beat..beat + beat / 5;
    let mut energy = 0.;
    let mut difference = 0.;
    for (&a, &b) in left[onset.clone()].iter().zip(&detached[onset]) {
        energy += a * a;
        difference += (a - b).powi(2);
    }
    assert!(difference > 0.0001 * energy, "slur and tongue sound alike");
}
