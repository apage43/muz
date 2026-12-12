//! The solo-grade string gates run against the physical string instrument:
//! every check of every layer of `StringGateSuite::solo_grade()` on the
//! nominal instrument of each of the four families, and on sixteen
//! instruments of each family drawn around it.
//!
//! The scorecards are printed (`cargo test -p muz-gates --test
//! M2_string_instrument_gates -- --nocapture`).
#![allow(non_snake_case)]

use muz_gates::strings::{
    BowLoad, ProbeGesture, StringBattery, StringGateReport, StringGateSuite, StringUnderTest,
};
use muz_kernels::string_instrument::{
    Diagnostics, MusicalIntent, PlayerConfig, PlayerInstrument, QualityTier, StringFamily,
    Technique,
};
use muz_types::GateSeverity;

const SR: u32 = 48_000;
/// The battery's renders come in blocks of this many frames.
const BLOCK: usize = 256;

type Action = Box<dyn Fn(&mut PlayerInstrument)>;

/// One player with one instrument, played through its musical layer the way
/// a score would play it.
struct SoloString {
    family: StringFamily,
    tier: QualityTier,
    /// Which instrument of the family; 0 is the nominal one.
    instrument_seed: u64,
}

impl SoloString {
    fn new(family: StringFamily) -> Self {
        Self {
            family,
            tier: QualityTier::Standard,
            instrument_seed: 0,
        }
    }

    /// Renders `seconds`, running each action at its time.
    fn play(&self, seconds: f64, mut actions: Vec<(f64, Action)>) -> (Vec<f32>, Vec<f32>) {
        let mut player = PlayerInstrument::new(PlayerConfig {
            instrument_seed: self.instrument_seed,
            ..PlayerConfig::new(self.family, self.tier, SR)
        });
        let frames = (seconds * f64::from(SR)).round() as usize;
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        actions.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut next = 0;
        let mut at = 0;
        while at < frames {
            while next < actions.len() && (actions[next].0 * f64::from(SR)).round() as usize <= at {
                (actions[next].1)(&mut player);
                next += 1;
            }
            let until = actions.get(next).map_or(frames, |a| {
                ((a.0 * f64::from(SR)).round() as usize).min(frames)
            });
            let end = until.min(at + BLOCK).max(at + 1);
            player.process(&mut left[at..end], &mut right[at..end]);
            at = end;
        }
        assert_eq!(
            player.diagnostics(),
            Diagnostics::default(),
            "{:?}: a solver gave up",
            self.family
        );
        (left, right)
    }
}

fn intent(change: impl Fn(&mut MusicalIntent) + 'static) -> Action {
    Box::new(move |player| {
        let mut intent = MusicalIntent::default();
        change(&mut intent);
        player.set_intent(intent);
    })
}

fn bow(midi: f64) -> Action {
    Box::new(move |player| player.bow_note(midi, None))
}

impl StringUnderTest for SoloString {
    fn render(&self, gesture: &ProbeGesture, sample_rate: u32) -> (Vec<f32>, Vec<f32>) {
        assert_eq!(sample_rate, SR);
        match *gesture {
            ProbeGesture::Sustain { midi, seconds } => self.play(seconds, vec![(0.0, bow(midi))]),
            // The player's ordinary vibrato; a note an open string has is
            // then fingered on the string below.
            ProbeGesture::Vibrato { midi, seconds } => self.play(
                seconds,
                vec![(0.0, intent(|i| i.vibrato_depth = 22.0)), (0.0, bow(midi))],
            ),
            ProbeGesture::Accent { midi, seconds } => self.play(
                seconds,
                vec![
                    (0.0, intent(|i| i.technique = Technique::Marcato)),
                    (0.0, bow(midi)),
                ],
            ),
            ProbeGesture::RepeatedStrikes {
                midi,
                count,
                period_s,
                note_s,
            } => {
                let mut actions: Vec<(f64, Action)> =
                    vec![(0.0, intent(|i| i.technique = Technique::Detache))];
                for strike in 0..count {
                    let start = strike as f64 * period_s;
                    actions.push((start, bow(midi)));
                    actions.push((start + note_s, Box::new(|player| player.lift_bow())));
                }
                self.play(count as f64 * period_s, actions)
            }
            ProbeGesture::Pluck { midi, seconds } => self.play(
                seconds,
                vec![(
                    0.0,
                    Box::new(move |player| player.pluck_note(midi, None, false)),
                )],
            ),
            ProbeGesture::Slur {
                from_midi,
                to_midi,
                at_s,
                seconds,
            } => self.play(
                seconds,
                vec![
                    (0.0, bow(from_midi)),
                    (at_s, Box::new(move |player| player.slur_to(to_midi, None))),
                ],
            ),
            ProbeGesture::Rebow {
                midi,
                at_s,
                seconds,
            } => self.play(
                seconds,
                vec![(0.0, bow(midi)), (at_s, Box::new(|player| player.rebow()))],
            ),
            // The bow leaves the string and the note rings.
            ProbeGesture::Release {
                midi,
                off_at_s,
                seconds,
            } => self.play(
                seconds,
                vec![
                    (0.0, bow(midi)),
                    (off_at_s, Box::new(|player| player.lift_bow())),
                ],
            ),
            // The two ends of the colour range: as little and as much bow
            // force as the player uses on a sustained note.
            ProbeGesture::BowForce {
                midi,
                load,
                seconds,
            } => {
                let color = match load {
                    BowLoad::Light => 0.0,
                    BowLoad::Heavy => 1.0,
                };
                self.play(
                    seconds,
                    vec![(0.0, intent(move |i| i.color = color)), (0.0, bow(midi))],
                )
            }
            ProbeGesture::Ponticello { midi, seconds } => self.play(
                seconds,
                vec![(0.0, intent(|i| i.contact = 1.0)), (0.0, bow(midi))],
            ),
            // The instrument's two random sources are the rosin's roughness
            // and the player's own unevenness; both have a switch. The
            // strings the note is not on are held still, as a player's free
            // fingers would hold them: left open they ring at their own
            // pitches after the attack, and that ring is the instrument's
            // and not numerical error.
            ProbeGesture::NoiseFree { midi, seconds } => self.play(
                seconds,
                vec![
                    (
                        0.0,
                        Box::new(move |player| {
                            player.set_roughness(0.0);
                            player.set_humanize(0.0);
                            let (string, _) = player.fingering(midi, None);
                            for other in 0..player.string_count() {
                                player.damp_string(other, other != string);
                            }
                        }),
                    ),
                    (0.0, bow(midi)),
                ],
            ),
        }
    }
}

struct Scored {
    gates: StringGateReport,
    scorecard: String,
}

fn score(target: &str, family: StringFamily, battery: StringBattery) -> Scored {
    score_of(target, &SoloString::new(family), battery)
}

fn score_of(target: &str, solo: &SoloString, battery: StringBattery) -> Scored {
    let measured = battery.capture(solo).measure();
    let gates = StringGateSuite::solo_grade().evaluate(target, &measured);
    let passed = gates.outcomes.len() - gates.failed().len();
    let mut scorecard = format!(
        "\n{target}: {passed} of {} solo-grade checks pass\n",
        gates.outcomes.len()
    );
    for (check, outcome) in StringGateSuite::solo_grade()
        .checks
        .iter()
        .zip(&gates.outcomes)
    {
        let bound = check.bound;
        let margin = bound.margin(outcome.metric.value);
        let verdict = if outcome.metric.severity == GateSeverity::Fail {
            "FAIL"
        } else {
            "pass"
        };
        scorecard += &format!(
            "  {:?}  {:<42} {:>10.3}   {:<12} margin {margin:+.3} {verdict}\n",
            outcome.layer,
            outcome.metric.gate_id,
            outcome.metric.value,
            bound.to_string()
        );
    }
    let m = &measured;
    for (name, value) in [
        ("f0 of the sustained note, Hz", m.harmonics.f0.hz),
        ("harmonic centroid, Hz", m.harmonics.centroid_hz),
        ("sustain level, dBFS", m.harmonics.level_dbfs),
        ("noise between partials, dB re signal", m.noise.residual_db),
        ("legato t50, ms", m.onset.t50_ms),
        ("legato t90, ms", m.onset.t90_ms),
        ("vibrato rate, Hz", m.vibrato.rate_hz),
        (
            "vibrato extent, cents peak to peak",
            m.vibrato.extent_cents_pp,
        ),
        ("pizzicato T60 in the 250 Hz octave, s", m.decay.low.t60_s),
        ("pizzicato T60 in the 4 kHz octave, s", m.decay.high.t60_s),
        ("bow force level span, dB", m.bow_force.level_span_db),
        ("ponticello level, dBFS", m.ponticello.level_dbfs),
        (
            "worst spur of the noise-free high note, dBc",
            m.alias.worst_spur_dbc,
        ),
        ("worst spur at, Hz", m.alias.worst_spur_hz),
    ] {
        scorecard += &format!("      {name:<46} {value:>10.3}\n");
    }
    Scored { gates, scorecard }
}

fn misses(gates: &StringGateReport) -> Vec<String> {
    StringGateSuite::solo_grade()
        .checks
        .iter()
        .zip(&gates.outcomes)
        .filter(|(_, outcome)| outcome.metric.severity == GateSeverity::Fail)
        .map(|(check, outcome)| {
            let m = &outcome.metric;
            format!(
                "{} = {:.3}, required {}, margin {:+.3}",
                m.gate_id,
                m.value,
                check.bound,
                check.bound.margin(m.value)
            )
        })
        .collect()
}

fn assert_solo_grade(target: &str, gates: &StringGateReport) {
    let failed = misses(gates);
    assert_eq!(gates.outcomes.len(), 27);
    assert!(
        gates.all_solo_targets_passed(),
        "{target} misses {} solo-grade targets: {failed:#?}",
        failed.len()
    );
}

fn battery(family: StringFamily) -> StringBattery {
    match family {
        StringFamily::Violin => StringBattery::violin(SR),
        StringFamily::Cello => StringBattery::cello(SR),
        StringFamily::Viola => StringBattery {
            sample_rate: SR,
            midi: 62.0,
            slur_to_midi: 64.0,
            pluck_midi: 48.0,
            high_midi: 93.0,
            open_midi: 62.0,
            stopped_midi: 63.0,
        },
        StringFamily::Contrabass => StringBattery {
            sample_rate: SR,
            midi: 38.0,
            slur_to_midi: 40.0,
            pluck_midi: 28.0,
            high_midi: 67.0,
            open_midi: 38.0,
            stopped_midi: 39.0,
        },
    }
}

fn passes_every_check(family: StringFamily, note: &str) {
    let name = format!("{family:?}").to_lowercase();
    let scored = score(
        &format!("string_instrument, solo {name} {note}"),
        family,
        battery(family),
    );
    println!("{}", scored.scorecard);
    assert_solo_grade(&format!("solo {name}"), &scored.gates);
}

#[test]
fn violin_passes_every_solo_grade_check() {
    passes_every_check(StringFamily::Violin, "A4");
}

#[test]
fn viola_passes_every_solo_grade_check() {
    passes_every_check(StringFamily::Viola, "D4");
}

#[test]
fn cello_passes_every_solo_grade_check() {
    passes_every_check(StringFamily::Cello, "D3");
}

#[test]
fn contrabass_passes_every_solo_grade_check() {
    passes_every_check(StringFamily::Contrabass, "D2");
}

/// Instruments drawn around each family's nominal one, and how many of them
/// must pass all but two of the checks.
const DRAWN: u64 = 16;
const MOSTLY_SOUND: usize = 13;
const NEAR_MISSES: usize = 2;
/// Of the first instruments drawn (the nominal one is the first), how many
/// must pass every check.
const FIRST: usize = 5;

fn drawn_instruments_stay_solo_grade(
    family: StringFamily,
    mostly_sound: usize,
    flawless_of_first: usize,
) {
    let mut passed = Vec::new();
    for instrument_seed in 0..DRAWN {
        let solo = SoloString {
            family,
            tier: QualityTier::Standard,
            instrument_seed,
        };
        let scored = score_of(
            &format!("{family:?} {instrument_seed}"),
            &solo,
            battery(family),
        );
        let missed = misses(&scored.gates);
        let count = scored.gates.outcomes.len();
        println!(
            "{family:?} instrument {instrument_seed}: {} of {count} {missed:?}",
            count - missed.len()
        );
        passed.push(count - missed.len());
    }
    let sound = passed.iter().filter(|&&p| p + NEAR_MISSES >= 27).count();
    let flawless = passed.iter().filter(|&&p| p == 27).count();
    let first = passed[..FIRST].iter().filter(|&&p| p == 27).count();
    println!(
        "{family:?}: {sound} of {DRAWN} instruments within {NEAR_MISSES} checks of all 27, {flawless} pass all, {first} of the first {FIRST}"
    );
    assert!(
        sound >= mostly_sound,
        "{family:?} sound = {sound}, required >= {mostly_sound}, margin {:+}. Scores {passed:?}",
        sound as i32 - mostly_sound as i32
    );
    assert!(
        first >= flawless_of_first,
        "{family:?} first = {first}, required >= {flawless_of_first}, margin {:+}. Scores {passed:?}",
        first as i32 - flawless_of_first as i32
    );
}

#[test]
fn drawn_violins_stay_solo_grade() {
    drawn_instruments_stay_solo_grade(StringFamily::Violin, MOSTLY_SOUND, 2);
}

#[test]
fn drawn_violas_stay_solo_grade() {
    drawn_instruments_stay_solo_grade(StringFamily::Viola, MOSTLY_SOUND, 4);
}

#[test]
fn drawn_cellos_stay_solo_grade() {
    drawn_instruments_stay_solo_grade(StringFamily::Cello, MOSTLY_SOUND, 1);
}

#[test]
fn drawn_contrabasses_stay_solo_grade() {
    drawn_instruments_stay_solo_grade(StringFamily::Contrabass, 12, 1);
}

#[test]
fn dry_solo_stereo_image_stays_mid_dominant() {
    let mid_side_db = |l: &[f32], r: &[f32]| -> f64 {
        let (mut m, mut s) = (0.0f64, 0.0f64);
        for (&a, &b) in l.iter().zip(r) {
            m += f64::from(0.5 * (a + b)).powi(2);
            s += f64::from(0.5 * (a - b)).powi(2);
        }
        10.0 * (m / s.max(1e-24)).log10()
    };
    for family in StringFamily::ALL {
        let open = match family {
            StringFamily::Violin => [55.0, 62.0, 69.0, 76.0],
            StringFamily::Viola => [48.0, 55.0, 62.0, 69.0],
            StringFamily::Cello => [36.0, 43.0, 50.0, 57.0],
            StringFamily::Contrabass => [28.0, 33.0, 38.0, 43.0],
        };
        let mut actions: Vec<(f64, Action)> = vec![(0.0, intent(|i| i.vibrato_depth = 18.0))];
        let mut t = 0.0;
        for o in open {
            for up in [2.0, 5.0, 9.0] {
                let midi = o + up;
                if t == 0.0 {
                    actions.push((t, bow(midi)));
                } else {
                    actions.push((
                        t,
                        Box::new(move |p: &mut PlayerInstrument| p.slur_to(midi, None)),
                    ));
                }
                t += 0.6;
            }
        }
        let (l, r) = SoloString::new(family).play(t, actions);
        let ms = mid_side_db(&l, &r);
        println!("{family:?} dry solo phrase mid/side: {ms:+.2} dB");
        assert!(
            ms > 0.0,
            "{family:?} dry solo mid/side {ms:+.2} dB must be > 0 dB"
        );
    }
}
