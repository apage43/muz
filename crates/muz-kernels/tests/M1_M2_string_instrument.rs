//! The physical string instrument, measured: it never makes energy and no
//! solver guard fires; the four friction laws are run against each other
//! and the best is the default; a player does what a player does (the same
//! pitch open, stopped and across a string crossing, a bow reversal inside a
//! note, a sympathetic ring that goes when its string is touched, a mute);
//! what it renders does not depend on block sizes or on being restored from
//! a checkpoint; a player of a section alone is that player; it costs what
//! it is budgeted to cost, without touching the heap; the tiers agree on
//! what a note is; every dynamic up to fortissimo speaks, bow turns
//! included; and the kernel a host drives gives every note the technique
//! sent ahead of it, glides, simultaneous notes and string lanes included,
//! and follows a tuning ramp inside its deadline.
#![allow(non_snake_case)]

use muz_gates::strings::{
    BowRegime, BowSweepPoint, F0Search, GuettlerScanner, OnsetDetector, RegimeClassifier,
    SchellengScanner, TransitionConfig, analyze_harmonics, analyze_sympathetic_contrast,
    analyze_transition, analyze_vibrato, estimate_f0, midi_hz,
};
use muz_kernels::builtin_device_specs;
use muz_kernels::string_instrument::{
    BowDir, Diagnostics, FrictionLawKind, Harmonic, MusicalIntent, Mute, PlayerConfig,
    PlayerInstrument, PlayerLane, QualityTier, RawBowCommand, StringEvent, StringFamily,
    StringInstrumentBank, StringInstrumentKernel, StringInstrumentUnit, StringLane,
    StringLeftHandCommand, StringParamValues, Stroke, Technique,
};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob, SnapshotError};
use muz_types::devices::param::synth_string_instrument as catalogue;
use muz_types::{
    BowDirection, CANONICAL_PPQ, DefId, GestureEvent, GestureKind, NodeId, ParamIdx, ScoreTick,
    StringConstraint, StringLaneTarget, StringStroke, StringTechnique, TransportSlice,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

thread_local! {
    static HEAP_OPS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

fn bump() {
    let _ = HEAP_OPS.try_with(|c| c.set(c.get() + 1));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump();
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocator calls the current thread makes while running `f`.
fn heap_ops_during(f: impl FnOnce()) -> u64 {
    let before = HEAP_OPS.with(Cell::get);
    f();
    HEAP_OPS.with(Cell::get) - before
}

/// One test at a time: the sweeps take every core, and the cost measurement
/// must not share them.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const SR: u32 = 48_000;

/// The cello's strings, counted from the lowest.
const G_STRING: usize = 1;
const D_STRING: usize = 2;
const A_STRING: usize = 3;
/// The cello's open D.
const D3: f64 = 50.0;

fn frames(seconds: f64) -> usize {
    (seconds * f64::from(SR)).round() as usize
}

fn rms(signal: &[f32]) -> f64 {
    (signal.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>() / signal.len().max(1) as f64).sqrt()
}

fn db(amplitude: f64) -> f64 {
    20.0 * amplitude.max(1e-12).log10()
}

fn cents(hz: f64, of_hz: f64) -> f64 {
    1200.0 * (hz / of_hz).log2()
}

fn player(family: StringFamily, tier: QualityTier) -> PlayerInstrument {
    PlayerInstrument::new(PlayerConfig::new(family, tier, SR))
}

/// What a player did, sample by sample.
#[derive(Default)]
struct Take {
    audio: Vec<f32>,
    bridge: Vec<f32>,
    bow_speed: Vec<f64>,
    bow_force: Vec<f64>,
    string: Vec<usize>,
}

impl Take {
    fn run(&mut self, player: &mut PlayerInstrument, seconds: f64) {
        let (mut left, mut right) = ([0.0f32; 1], [0.0f32; 1]);
        for _ in 0..frames(seconds) {
            player.process(&mut left, &mut right);
            let felt = player.telemetry();
            self.audio.push(0.5 * (left[0] + right[0]));
            self.bridge.push(felt.bridge_force_n[0] as f32);
            self.bow_speed.push(felt.bow_speed_m_s);
            self.bow_force.push(felt.bow_normal_force_n);
            self.string.push(felt.string);
        }
    }

    fn audio(&self, from_s: f64, to_s: f64) -> &[f32] {
        &self.audio[frames(from_s)..frames(to_s).min(self.audio.len())]
    }
}

/// Levels of the first `count` harmonics of `hz` in a steady `signal`, dB.
fn harmonic_levels(signal: &[f32], hz: f64, count: usize) -> Vec<f64> {
    let n = signal.len() as f64;
    (1..=count)
        .map(|k| {
            let w = TAU * k as f64 * hz / f64::from(SR);
            let (mut re, mut im) = (0.0, 0.0);
            for (i, &x) in signal.iter().enumerate() {
                let hann = 0.5 - 0.5 * (TAU * i as f64 / n).cos();
                let (sin, cos) = (w * i as f64).sin_cos();
                re += hann * f64::from(x) * cos;
                im += hann * f64::from(x) * sin;
            }
            db(4.0 * re.hypot(im) / n)
        })
        .collect()
}

/// Root mean square difference of two harmonic profiles, each taken
/// relative to its own mean, dB.
fn profile_distance(a: &[f64], b: &[f64]) -> f64 {
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let (ma, mb) = (mean(a), mean(b));
    (a.iter()
        .zip(b)
        .map(|(x, y)| ((x - ma) - (y - mb)).powi(2))
        .sum::<f64>()
        / a.len() as f64)
        .sqrt()
}

// ---------------------------------------------------------------------------
// Passivity
// ---------------------------------------------------------------------------

/// Stored energy at every sample of `seconds` of ringing.
fn ring(player: &mut PlayerInstrument, seconds: f64) -> Vec<f64> {
    let (mut left, mut right) = ([0.0f32; 1], [0.0f32; 1]);
    (0..frames(seconds))
        .map(|_| {
            player.process(&mut left, &mut right);
            assert_eq!(player.telemetry().bow_normal_force_n, 0.0);
            player.stored_energy()
        })
        .collect()
}

fn assert_only_decays(energy: &[f64], what: &str) {
    for (i, pair) in energy.windows(2).enumerate() {
        assert!(
            pair[1] <= pair[0] * (1.0 + 1e-12),
            "{what}: energy rose at sample {i}: {:e} -> {:e}",
            pair[0],
            pair[1]
        );
    }
    let (first, last) = (energy[0], energy[energy.len() - 1]);
    assert!(first > 1e-9, "{what}: nothing rang ({first:e} J)");
    assert!(last < 0.9 * first, "{what}: {first:e} J -> {last:e} J");
}

#[test]
fn free_decay_never_gains_energy_and_no_guard_fires() {
    let _alone = alone();
    let cases = StringFamily::ALL
        .into_iter()
        .map(|family| (family, QualityTier::Standard))
        .chain([
            (StringFamily::Cello, QualityTier::Monitor),
            (StringFamily::Cello, QualityTier::Hq),
            (StringFamily::Violin, QualityTier::Monitor),
        ]);
    for (family, tier) in cases {
        let what = format!("{family:?} {tier:?}");
        let mut p = player(family, tier);
        let open = cents(p.calibration().strings[1].f0_hz, 440.0) / 100.0 + 69.0;

        // An open string plucked and left alone.
        p.pluck_note(open, Some(1), false);
        ring(&mut p, 0.05);
        assert_only_decays(&ring(&mut p, 0.6), &format!("{what} open pluck"));

        // A stopped one, pulled hard enough to slap the fingerboard.
        p.reset();
        p.pluck_note(open + 7.0, Some(1), true);
        let mut take = Take::default();
        take.run(&mut p, 0.7);
        assert_only_decays(&ring(&mut p, 0.4), &format!("{what} stopped snap pluck"));

        // A bowed note after the bow has left it.
        p.reset();
        p.bow_note(open + 2.0, Some(1));
        take.run(&mut p, 0.5);
        p.lift_bow();
        take.run(&mut p, 0.15);
        assert_only_decays(&ring(&mut p, 0.5), &format!("{what} after the bow"));

        assert_eq!(p.diagnostics(), Diagnostics::default(), "{what}");
    }
}

// ---------------------------------------------------------------------------
// The friction laws against each other
// ---------------------------------------------------------------------------

const LAWS: [FrictionLawKind; 4] = [
    FrictionLawKind::Hyperbolic,
    FrictionLawKind::ThermalRateState,
    FrictionLawKind::ElastoPlastic,
    FrictionLawKind::ElastoPlasticThermal,
];

fn log_grid(from: f64, to: f64, points: usize) -> Vec<f64> {
    (0..points)
        .map(|i| from * (to / from).powf(i as f64 / (points - 1) as f64))
        .collect()
}

/// Bridge force of the cello's open D under a raw bow that starts at rest
/// on the string, gathers speed at `point.bow_accel` and holds
/// `point.bow_speed`.
fn raw_stroke(law: FrictionLawKind, point: BowSweepPoint, seconds: f64) -> Vec<f32> {
    let mut config = PlayerConfig::new(StringFamily::Cello, QualityTier::Standard, SR);
    config.friction = law;
    let mut p = PlayerInstrument::new(config);
    p.set_humanize(0.0);
    for other in 0..p.string_count() {
        p.damp_string(other, other != D_STRING);
    }
    let mut raw = RawBowCommand {
        speed_m_s: 0.0,
        force_n: point.bow_force,
        beta: point.bow_position,
        string_angle: D_STRING as f64,
        ..RawBowCommand::default()
    };
    p.rest_raw_bow(raw);
    let (mut left, mut right) = ([0.0f32; 1], [0.0f32; 1]);
    let bridge = (0..frames(seconds))
        .map(|i| {
            raw.speed_m_s = (point.bow_accel * i as f64 / f64::from(SR)).min(point.bow_speed);
            p.set_raw_bow(Some(raw));
            p.process(&mut left, &mut right);
            p.telemetry().bridge_force_n[0] as f32
        })
        .collect();
    assert_eq!(p.diagnostics(), Diagnostics::default(), "{law:?} {point:?}");
    bridge
}

/// What one law makes of the sweeps.
#[derive(Clone, Copy, Debug)]
struct LawScore {
    law: FrictionLawKind,
    /// Share of the Schelleng grid in Helmholtz motion.
    playable: f64,
    wedge_decades: f64,
    dead_positions: usize,
    max_slope: f64,
    min_slope: f64,
    raucous: usize,
    /// Mean flattening of the Helmholtz cells, cents.
    flattening_cents: f64,
    /// Share of the Guettler grid that speaks within the acceptable time.
    clean_attacks: f64,
    attack_decades: f64,
    median_ms: f64,
    p90_ms: f64,
    never: f64,
}

impl LawScore {
    /// Share of the steady-state grid that plays plus share of the attack
    /// grid that speaks in time: both are what a player has to aim into.
    fn score(&self) -> f64 {
        self.playable + self.clean_attacks
    }
}

/// Scores closer than this are a tie: one point of each grid.
const TIE: f64 = 1.0 / 120.0 + 1.0 / 144.0;

/// The law a player would rather have: the widest target, and among laws
/// whose targets are as wide as each other to within a grid point, the one
/// whose attacks settle soonest.
fn winner(scores: &[LawScore]) -> LawScore {
    let best = scores.iter().map(LawScore::score).fold(0.0, f64::max);
    *scores
        .iter()
        .filter(|s| s.score() >= best - TIE)
        .min_by(|a, b| a.p90_ms.total_cmp(&b.p90_ms))
        .unwrap()
}

fn sweep(law: FrictionLawKind) -> LawScore {
    let hz = midi_hz(D3);
    const ACCEL: f64 = 3.0;
    let schelleng = SchellengScanner {
        bow_positions: log_grid(0.03, 0.25, 8),
        bow_forces: log_grid(0.03, 8.0, 15),
        bow_speed: 0.2,
        settle_s: 0.7,
        classifier: RegimeClassifier::bridge_force(SR, hz, 1e-4),
    }
    .scan(|point| {
        raw_stroke(
            law,
            BowSweepPoint {
                bow_accel: ACCEL,
                ..point
            },
            1.2,
        )
    });
    let guettler = GuettlerScanner {
        bow_position: 0.1,
        bow_accels: log_grid(0.3, 60.0, 12),
        bow_forces: log_grid(0.1, 6.0, 12),
        bow_speed: 0.2,
        sample_rate: SR,
        f0_hz: hz,
        detector: OnsetDetector::SlipIntervals,
        acceptable_ms: 50.0,
    }
    .scan(|point| raw_stroke(law, point, 0.6));

    let helmholtz: Vec<f64> = schelleng
        .cells
        .iter()
        .filter(|cell| cell.regime == BowRegime::Helmholtz)
        .map(|cell| -1200.0 * cell.period_ratio.log2())
        .collect();
    let onsets = guettler.pre_helmholtz_distribution();
    LawScore {
        law,
        playable: schelleng.playable_fraction(),
        wedge_decades: schelleng.wedge_area_decades(),
        dead_positions: schelleng.dead_positions().len(),
        max_slope: schelleng.max_force_slope(),
        min_slope: schelleng.min_force_slope(),
        raucous: schelleng.count(BowRegime::Raucous),
        flattening_cents: helmholtz.iter().sum::<f64>() / helmholtz.len().max(1) as f64,
        clean_attacks: guettler.acceptable_fraction(),
        attack_decades: guettler.acceptable_area_decades(),
        median_ms: onsets.median_ms,
        p90_ms: onsets.p90_ms,
        never: onsets.never_fraction,
    }
}

#[test]
fn the_default_friction_law_ties_or_wins_the_bake_off() {
    let _alone = alone();
    let scores = LAWS.map(sweep);
    println!("friction law bake-off: cello open D, raw bow, Standard tier, 48 kHz");
    println!(
        "  {:<22} {:>8} {:>7} {:>5} {:>6} {:>6} {:>4} {:>7} | {:>7} {:>7} {:>7} {:>7} {:>6} | {:>6}",
        "law",
        "playable",
        "wedge",
        "dead",
        "max",
        "min",
        "rauc",
        "flat c",
        "attacks",
        "area",
        "med ms",
        "p90 ms",
        "never",
        "score"
    );
    for s in &scores {
        println!(
            "  {:<22} {:>8.3} {:>7.2} {:>5} {:>6.2} {:>6.2} {:>4} {:>7.1} | {:>7.3} {:>7.2} {:>7.1} {:>7.1} {:>6.2} | {:>6.3}",
            format!("{:?}", s.law),
            s.playable,
            s.wedge_decades,
            s.dead_positions,
            s.max_slope,
            s.min_slope,
            s.raucous,
            s.flattening_cents,
            s.clean_attacks,
            s.attack_decades,
            s.median_ms,
            s.p90_ms,
            s.never,
            s.score()
        );
    }
    let winner = winner(&scores);
    println!(
        "  winner: {:?} (scores within {TIE:.3} tie; ties go to the sooner p90)",
        winner.law
    );
    for s in &scores {
        assert!(s.playable > 0.15 && s.dead_positions == 0, "{s:?}");
    }
    assert!(
        winner.playable > 0.25 && winner.clean_attacks > 0.15,
        "{winner:?}"
    );
    // The law the players use offers as wide a target as any: a tie on
    // width is not broken against it, the scores of two laws that close
    // changing places with the last bit of the arithmetic.
    let used = PlayerConfig::new(StringFamily::Cello, QualityTier::Standard, SR).friction;
    let used = scores.iter().find(|s| s.law == used).unwrap();
    let best = scores.iter().map(LawScore::score).fold(0.0, f64::max);
    assert!(used.score() >= best - TIE, "{used:?} against {best}");
}

// ---------------------------------------------------------------------------
// A player's notes
// ---------------------------------------------------------------------------

/// Pitch and steadiness of a steady stretch.
fn pitch(signal: &[f32]) -> (f64, f64) {
    let f0 = estimate_f0(signal, SR, F0Search::default());
    (f0.hz, f0.clarity)
}

#[test]
fn the_same_d_open_stopped_and_across_a_crossing() {
    let _alone = alone();
    let hz = midi_hz(D3);
    let lift = 1.0;
    let note = |string: usize| {
        let mut p = player(StringFamily::Cello, QualityTier::Standard);
        let mut take = Take::default();
        p.bow_note(D3, Some(string));
        take.run(&mut p, lift);
        p.lift_bow();
        take.run(&mut p, 0.9);
        assert_eq!(p.diagnostics(), Diagnostics::default());
        take
    };
    let open = note(D_STRING);
    let stopped = note(G_STRING);

    // The same bow stroke carries the stopped D on the G string over to the
    // open D string.
    let cross = 0.7;
    let mut p = player(StringFamily::Cello, QualityTier::Standard);
    let mut crossing = Take::default();
    p.bow_note(D3, Some(G_STRING));
    crossing.run(&mut p, cross);
    p.slur_to(D3, Some(D_STRING));
    crossing.run(&mut p, 0.8);
    assert_eq!(p.diagnostics(), Diagnostics::default());

    // All of them are the D.
    let steady = (0.55, 0.95);
    for (what, signal) in [
        ("open", open.audio(steady.0, steady.1)),
        ("stopped", stopped.audio(steady.0, steady.1)),
        ("before the crossing", crossing.audio(0.4, cross)),
        (
            "after the crossing",
            crossing.audio(cross + 0.3, cross + 0.75),
        ),
    ] {
        let (f0, clarity) = pitch(signal);
        println!(
            "{what}: {:+.1} cents, clarity {clarity:.3}, {:.1} dBFS",
            cents(f0, hz),
            db(rms(signal))
        );
        assert!(
            cents(f0, hz).abs() < 10.0 && clarity > 0.9,
            "{what}: {f0} Hz, {clarity}"
        );
    }

    // They are not the same sound: the stopped one is two thirds of a
    // heavier string.
    let profile = |signal: &[f32]| harmonic_levels(signal, pitch(signal).0, 12);
    let (open_profile, stopped_profile) = (
        profile(open.audio(steady.0, steady.1)),
        profile(stopped.audio(steady.0, steady.1)),
    );
    let apart = profile_distance(&open_profile, &stopped_profile);
    // Either way a D string is left ringing when the bow goes: the bowed
    // one, or the open one beside the stopped G string, in sympathy.
    let tail = |take: &Take| {
        db(rms(take.audio(lift + 0.4, lift + 0.8))) - db(rms(take.audio(steady.0, steady.1)))
    };
    println!(
        "open against stopped: profiles {apart:.1} dB apart; ring after the bow {:.1} dB open, {:.1} dB stopped",
        tail(&open),
        tail(&stopped)
    );
    assert_eq!(open.string[frames(steady.0)], D_STRING);
    assert_eq!(stopped.string[frames(steady.0)], G_STRING);
    assert!(apart > 3.0, "{apart}");
    assert!(tail(&open) > -30.0 && tail(&stopped) > -30.0);

    // The crossing: the bow neither stops nor turns nor leaves the strings,
    // and it ends on the open string, sounding like it.
    let window = frames(cross - 0.05)..frames(cross + 0.3);
    let before = crossing.bow_speed[frames(cross) - 1];
    let slowest = crossing.bow_speed[window.clone()]
        .iter()
        .map(|v| v * before.signum())
        .fold(f64::INFINITY, f64::min);
    let lightest = crossing.bow_force[window.clone()]
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    assert!(slowest > 0.5 * before.abs(), "{slowest} of {before}");
    assert!(lightest > 0.0, "{lightest}");
    assert_eq!(crossing.string[frames(cross) - 1], G_STRING);
    assert_eq!(crossing.string[frames(cross + 0.3)], D_STRING);
    let quietest = crossing.audio[window]
        .chunks(frames(0.01))
        .map(|chunk| db(rms(chunk)))
        .fold(f64::INFINITY, f64::min);
    let sustain = db(rms(crossing.audio(0.4, cross)));
    let arrived = profile(crossing.audio(cross + 0.3, cross + 0.75));
    let left = profile(crossing.audio(0.4, cross));
    println!(
        "crossing: quietest 10 ms {:.1} dB under the note; arrives {:.1} dB from the open note and {:.1} dB from the stopped one; left {:.1} dB from the stopped one and {:.1} dB from the open one",
        sustain - quietest,
        profile_distance(&arrived, &open_profile),
        profile_distance(&arrived, &stopped_profile),
        profile_distance(&left, &stopped_profile),
        profile_distance(&left, &open_profile),
    );
    assert!(quietest > sustain - 12.0, "{quietest} against {sustain}");
    assert!(
        profile_distance(&arrived, &open_profile) < profile_distance(&arrived, &stopped_profile)
    );
    assert!(profile_distance(&left, &stopped_profile) < profile_distance(&left, &open_profile));
}

/// Which way the bridge force's sawtooth flies back: the sign of the skew
/// of its steps.
fn flyback(bridge: &[f32]) -> f64 {
    let steps: Vec<f64> = bridge.windows(2).map(|w| f64::from(w[1] - w[0])).collect();
    let scale = steps.iter().map(|s| s * s).sum::<f64>() / steps.len() as f64;
    steps.iter().map(|s| s.powi(3)).sum::<f64>() / steps.len() as f64 / scale.powf(1.5)
}

#[test]
fn a_bow_reversal_inside_a_note_keeps_the_note() {
    let _alone = alone();
    let hz = midi_hz(D3);
    let turn = 0.7;
    let mut p = player(StringFamily::Cello, QualityTier::Standard);
    let mut take = Take::default();
    p.bow_note(D3, Some(D_STRING));
    take.run(&mut p, turn);
    p.rebow();
    take.run(&mut p, 0.9);
    assert_eq!(p.diagnostics(), Diagnostics::default());

    let (down, up) = (
        take.bow_speed[frames(turn) - 1],
        take.bow_speed[frames(turn + 0.4)],
    );
    assert!(
        down * up < 0.0 && up.abs() > 0.5 * down.abs(),
        "{down} then {up}"
    );
    // The hair never left the string to do it.
    assert!(
        take.bow_force[frames(turn)..frames(turn + 0.4)]
            .iter()
            .all(|&f| f > 0.0)
    );

    // The Helmholtz corner now travels the other way round.
    let (was, is) = (
        flyback(&take.bridge[frames(0.4)..frames(turn)]),
        flyback(&take.bridge[frames(turn + 0.4)..frames(turn + 0.85)]),
    );
    let classifier = RegimeClassifier::bridge_force(SR, hz, 1e-4);
    let regime = |from: f64, to: f64| {
        classifier
            .classify(&take.bridge[frames(from)..frames(to)])
            .regime
    };
    // From when on the string lets go once a period again, in steps of a
    // twentieth of a second.
    let settled = (0..16)
        .map(|k| 0.05 * k as f64)
        .find(|&after| {
            (0..)
                .map(|k| turn + after + 0.05 * k as f64)
                .take_while(|&from| from + 0.1 <= turn + 0.9)
                .all(|from| regime(from, from + 0.1) == BowRegime::Helmholtz)
        })
        .unwrap_or(f64::NAN);
    println!(
        "reversal: one slip a period again from {:.0} ms after the turn",
        1000.0 * settled
    );

    let (before, before_clarity) = pitch(take.audio(0.4, turn));
    let (after, after_clarity) = pitch(take.audio(turn + 0.4, turn + 0.85));
    let change = analyze_transition(&take.audio, SR, turn, hz, hz, &TransitionConfig::default());
    println!(
        "reversal: {:+.1} then {:+.1} cents, clarity {before_clarity:.3} then {after_clarity:.3}, dip {:.1} dB, flyback skew {was:.1} then {is:.1}",
        cents(before, hz),
        cents(after, hz),
        change.amplitude_dip_db
    );
    assert!(
        was * is < 0.0 && was.abs() > 1.0 && is.abs() > 1.0,
        "{was} then {is}"
    );
    assert_eq!(regime(0.4, turn), BowRegime::Helmholtz);
    assert!(settled <= 0.4, "{settled}");
    assert!(cents(before, hz).abs() < 10.0 && cents(after, hz).abs() < 10.0);
    assert!(before_clarity > 0.9 && after_clarity > 0.9);
    // The note dips where the bow stands still and comes back.
    assert!(
        change.amplitude_dip_db < -1.0 && change.amplitude_dip_db > -15.0,
        "{change:?}"
    );
    let (level_before, level_after) = (
        db(rms(take.audio(0.4, turn))),
        db(rms(take.audio(turn + 0.4, turn + 0.85))),
    );
    println!("reversal: {level_before:.1} dBFS down-bow, {level_after:.1} dBFS up-bow");
    assert!(
        (level_before - level_after).abs() < 6.0,
        "{level_before} then {level_after}"
    );
}

#[test]
fn the_open_d_rings_in_sympathy_until_it_is_touched() {
    let _alone = alone();
    let lift = 0.8;
    // A D stopped on the G string, with the open D string next to it free,
    // touched, stopped a tone up, or touched while it rings.
    let take = |prepare: &dyn Fn(&mut PlayerInstrument), touch_at: Option<f64>| {
        let mut p = player(StringFamily::Cello, QualityTier::Standard);
        prepare(&mut p);
        let mut take = Take::default();
        p.bow_note(D3, Some(G_STRING));
        take.run(&mut p, lift);
        p.lift_bow();
        match touch_at {
            Some(at) => {
                take.run(&mut p, at);
                p.damp_string(D_STRING, true);
                take.run(&mut p, 0.9 - at);
            }
            None => take.run(&mut p, 0.9),
        }
        assert_eq!(p.diagnostics(), Diagnostics::default());
        take
    };
    let free = take(&|_| {}, None);
    let touched = take(&|p| p.damp_string(D_STRING, true), None);
    let stopped = take(
        &|p| {
            let (_, ratio) = p.fingering(D3 + 2.0, Some(D_STRING));
            p.set_left_hand(
                D_STRING,
                StringLeftHandCommand {
                    stop_ratio: ratio,
                    finger_pressure: 1.0,
                    ..StringLeftHandCommand::default()
                },
            );
        },
        None,
    );
    let touched_late = take(&|_| {}, Some(0.4));

    let against_touched = analyze_sympathetic_contrast(&free.audio, &touched.audio, SR, lift);
    let against_stopped = analyze_sympathetic_contrast(&free.audio, &stopped.audio, SR, lift);
    // The unison partial itself, well after the bow has gone.
    let unison = |take: &Take, from: f64, to: f64| {
        harmonic_levels(take.audio(lift + from, lift + to), midi_hz(D3), 1)[0]
    };
    println!(
        "sympathetic ring: {:.1} dB over touched, {:.1} dB over stopped; unison partial free {:.1}, touched {:.1}, stopped {:.1} dB; touched while ringing {:.1} -> {:.1} dB (free {:.1} -> {:.1})",
        against_touched.contrast_db,
        against_stopped.contrast_db,
        unison(&free, 0.5, 0.85),
        unison(&touched, 0.5, 0.85),
        unison(&stopped, 0.5, 0.85),
        unison(&touched_late, 0.2, 0.4),
        unison(&touched_late, 0.6, 0.85),
        unison(&free, 0.2, 0.4),
        unison(&free, 0.6, 0.85),
    );
    assert!(against_touched.contrast_db > 6.0, "{against_touched:?}");
    assert!(against_stopped.contrast_db > 6.0, "{against_stopped:?}");
    assert!(unison(&free, 0.5, 0.85) > unison(&touched, 0.5, 0.85) + 12.0);
    assert!(unison(&free, 0.5, 0.85) > unison(&stopped, 0.5, 0.85) + 12.0);
    // Until the finger comes down the ring is the free one, bit for bit.
    let until = frames(lift + 0.4);
    assert!(free.audio[..until] == touched_late.audio[..until]);
    assert!(unison(&touched_late, 0.6, 0.85) < unison(&free, 0.6, 0.85) - 12.0);
}

#[test]
fn con_sordino_brings_the_bridge_hill_down() {
    let _alone = alone();
    let hz = midi_hz(D3);
    let note = |mute_grams: f64| {
        let mut p = player(StringFamily::Cello, QualityTier::Standard);
        p.set_humanize(0.0);
        p.set_mute_grams(mute_grams);
        let mut take = Take::default();
        p.bow_note(D3, Some(D_STRING));
        take.run(&mut p, 1.3);
        assert_eq!(p.diagnostics(), Diagnostics::default());
        take
    };
    let (plain, muted) = (note(0.0), note(5.0));
    let partials = 40;
    let levels = |take: &Take| {
        let steady = take.audio(0.6, 1.3);
        harmonic_levels(steady, pitch(steady).0, partials)
    };
    let (plain_levels, muted_levels) = (levels(&plain), levels(&muted));
    // Power of the partials between two frequencies, dB.
    let band = |levels: &[f64], from_hz: f64, to_hz: f64| {
        let power: f64 = levels
            .iter()
            .enumerate()
            .filter(|(k, _)| (from_hz..to_hz).contains(&((k + 1) as f64 * hz)))
            .map(|(_, level)| 10f64.powf(level / 10.0))
            .sum();
        10.0 * power.max(1e-24).log10()
    };
    // Where the partials around the hill balance.
    let hill = |levels: &[f64]| {
        let (mut moment, mut total) = (0.0, 0.0);
        for (k, level) in levels.iter().enumerate() {
            let at = (k + 1) as f64 * hz;
            if (600.0..3000.0).contains(&at) {
                let power = 10f64.powf(level / 10.0);
                moment += power * at;
                total += power;
            }
        }
        moment / total
    };
    let (plain_pitch, plain_clarity) = pitch(plain.audio(0.6, 1.3));
    let (muted_pitch, muted_clarity) = pitch(muted.audio(0.6, 1.3));
    println!(
        "con sordino: under 500 Hz {:+.1} dB, 1.4-3 kHz {:+.1} dB, 3-6 kHz {:+.1} dB; hill balance {:.0} -> {:.0} Hz; pitch {:+.1} -> {:+.1} cents",
        band(&muted_levels, 0.0, 500.0) - band(&plain_levels, 0.0, 500.0),
        band(&muted_levels, 1400.0, 3000.0) - band(&plain_levels, 1400.0, 3000.0),
        band(&muted_levels, 3000.0, 6000.0) - band(&plain_levels, 3000.0, 6000.0),
        hill(&plain_levels),
        hill(&muted_levels),
        cents(plain_pitch, hz),
        cents(muted_pitch, hz),
    );
    assert!(plain_clarity > 0.9 && muted_clarity > 0.9);
    assert!(cents(muted_pitch, hz).abs() < 10.0);
    assert!(
        (band(&muted_levels, 0.0, 500.0) - band(&plain_levels, 0.0, 500.0)).abs() < 3.0,
        "a mute leaves the low partials alone"
    );
    assert!(band(&muted_levels, 1400.0, 3000.0) < band(&plain_levels, 1400.0, 3000.0) - 3.0);
    assert!(hill(&muted_levels) < 0.95 * hill(&plain_levels));
}

// ---------------------------------------------------------------------------
// Block sizes and checkpoints
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Act {
    Intent(MusicalIntent),
    Bow(f64, Option<usize>),
    Slur(f64, Option<usize>),
    Rebow,
    Lift,
    Pluck(f64, bool),
    Mute(f64),
}

fn act(player: &mut PlayerInstrument, act: Act) {
    match act {
        Act::Intent(intent) => player.set_intent(intent),
        Act::Bow(midi, string) => player.bow_note(midi, string),
        Act::Slur(midi, string) => player.slur_to(midi, string),
        Act::Rebow => player.rebow(),
        Act::Lift => player.lift_bow(),
        Act::Pluck(midi, snap) => player.pluck_note(midi, None, snap),
        Act::Mute(grams) => player.set_mute_grams(grams),
    }
}

/// Frames at which the phrase does something.
const CROSSING_AT: usize = 16_800;
const THROW_AT: usize = 50_400;
const SNAP_AT: usize = 84_000;
const PHRASE_END: usize = 105_600;

/// A phrase that goes through everything the player keeps state for: a
/// stopped note with vibrato, a crossing to an open string inside the
/// stroke, a bow turn, a lift, two thrown strokes, a mute, a pluck and a
/// snapped pluck.
fn phrase() -> Vec<(usize, Act)> {
    let singing = MusicalIntent {
        vibrato_depth: 18.0,
        ..MusicalIntent::default()
    };
    let thrown = MusicalIntent {
        technique: Technique::Spiccato,
        dynamic: 0.7,
        ..MusicalIntent::default()
    };
    vec![
        (0, Act::Intent(singing)),
        (0, Act::Bow(55.0, Some(D_STRING))),
        (CROSSING_AT, Act::Slur(57.0, Some(A_STRING))),
        (33_600, Act::Rebow),
        (45_600, Act::Lift),
        (THROW_AT, Act::Intent(thrown)),
        (THROW_AT, Act::Bow(D3, None)),
        (62_400, Act::Bow(52.0, None)),
        (72_000, Act::Lift),
        (74_400, Act::Mute(5.0)),
        (74_400, Act::Intent(MusicalIntent::default())),
        (74_400, Act::Pluck(43.0, false)),
        (SNAP_AT, Act::Pluck(38.0, true)),
    ]
}

/// Plays the frames `from..to` of `script` in blocks of the sizes `blocks`
/// cycles through, appending to `out`.
fn play(
    player: &mut PlayerInstrument,
    script: &[(usize, Act)],
    (from, to): (usize, usize),
    blocks: &[usize],
    out: &mut [Vec<f32>; 2],
) {
    let [left, right] = out;
    let mut next = script.partition_point(|(at, _)| *at < from);
    let (mut now, mut turn) = (from, 0);
    while now < to {
        while next < script.len() && script[next].0 == now {
            act(player, script[next].1);
            next += 1;
        }
        let until = script.get(next).map_or(to, |(at, _)| (*at).min(to));
        let n = blocks[turn % blocks.len()].min(until - now);
        turn += 1;
        let start = left.len();
        left.resize(start + n, 0.0);
        right.resize(start + n, 0.0);
        player.process(&mut left[start..], &mut right[start..]);
        now += n;
    }
}

fn bits(signal: &[f32]) -> Vec<u32> {
    signal.iter().map(|x| x.to_bits()).collect()
}

#[test]
fn irregular_blocks_and_restored_checkpoints_render_the_same_bits() {
    let _alone = alone();
    let script = phrase();
    for tier in QualityTier::ALL {
        let config = PlayerConfig::new(StringFamily::Cello, tier, SR);

        // Where the phrase is in the middle of things: the bow halfway
        // between two strings, the hair of a thrown bow on the string, a
        // finger pulling a string up.
        let mut scout = PlayerInstrument::new(config);
        let mut scratch = [Vec::new(), Vec::new()];
        play(&mut scout, &script, (0, CROSSING_AT), &[4096], &mut scratch);
        assert_eq!(scout.telemetry().string, D_STRING);
        let mut mid_crossing = CROSSING_AT;
        while scout.telemetry().string == D_STRING {
            mid_crossing += 1;
            play(
                &mut scout,
                &script,
                (mid_crossing - 1, mid_crossing),
                &[1],
                &mut scratch,
            );
            assert!(
                mid_crossing < CROSSING_AT + frames(0.2),
                "the bow never crossed"
            );
        }
        assert!(scout.telemetry().bow_normal_force_n > 0.0);
        play(
            &mut scout,
            &script,
            (mid_crossing, THROW_AT),
            &[4096],
            &mut scratch,
        );
        assert_eq!(
            scout.telemetry().bow_normal_force_n,
            0.0,
            "the bow is in the air"
        );
        let mut mid_bounce = THROW_AT;
        while scout.telemetry().bow_normal_force_n == 0.0 {
            mid_bounce += 1;
            play(
                &mut scout,
                &script,
                (mid_bounce - 1, mid_bounce),
                &[1],
                &mut scratch,
            );
            assert!(mid_bounce < THROW_AT + frames(0.2), "the bow never landed");
        }
        mid_bounce += frames(0.0005);
        let mid_snap = SNAP_AT + frames(0.006);

        let mut whole = [Vec::new(), Vec::new()];
        let mut reference = PlayerInstrument::new(config);
        play(&mut reference, &script, (0, PHRASE_END), &[256], &mut whole);
        assert_eq!(reference.diagnostics(), Diagnostics::default(), "{tier:?}");
        let level = db(rms(&whole[0]));
        assert!(
            level > -50.0,
            "{tier:?}: the phrase is silent ({level} dBFS)"
        );

        let mut ragged = [Vec::new(), Vec::new()];
        let mut other = PlayerInstrument::new(config);
        play(
            &mut other,
            &script,
            (0, PHRASE_END),
            &[1, 7, 480, 3, 64, 129, 1024, 31, 2, 4096],
            &mut ragged,
        );
        assert!(
            bits(&whole[0]) == bits(&ragged[0]),
            "{tier:?}: left differs across block sizes"
        );
        assert!(
            bits(&whole[1]) == bits(&ragged[1]),
            "{tier:?}: right differs across block sizes"
        );

        for (what, at) in [
            ("mid-crossing", mid_crossing),
            ("mid-bounce", mid_bounce),
            ("mid-pluck", mid_snap),
        ] {
            let mut first = PlayerInstrument::new(config);
            let mut head = [Vec::new(), Vec::new()];
            play(&mut first, &script, (0, at), &[333], &mut head);
            if what == "mid-bounce" {
                assert!(
                    first.telemetry().bow_normal_force_n > 0.0,
                    "{tier:?}: not on the string"
                );
            }
            let mut blob = vec![0u8; first.snapshot_byte_len()];
            assert_eq!(first.write_snapshot(SR, &mut blob), Ok(blob.len()));

            // A new instrument takes the checkpoint and goes on as the
            // first would have.
            let mut second = PlayerInstrument::new(config);
            assert_eq!(second.read_snapshot(SR, &blob), Ok(()));
            let mut again = vec![0u8; second.snapshot_byte_len()];
            assert_eq!(second.write_snapshot(SR, &mut again), Ok(blob.len()));
            assert!(
                blob == again,
                "{tier:?} {what}: the checkpoint does not survive a round trip"
            );
            let mut tail = [Vec::new(), Vec::new()];
            play(
                &mut second,
                &script,
                (at, PHRASE_END),
                &[97, 512],
                &mut tail,
            );
            for channel in 0..2 {
                assert!(
                    bits(&whole[channel][..at]) == bits(&head[channel]),
                    "{tier:?} {what}: channel {channel} differs before the checkpoint"
                );
                assert!(
                    bits(&whole[channel][at..]) == bits(&tail[channel]),
                    "{tier:?} {what}: channel {channel} differs after the restore"
                );
            }
            assert_eq!(second.diagnostics(), Diagnostics::default());

            // A checkpoint is only good for the instrument it came from.
            assert!(second.read_snapshot(44_100, &blob).is_err());
            assert!(second.read_snapshot(SR, &blob[..blob.len() - 1]).is_err());
            let mut stranger = PlayerInstrument::new(PlayerConfig {
                instrument_seed: 7,
                ..config
            });
            assert_eq!(
                stranger.read_snapshot(SR, &blob),
                Err(SnapshotError::CorruptPayload)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Sections
// ---------------------------------------------------------------------------

#[test]
fn a_player_of_a_section_alone_is_that_player_bit_for_bit() {
    let _alone = alone();
    let script = phrase();
    let length = 60_000;
    for tier in QualityTier::ALL {
        let base = PlayerConfig::new(StringFamily::Cello, tier, SR);
        let seats = 4;
        let solos: Vec<[Vec<f32>; 2]> = (0..seats)
            .map(|seat| {
                let mut solo =
                    PlayerInstrument::new(StringInstrumentBank::player_config(base, seat));
                let mut out = [Vec::new(), Vec::new()];
                play(&mut solo, &script, (0, length), &[211], &mut out);
                assert_eq!(solo.diagnostics(), Diagnostics::default());
                out
            })
            .collect();
        // Different players of the section are different players.
        assert!(bits(&solos[0][0]) != bits(&solos[1][0]), "{tier:?}");

        // The section's own way of being played: every event at its frame,
        // whatever the block.
        let render = |seated: &[usize]| {
            let mut bank = StringInstrumentBank::new(base, seats);
            for seat in 0..seats {
                bank.set_playing(seat, seated.contains(&seat));
            }
            let (mut left, mut right) = (vec![0.0f32; length], vec![0.0f32; length]);
            let (mut now, mut next) = (0, 0);
            while now < length {
                while next < script.len() && script[next].0 == now {
                    for &seat in seated {
                        act(bank.player(seat), script[next].1);
                    }
                    next += 1;
                }
                let until = script.get(next).map_or(length, |(at, _)| (*at).min(length));
                let n = 700.min(until - now);
                bank.process(&mut left[now..now + n], &mut right[now..now + n]);
                now += n;
            }
            assert_eq!(bank.diagnostics(), Diagnostics::default());
            [left, right]
        };
        for seat in [0, 3] {
            let section = render(&[seat]);
            for channel in 0..2 {
                assert!(
                    bits(&section[channel]) == bits(&solos[seat][channel]),
                    "{tier:?}: seat {seat} alone in the section is not the solo player"
                );
            }
        }
        // And the whole section is its players added up, in seat order.
        let section = render(&[0, 1, 2, 3]);
        for channel in 0..2 {
            let sum: Vec<f32> = (0..length)
                .map(|i| {
                    (1..seats).fold(solos[0][channel][i], |sum, seat| {
                        sum + solos[seat][channel][i]
                    })
                })
                .collect();
            assert!(
                bits(&section[channel]) == bits(&sum),
                "{tier:?}: the section is not the sum"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Cost
// ---------------------------------------------------------------------------

/// What rendering costs in callbacks of `CALLBACK` frames.
#[derive(Clone, Copy, Debug)]
struct Cost {
    /// Milliseconds one second of audio takes.
    ms_per_s: f64,
    /// The callback only one in a thousand is slower than, and the slowest, us.
    p999_us: f64,
    max_us: f64,
}

const CALLBACK: usize = 128;
const COST_STRETCH_S: f64 = 3.0;

/// Times `stretches` stretches of a bowed note with vibrato, every other
/// string ringing, callback by callback, and keeps the calmest: whatever
/// else the machine was doing only ever makes a stretch slower.
fn cost(stretches: usize, mut render: impl FnMut(&mut [f32], &mut [f32])) -> Cost {
    let (mut left, mut right) = (vec![0.0f32; CALLBACK], vec![0.0f32; CALLBACK]);
    let callbacks = frames(COST_STRETCH_S) / CALLBACK;
    for _ in 0..callbacks / 12 {
        render(&mut left, &mut right);
    }
    let mut times = vec![0.0f64; callbacks];
    let mut best = Cost {
        ms_per_s: f64::INFINITY,
        p999_us: f64::INFINITY,
        max_us: f64::INFINITY,
    };
    for _ in 0..stretches {
        for time in times.iter_mut() {
            let start = Instant::now();
            render(&mut left, &mut right);
            *time = start.elapsed().as_secs_f64();
        }
        let total: f64 = times.iter().sum();
        times.sort_by(f64::total_cmp);
        let rank = ((callbacks as f64 * 0.999).ceil() as usize).min(callbacks) - 1;
        let seconds = (callbacks * CALLBACK) as f64 / f64::from(SR);
        best = Cost {
            ms_per_s: best.ms_per_s.min(1e3 * total / seconds),
            p999_us: best.p999_us.min(1e6 * times[rank]),
            max_us: best.max_us.min(1e6 * times[callbacks - 1]),
        };
    }
    best
}

/// Upper bounds on what one second at 48 kHz costs one core, ms, and on the
/// 128-frame callback only one in a thousand is slower than, us, in a
/// release build. A soloist plays in real time with room to spare at either
/// tier. A section costs its players added up: sixteen at Monitor fit one
/// core. The workspace's test profile stops short of the optimizer's last
/// level and is allowed `UNOPTIMIZED` times as much.
const SOLO_STANDARD_BUDGET: (f64, f64) = (200.0, 550.0);
const SOLO_MONITOR_BUDGET: (f64, f64) = (45.0, 200.0);
const SECTION_MONITOR_BUDGET_MS: f64 = 750.0;
const UNOPTIMIZED: f64 = if cfg!(debug_assertions) { 2.5 } else { 1.0 };
/// How much more than its players alone a section may cost.
const SECTION_OVERHEAD: f64 = 1.25;

#[test]
fn rendering_costs_what_it_is_budgeted() {
    let _alone = alone();
    let singing = MusicalIntent {
        vibrato_depth: 18.0,
        ..MusicalIntent::default()
    };
    let solo = |tier: QualityTier, stretches: usize| {
        let mut p = player(StringFamily::Cello, tier);
        p.set_intent(singing);
        p.bow_note(55.0, None);
        let cost = cost(stretches, |left, right| p.process(left, right));
        assert_eq!(p.diagnostics(), Diagnostics::default());
        cost
    };
    let standard = solo(QualityTier::Standard, 4);
    let monitor = solo(QualityTier::Monitor, 6);
    let hq = solo(QualityTier::Hq, 1);

    let seated = |seats: usize| {
        let mut section = StringInstrumentBank::new(
            PlayerConfig::new(StringFamily::Cello, QualityTier::Monitor, SR),
            seats,
        );
        for seat in 0..seats {
            section.player(seat).set_intent(singing);
            section.player(seat).bow_note(55.0, None);
        }
        section
    };
    let seats = 16;
    let mut section = seated(seats);
    let sixteen = cost(3, |left, right| section.process(left, right));
    assert_eq!(section.diagnostics(), Diagnostics::default());

    // Sixty players as six desks of ten, a core each: what the slowest desk
    // takes is what the hall waits for.
    let desks = 6;
    let sixty = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..desks)
            .map(|_| {
                scope.spawn(|| {
                    let mut desk = seated(10);
                    cost(2, |left, right| desk.process(left, right))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .reduce(|a, b| Cost {
                ms_per_s: a.ms_per_s.max(b.ms_per_s),
                p999_us: a.p999_us.max(b.p999_us),
                max_us: a.max_us.max(b.max_us),
            })
            .unwrap()
    });

    println!("cost of cello at 48 kHz in {CALLBACK}-frame callbacks, one core:");
    let line = |name: &str, c: Cost| {
        println!(
            "  {name:<28} {:8.1} ms/s   p99.9 {:7.1} us   max {:7.1} us",
            c.ms_per_s, c.p999_us, c.max_us
        );
    };
    line("solo Standard", standard);
    line("solo Monitor", monitor);
    line("solo Hq", hq);
    line("16 players Monitor", sixteen);
    line("60 players Monitor, 6 cores", sixty);
    let within = |c: Cost, budget: (f64, f64), what: &str| {
        assert!(
            c.ms_per_s < UNOPTIMIZED * budget.0,
            "{what}: {} ms/s",
            c.ms_per_s
        );
        assert!(
            c.p999_us < UNOPTIMIZED * budget.1,
            "{what}: p99.9 {} us",
            c.p999_us
        );
    };
    within(standard, SOLO_STANDARD_BUDGET, "solo Standard");
    within(monitor, SOLO_MONITOR_BUDGET, "solo Monitor");
    assert!(
        sixteen.ms_per_s < UNOPTIMIZED * SECTION_MONITOR_BUDGET_MS,
        "{} ms/s",
        sixteen.ms_per_s
    );
    assert!(
        sixteen.ms_per_s < SECTION_OVERHEAD * seats as f64 * monitor.ms_per_s,
        "{} ms/s for {seats} of {} ms/s",
        sixteen.ms_per_s,
        monitor.ms_per_s
    );
    assert!(
        monitor.ms_per_s < standard.ms_per_s && standard.ms_per_s < hq.ms_per_s,
        "{monitor:?} {standard:?} {hq:?}"
    );
}

// ---------------------------------------------------------------------------
// The tiers
// ---------------------------------------------------------------------------

/// Level of `signal` in 20 ms steps, dB.
fn envelope(signal: &[f32]) -> Vec<f64> {
    signal
        .chunks_exact(frames(0.02))
        .map(|chunk| db(rms(chunk)))
        .collect()
}

#[test]
fn the_tiers_agree_on_pitch_regime_and_articulation() {
    let _alone = alone();
    for family in StringFamily::ALL {
        let midi = home_note(family);
        let hz = midi_hz(midi);
        for technique in [Technique::Legato, Technique::Detache, Technique::Marcato] {
            let heard: Vec<(f64, f64, Vec<f64>)> = QualityTier::ALL
                .iter()
                .map(|&tier| {
                    let mut p = player(family, tier);
                    p.set_intent(MusicalIntent {
                        technique,
                        ..MusicalIntent::default()
                    });
                    let mut take = Take::default();
                    p.bow_note(midi, None);
                    take.run(&mut p, 1.6);
                    p.lift_bow();
                    take.run(&mut p, 0.3);
                    assert_eq!(p.diagnostics(), Diagnostics::default());
                    assert!(
                        [1.1, 1.25, 1.4]
                            .iter()
                            .all(|&t| one_slip(&take.bridge, hz, t)),
                        "{family:?} {technique:?} {tier:?}: not one slip a period"
                    );
                    let (sounding, clarity) = pitch(take.audio(1.1, 1.6));
                    assert!(
                        clarity > 0.96,
                        "{family:?} {technique:?} {tier:?}: clarity {clarity}"
                    );
                    let sustain = db(rms(take.audio(1.1, 1.6)));
                    let shape = envelope(&take.audio)
                        .iter()
                        .map(|level| level - sustain)
                        .collect();
                    (cents(sounding, hz), sustain, shape)
                })
                .collect();
            let spread = |values: &[f64]| {
                values.iter().copied().fold(f64::MIN, f64::max)
                    - values.iter().copied().fold(f64::MAX, f64::min)
            };
            let pitches: Vec<f64> = heard.iter().map(|h| h.0).collect();
            let levels: Vec<f64> = heard.iter().map(|h| h.1).collect();
            // The envelopes from the third step on: the first two hold the
            // bow's first catch, which no two renderings time alike.
            let steps = heard[0].2.len();
            let apart = (2..steps)
                .map(|k| spread(&heard.iter().map(|h| h.2[k].max(-30.0)).collect::<Vec<_>>()))
                .fold(0.0, f64::max);
            println!(
                "{family:?} {technique:?}: pitch {} cents, sustain {} dBFS, envelopes within {apart:.1} dB",
                pitches
                    .iter()
                    .map(|c| format!("{c:+.1}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                levels
                    .iter()
                    .map(|l| format!("{l:.1}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            // The contrabass's tiers flatten by different amounts under the
            // bow.
            let cents_apart = if family == StringFamily::Contrabass {
                12.0
            } else {
                5.0
            };
            assert!(
                spread(&pitches) < cents_apart,
                "{family:?} {technique:?}: {pitches:?} cents"
            );
            assert!(
                spread(&levels) < 5.0,
                "{family:?} {technique:?}: {levels:?} dBFS"
            );
            assert!(
                apart < 8.0,
                "{family:?} {technique:?}: envelopes {apart} dB apart"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The heap
// ---------------------------------------------------------------------------

#[test]
fn playing_and_checkpointing_never_touch_the_heap() {
    let _alone = alone();
    let script = phrase();
    for tier in QualityTier::ALL {
        let config = PlayerConfig::new(StringFamily::Cello, tier, SR);
        let mut p = PlayerInstrument::new(config);
        let mut out = [
            Vec::with_capacity(PHRASE_END),
            Vec::with_capacity(PHRASE_END),
        ];
        let mut blob = vec![0u8; p.snapshot_byte_len()];
        let ops = heap_ops_during(|| {
            play(&mut p, &script, (0, PHRASE_END), &[64, 1, 500], &mut out);
            p.write_snapshot(SR, &mut blob).unwrap();
            p.read_snapshot(SR, &blob).unwrap();
            p.reset();
        });
        assert_eq!(ops, 0, "{tier:?}: a solo player allocated");

        let mut bank = StringInstrumentBank::new(config, 3);
        let (mut left, mut right) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        let ops = heap_ops_during(|| {
            for seat in 0..3 {
                bank.player(seat).bow_note(55.0 + seat as f64, None);
            }
            bank.process(&mut left, &mut right);
            bank.set_playing(1, false);
            bank.process(&mut left, &mut right);
        });
        assert_eq!(ops, 0, "{tier:?}: a section allocated");
    }

    // A unit, told everything a host can tell it.
    let params = StringParamValues {
        family: 2,
        tier: 0,
        players: 3,
        ..StringParamValues::default()
    };
    let mut unit = StringInstrumentUnit::new(params, SR);
    let (mut left, mut right) = (vec![0.0f32; 2400], vec![0.0f32; 2400]);
    let strokes = [
        Stroke::Legato,
        Stroke::Legato,
        Stroke::Loure,
        Stroke::Detache,
        Stroke::Martele,
        Stroke::Marcato,
        Stroke::Staccato,
        Stroke::Spiccato,
        Stroke::Sautille,
        Stroke::Ricochet(4),
        Stroke::TremoloMeasured,
        Stroke::TremoloUnmeasured,
        Stroke::ColLegnoBattuto,
        Stroke::ColLegnoTratto,
        Stroke::Pizzicato,
        Stroke::SnapPizzicato,
        Stroke::LeftHandPizzicato,
    ];
    let ops = heap_ops_during(|| {
        for (i, stroke) in strokes.into_iter().enumerate() {
            unit.dispatch(StringEvent::BowDir(if i % 2 == 0 {
                BowDir::Down
            } else {
                BowDir::Up
            }));
            unit.dispatch(StringEvent::Mute(if i % 3 == 0 {
                Mute::On
            } else {
                Mute::Off
            }));
            unit.dispatch(StringEvent::Harmonic(if i == 3 {
                Harmonic::Natural(2)
            } else {
                Harmonic::None
            }));
            unit.dispatch(StringEvent::StringConstraint((i % 4 == 1).then_some(2)));
            unit.dispatch(StringEvent::NoteOn {
                midi: 50.0 + (i % 5) as f64,
                stroke,
            });
            unit.set_player_lane(i % 3, PlayerLane::Dynamic, 0.3 + 0.04 * i as f64, 960);
            unit.set_string_lane(2, StringLane::VibratoDepth, 2.0 * i as f64, 480);
            unit.set_string_lane(2, StringLane::Tuning, i as f64, 0);
            unit.set_params(StringParamValues {
                gain_db: -(i as f32),
                mute_grams: 2.0,
                ..params
            });
            unit.process(&mut left, &mut right);
            if i % 2 == 1 {
                unit.dispatch(StringEvent::NoteOff);
            }
            unit.process(&mut left[..777], &mut right[..777]);
        }
        unit.hold_bow(0, true);
        unit.hold_string(1, true);
        unit.set_player_lane(0, PlayerLane::BowSpeed, 0.2, 480);
        unit.set_player_lane(0, PlayerLane::BowForce, 0.5, 480);
        unit.set_player_lane(0, PlayerLane::BowAngle, 1.0, 0);
        unit.set_string_lane(1, StringLane::StopRatio, 0.8, 240);
        unit.set_string_lane(1, StringLane::FingerPressure, 1.0, 0);
        unit.process(&mut left, &mut right);
        unit.hold_bow(0, false);
        unit.hold_string(1, false);
        unit.process(&mut left, &mut right);
    });
    assert_eq!(ops, 0, "a unit allocated");
    assert!(left.iter().chain(&right).all(|x| x.is_finite()));
    assert_eq!(unit.diagnostics(), Diagnostics::default());
}

/// The note each family's regression strokes are played on: the open string
/// its gate battery uses.
fn home_note(family: StringFamily) -> f64 {
    match family {
        StringFamily::Violin => 69.0,
        StringFamily::Viola => 62.0,
        StringFamily::Cello => 50.0,
        StringFamily::Contrabass => 38.0,
    }
}

/// Whether the bridge force around `at_s` shows one slip a period.
fn one_slip(bridge: &[f32], hz: f64, at_s: f64) -> bool {
    let classifier = RegimeClassifier::bridge_force(SR, hz, 1e-5);
    let span = (8.0 * f64::from(SR) / hz) as usize;
    let from = frames(at_s);
    from + span <= bridge.len()
        && classifier.classify(&bridge[from..from + span]).regime == BowRegime::Helmholtz
}

const DYNAMICS: [f32; 8] = [0.25, 0.5, 0.65, 0.75, 0.85, 0.9, 0.95, 1.0];
/// Least the partials of a sustained note stand over the bow's noise, dB.
const MIN_HNR_DB: f64 = 16.0;

#[test]
fn every_dynamic_up_to_fortissimo_speaks_with_one_slip_a_period() {
    let _alone = alone();
    let mut faults = Vec::new();
    for family in StringFamily::ALL {
        let midi = home_note(family);
        let hz = midi_hz(midi);
        let (mut levels, mut centroids) = (Vec::new(), Vec::new());
        for dynamic in DYNAMICS {
            let mut p = player(family, QualityTier::Standard);
            p.set_intent(MusicalIntent {
                dynamic,
                ..MusicalIntent::default()
            });
            let mut take = Take::default();
            p.bow_note(midi, None);
            take.run(&mut p, 1.3);
            assert_eq!(p.diagnostics(), Diagnostics::default());
            let steady = take.audio(0.8, 1.3);
            let tone = analyze_harmonics(steady, SR, F0Search::default());
            let locked = [0.8, 0.95, 1.1]
                .iter()
                .all(|&t| one_slip(&take.bridge, hz, t));
            println!(
                "{family:?} dynamic {dynamic:.2}: {} {:.1} dBFS, centroid {:.0} Hz, HNR {:.1} dB, clarity {:.3}, {:+.1} cents",
                if locked { "one slip" } else { "NOT one slip" },
                tone.level_dbfs,
                tone.centroid_hz,
                tone.hnr_db,
                tone.f0.clarity,
                cents(tone.f0.hz, hz),
            );
            if !locked {
                faults.push(format!("{family:?} at {dynamic}: not one slip a period"));
            }
            if tone.hnr_db < MIN_HNR_DB || tone.f0.clarity < 0.96 {
                faults.push(format!(
                    "{family:?} at {dynamic}: HNR {:.1} dB, clarity {:.3}",
                    tone.hnr_db, tone.f0.clarity
                ));
            }
            levels.push(tone.level_dbfs);
            centroids.push(tone.centroid_hz);
        }
        // Louder with every step, and brighter at fortissimo (0.95 and 1.0)
        // than at pianissimo (0.25).
        for (pair, dynamic) in levels.windows(2).zip(&DYNAMICS[1..]) {
            if pair[1] <= pair[0] {
                faults.push(format!(
                    "{family:?} at {dynamic}: {:.1} dBFS after {:.1}",
                    pair[1], pair[0]
                ));
            }
        }
        let pp_centroid = centroids[0];
        let ff95_centroid = centroids[DYNAMICS.len() - 2];
        let ff100_centroid = centroids[DYNAMICS.len() - 1];
        if ff95_centroid <= pp_centroid || ff100_centroid <= pp_centroid {
            faults.push(format!(
                "{family:?}: no pp->ff brightness bloom (0.25: {pp_centroid:.0} Hz, 0.95: {ff95_centroid:.0} Hz, 1.00: {ff100_centroid:.0} Hz)"
            ));
        }
        println!(
            "{family:?}: {:.1} dB from soft to loud, centroid x{:.2} (0.95: x{:.2})",
            levels[levels.len() - 1] - levels[0],
            ff100_centroid / pp_centroid,
            ff95_centroid / pp_centroid,
        );
    }
    assert!(faults.is_empty(), "{faults:#?}");
}

#[test]
fn loud_bow_turns_recover_and_both_directions_sound_alike() {
    let _alone = alone();
    const STROKE_S: f64 = 0.7;
    const TURNS: usize = 5;
    let (mut cases, mut late) = (0, Vec::new());
    let mut faults = Vec::new();
    for family in StringFamily::ALL {
        let midi = home_note(family);
        let hz = midi_hz(midi);
        // Contrabass D2 (73.4 Hz) has a 13.6 ms period (6x violin A4), so
        // its turn-recovery window is scaled to ~18 periods (250 ms) while
        // every other family settles inside 180 ms.
        let settle_bound_s = if family == StringFamily::Contrabass {
            0.25
        } else {
            0.18
        };
        let spread_bound_db = if family == StringFamily::Contrabass {
            2.0
        } else {
            1.5
        };
        for dynamic in [0.75f32, 0.9, 0.95, 1.0] {
            let mut p = player(family, QualityTier::Standard);
            p.set_intent(MusicalIntent {
                dynamic,
                ..MusicalIntent::default()
            });
            let mut take = Take::default();
            p.bow_note(midi, None);
            take.run(&mut p, STROKE_S);
            for _ in 0..TURNS {
                p.rebow();
                take.run(&mut p, STROKE_S);
            }
            assert_eq!(p.diagnostics(), Diagnostics::default());
            let mut levels = Vec::new();
            let mut slowest: f64 = 0.0;
            for stroke in 0..=TURNS {
                let from = stroke as f64 * STROKE_S;
                levels.push(db(rms(take.audio(from + 0.35, from + STROKE_S - 0.03))));
                if stroke == 0 {
                    continue;
                }
                // The turn is over once the string keeps letting go once a
                // period.
                let mut t = 0.0;
                let recovered = loop {
                    if (0..3).all(|k| one_slip(&take.bridge, hz, from + t + 0.02 * f64::from(k))) {
                        break t;
                    }
                    t += 0.01;
                    if t > 0.5 {
                        break f64::INFINITY;
                    }
                };
                slowest = slowest.max(recovered);
                cases += 1;
                if recovered >= settle_bound_s {
                    late.push(format!(
                        "{family:?} at {dynamic}, turn {stroke}: {:.0} ms",
                        1e3 * recovered
                    ));
                }
            }
            let mean = levels.iter().sum::<f64>() / levels.len() as f64;
            let spread = levels.iter().map(|l| (l - mean).abs()).fold(0.0, f64::max);
            println!(
                "{family:?} dynamic {dynamic:.2}: slowest turn {:.0} ms; strokes {} dBFS (within {spread:.2} dB)",
                1e3 * slowest,
                levels
                    .iter()
                    .map(|l| format!("{l:.1}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            if spread > spread_bound_db {
                faults.push(format!(
                    "{family:?} at {dynamic}: strokes {spread:.2} dB from their mean"
                ));
            }
        }
    }
    println!(
        "bow turns: {} of {cases} back to one slip a period inside deadline",
        cases - late.len()
    );
    assert!(20 * late.len() <= cases, "{late:#?}");
    assert!(faults.is_empty(), "{faults:#?}");
}

// ---------------------------------------------------------------------------
// The kernel a host drives
// ---------------------------------------------------------------------------

/// `synth.string_instrument` as the registry builds it: one cellist at the
/// Standard tier, with `overrides` over the catalogue's defaults.
fn cello_kernel(overrides: &[(usize, f32)]) -> StringInstrumentKernel {
    let spec = builtin_device_specs()
        .into_iter()
        .find(|spec| spec.type_id == catalogue::TYPE_ID)
        .expect("synth.string_instrument is a builtin device");
    let mut values: Vec<f32> = spec
        .params
        .iter()
        .map(|param| param.default_value)
        .collect();
    values[catalogue::FAMILY] = 2.0;
    values[catalogue::TIER] = 1.0;
    values[catalogue::PLAYERS] = 1.0;
    for &(index, value) in overrides {
        values[index] = value;
    }
    StringInstrumentKernel::with_params(NodeId(1), SR, &values)
}

/// What a kernel played, and what its first player's bow was doing at the
/// end of each block.
#[derive(Default)]
struct Session {
    audio: Vec<f32>,
    bow_speed: Vec<f64>,
    contact: Vec<f64>,
    bow_force: Vec<f64>,
    string: Vec<usize>,
}

const SESSION_BLOCK: usize = 32;

impl Session {
    /// Renders `seconds` of `kernel` from frame 0, with `events` at their
    /// frames in the order given.
    fn play(
        kernel: &mut StringInstrumentKernel,
        seconds: f64,
        events: &[(usize, GestureKind)],
    ) -> Self {
        let mut session = Self::default();
        let total = frames(seconds);
        let silence = [0.0f32; SESSION_BLOCK];
        let (mut left, mut right) = ([0.0f32; SESSION_BLOCK], [0.0f32; SESSION_BLOCK]);
        let mut start = 0;
        while start < total {
            let len = (total - start).min(SESSION_BLOCK);
            let block: Vec<GestureEvent> = events
                .iter()
                .filter(|&&(frame, _)| frame >= start && frame < start + len)
                .map(|&(frame, kind)| GestureEvent {
                    sample_offset: (frame - start) as u32,
                    kind,
                })
                .collect();
            render_block(
                kernel,
                start,
                &block,
                &silence[..len],
                &mut left[..len],
                &mut right[..len],
            );
            session.audio.extend(
                left[..len]
                    .iter()
                    .zip(&right[..len])
                    .map(|(l, r)| 0.5 * (l + r)),
            );
            let felt = kernel.section().player(0).telemetry();
            session.bow_speed.push(felt.bow_speed_m_s);
            session.contact.push(felt.contact_fraction);
            session.bow_force.push(felt.bow_normal_force_n);
            session.string.push(felt.string);
            start += len;
        }
        assert_eq!(kernel.section().diagnostics(), Diagnostics::default());
        session
    }

    fn audio(&self, from_s: f64, to_s: f64) -> &[f32] {
        &self.audio[frames(from_s)..frames(to_s).min(self.audio.len())]
    }

    /// The block that ends nearest `seconds`.
    fn block(&self, seconds: f64) -> usize {
        (frames(seconds) / SESSION_BLOCK).min(self.string.len() - 1)
    }

    /// Level of the quietest 10 ms between two times against the level of
    /// `note`, dB.
    fn dip(&self, from_s: f64, to_s: f64, note: f64) -> f64 {
        let quietest = self
            .audio(from_s, to_s)
            .windows(frames(0.01))
            .step_by(48)
            .map(rms)
            .fold(f64::INFINITY, f64::min);
        db(quietest) - note
    }
}

fn render_block(
    kernel: &mut StringInstrumentKernel,
    start: usize,
    events: &[GestureEvent],
    silence: &[f32],
    left: &mut [f32],
    right: &mut [f32],
) {
    let len = left.len();
    let ticks = |frames: usize| ScoreTick((2 * CANONICAL_PPQ * frames as i64) / i64::from(SR));
    let transport = TransportSlice {
        start_frame: start as u64,
        start_tick: ticks(start),
        end_tick: ticks(start + len),
        frames: len as u32,
    };
    let inputs = [silence, silence];
    let mut outputs: [&mut [f32]; 2] = [left, right];
    let mut audio = AudioBlock {
        frames: len,
        inputs: &inputs,
        sidechain: &[],
        outputs: &mut outputs,
    };
    let _ = kernel.process(transport, events, &mut audio);
}

fn note_on(at_s: f64, voice_slot: u16, midi: f64) -> (usize, GestureKind) {
    let kind = GestureKind::NoteOn {
        voice_slot,
        voicing_id: DefId(1),
        tone_id: DefId(1 + u64::from(voice_slot)),
        pitch_midi: midi,
        velocity: 0.8,
    };
    (frames(at_s), kind)
}

fn note_off(at_s: f64, voice_slot: u16) -> (usize, GestureKind) {
    let kind = GestureKind::NoteOff {
        voice_slot,
        tone_id: DefId(1 + u64::from(voice_slot)),
        release_velocity: 0.0,
    };
    (frames(at_s), kind)
}

fn glide_to(at_s: f64, voice_slot: u16, midi: f64) -> (usize, GestureKind) {
    let kind = GestureKind::NoteGlide {
        voice_slot,
        voicing_id: DefId(1),
        predecessor_tone_id: DefId(1 + u64::from(voice_slot)),
        tone_id: DefId(100),
        target_pitch_midi: midi,
        glide_frames: 0,
        velocity: 0.8,
    };
    (frames(at_s), kind)
}

fn technique(at_s: f64, tone: u64, technique: StringTechnique) -> (usize, GestureKind) {
    (
        frames(at_s),
        GestureKind::StringTechniqueSet {
            tone_id: DefId(tone),
            technique,
        },
    )
}

fn bowed(string: usize, bow_dir: BowDirection, bow_span_id: u32) -> StringTechnique {
    StringTechnique {
        stroke: Some(StringStroke::Legato),
        bow_dir,
        string_constraint: StringConstraint::Required(string as u8),
        bow_span_id,
        ..StringTechnique::default()
    }
}

/// Catalogue values of a plain, even note: nothing but the bow and the
/// fingers moves it.
const PLAIN: [(usize, f32); 1] = [(catalogue::VIBRATO_DEPTH, 0.0)];

#[test]
fn a_glide_takes_the_string_its_technique_asks_for() {
    let _alone = alone();
    const A3: f64 = 57.0;
    const B3: f64 = 59.0;
    const AT: f64 = 0.8;
    let run = |onto: usize| {
        let mut kernel = cello_kernel(&PLAIN);
        let events = [
            technique(0.0, 1, bowed(G_STRING, BowDirection::Down, 1)),
            note_on(0.0, 0, A3),
            // The same bow goes on: only the string is said again.
            technique(AT, 100, bowed(onto, BowDirection::Auto, 1)),
            glide_to(AT, 0, B3),
        ];
        Session::play(&mut kernel, 1.8, &events)
    };
    let (stays, crosses) = (run(G_STRING), run(D_STRING));

    // Both bow the first note on the G string, bit for bit the same.
    assert_eq!(stays.string[stays.block(AT - 0.05)], G_STRING);
    assert_eq!(bits(stays.audio(0.0, AT)), bits(crosses.audio(0.0, AT)));
    // One stays there and one is on the D string for the second.
    assert_eq!(stays.string[stays.block(1.7)], G_STRING);
    assert_eq!(crosses.string[crosses.block(1.7)], D_STRING);

    let hz = midi_hz(B3);
    let mut report = String::new();
    for (name, session) in [("sul G", &stays), ("sul D", &crosses)] {
        let steady = session.audio(1.3, 1.8);
        let (found, clarity) = pitch(steady);
        let note = db(rms(steady));
        // The bow never turned or left the string on the way.
        let (from, to) = (session.block(AT - 0.1), session.block(AT + 0.4));
        let speeds = &session.bow_speed[from..to];
        let forces = &session.bow_force[from..to];
        let dip = session.dip(AT, AT + 0.3, note);
        report += &format!(
            "{name}: {:+.1} cents, clarity {clarity:.3}, {note:.1} dBFS, quietest 10 ms {dip:+.1} dB; ",
            cents(found, hz)
        );
        assert!(
            cents(found, hz).abs() < 10.0 && clarity > 0.9,
            "{name}: {found} Hz, clarity {clarity}"
        );
        assert!(speeds.iter().all(|&v| v > 0.0), "{name}: the bow turned");
        assert!(
            forces.iter().all(|&f| f > 0.0),
            "{name}: the bow left the string"
        );
        assert!(dip > -12.0, "{name}: a gap of {dip:.1} dB");
    }
    // The same note on two strings is two colors.
    let profile = |session: &Session| harmonic_levels(session.audio(1.3, 1.8), hz, 12);
    let apart = profile_distance(&profile(&stays), &profile(&crosses));
    println!("glide to B3 {report}profiles {apart:.1} dB apart");
    assert!(apart > 2.0, "sul G and sul D sound alike: {apart:.2} dB");
}

#[test]
fn a_glide_turns_the_bow_where_its_technique_begins_a_new_one() {
    let _alone = alone();
    const A3: f64 = 57.0;
    const AT: f64 = 0.8;
    let run = |then: Option<StringTechnique>| {
        let mut kernel = cello_kernel(&PLAIN);
        let mut events = vec![
            technique(0.0, 1, bowed(D_STRING, BowDirection::Down, 1)),
            note_on(0.0, 0, A3),
        ];
        if let Some(then) = then {
            events.push(technique(AT, 100, then));
            events.push(glide_to(AT, 0, A3));
        }
        Session::play(&mut kernel, 1.8, &events)
    };
    let held = run(None);
    // A new bow the other way, the other way inside the same bow, and the
    // same way inside the same bow.
    let new_bow = run(Some(bowed(D_STRING, BowDirection::Up, 2)));
    let turned = run(Some(bowed(D_STRING, BowDirection::Up, 1)));
    let kept = run(Some(bowed(D_STRING, BowDirection::Down, 1)));

    let hz = midi_hz(A3);
    let note = db(rms(held.audio(1.3, 1.8)));
    let dip_of = |session: &Session| {
        analyze_transition(&session.audio, SR, AT, hz, hz, &TransitionConfig::default())
            .amplitude_dip_db
    };
    let steady_dip = dip_of(&held);
    let mut misses = Vec::new();
    let mut report = String::new();
    for (name, session, reverses) in [
        ("held", &held, false),
        ("up, new bow", &new_bow, true),
        ("up", &turned, true),
        ("down", &kept, false),
    ] {
        let (before, after) = (
            session.bow_speed[session.block(AT - 0.05)],
            session.bow_speed[session.block(1.5)],
        );
        let dip = dip_of(session);
        let (found, clarity) = pitch(session.audio(1.3, 1.8));
        let level = db(rms(session.audio(1.3, 1.8)));
        report += &format!("{name}: bow {before:+.2} to {after:+.2} m/s, dip {dip:+.1} dB; ");
        for time in [AT - 0.05, AT, AT + 0.05, 1.5] {
            let block = session.block(time);
            let level = db(rms(session.audio(time - 0.01, time + 0.01)));
            println!(
                "{name} at {time:.3} s: speed {:+.4} m/s, contact {:.4}, force {:.3} N, level {level:.3} dBFS",
                session.bow_speed[block], session.contact[block], session.bow_force[block]
            );
        }
        println!("{name} settled: {found:.3} Hz, clarity {clarity:.4}, level {level:.3} dBFS");
        assert!(before > 0.0, "{name}: the note began on an up-bow");
        assert_eq!(
            after < 0.0,
            reverses,
            "{name}: bow {before:+.3} then {after:+.3} m/s"
        );
        assert!(
            session
                .bow_force
                .iter()
                .skip(session.block(0.1))
                .all(|&f| f > 0.0),
            "{name}: the bow left the string"
        );
        // Turned or not, it is the same note afterwards.
        assert!(
            cents(found, hz).abs() < 10.0 && clarity > 0.9,
            "{name}: {found} Hz, clarity {clarity}"
        );
        let difference = (level - note).abs();
        let limit = 2.0;
        if !difference.is_finite() || difference >= limit {
            misses.push(format!(
                "{name}: {level:.3} vs held {note:.3} dBFS, difference {difference:.3} dB, required < {limit} dB, margin {:+.3} dB",
                limit - difference
            ));
        }
        // The note dips where a bow stands still to turn, and only there.
        if reverses {
            assert!(
                dip < steady_dip - 1.0,
                "{name}: no turn to hear, {dip:.1} dB against {steady_dip:.1} held"
            );
            assert_ne!(
                bits(session.audio(AT, 1.8)),
                bits(held.audio(AT, 1.8)),
                "{name}"
            );
        } else {
            assert!(
                (dip - steady_dip).abs() < 0.5,
                "{name}: a turn nobody asked for, {dip:.1} dB against {steady_dip:.1} held"
            );
        }
    }
    println!("glide on a held A3 {report}");
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// Level of the partial at `hz` in `signal`, dBFS.
fn partial_db(signal: &[f32], hz: f64) -> f64 {
    harmonic_levels(signal, hz, 1)[0]
}

#[test]
fn a_bowed_note_and_a_left_hand_pluck_at_once_are_both_played() {
    let _alone = alone();
    const E3: f64 = 52.0;
    const A3: f64 = 57.0;
    let arco = bowed(D_STRING, BowDirection::Down, 1);
    let pluck = StringTechnique {
        stroke: Some(StringStroke::LeftHandPizzicato),
        string_constraint: StringConstraint::Required(A_STRING as u8),
        ..StringTechnique::default()
    };
    let (bowed_hz, plucked_hz) = (midi_hz(E3), midi_hz(A3));
    let alone_bowed = {
        let mut kernel = cello_kernel(&PLAIN);
        Session::play(
            &mut kernel,
            1.6,
            &[technique(0.0, 1, arco), note_on(0.0, 0, E3)],
        )
    };

    // Both notes at the same frame, in either order, and the pluck beside a
    // bow that is already sounding. The plucked note ends long before the
    // bowed one.
    let both = |events: &[(usize, GestureKind)]| {
        let mut kernel = cello_kernel(&PLAIN);
        Session::play(&mut kernel, 1.6, events)
    };
    let cases = [
        (
            "bowed first",
            0.0,
            both(&[
                technique(0.0, 2, pluck),
                technique(0.0, 1, arco),
                note_on(0.0, 0, E3),
                note_on(0.0, 1, A3),
                note_off(0.3, 1),
            ]),
        ),
        (
            "plucked first",
            0.0,
            both(&[
                technique(0.0, 1, arco),
                technique(0.0, 2, pluck),
                note_on(0.0, 1, A3),
                note_on(0.0, 0, E3),
                note_off(0.3, 1),
            ]),
        ),
        (
            "plucked beside a sounding bow",
            0.6,
            both(&[
                technique(0.0, 1, arco),
                note_on(0.0, 0, E3),
                technique(0.6, 2, pluck),
                note_on(0.6, 1, A3),
                note_off(0.9, 1),
            ]),
        ),
    ];
    for (name, at, session) in &cases {
        // The bow stays on its string from its attack to the end, and the
        // note it sustains is the one it would have played alone.
        let from = session.block(0.15);
        assert!(
            session.bow_force[from..].iter().all(|&f| f > 0.0),
            "{name}: the bow left the string"
        );
        assert!(
            session.string[from..].iter().all(|&s| s == D_STRING),
            "{name}: the bow left the D string"
        );
        // Its first three partials are clear of the plucked note's.
        let partials = |s: &Session| harmonic_levels(s.audio(1.1, 1.6), bowed_hz, 3);
        let (with, without) = (partials(session), partials(&alone_bowed));
        let level = db(with
            .iter()
            .map(|l| 10f64.powf(l / 10.0))
            .sum::<f64>()
            .sqrt());
        let sustain = db(without
            .iter()
            .map(|l| 10f64.powf(l / 10.0))
            .sum::<f64>()
            .sqrt());
        assert!(
            (level - sustain).abs() < 1.5,
            "{name}: bowed {level:.1} dBFS against {sustain:.1} alone"
        );
        for (k, (a, b)) in with.iter().zip(&without).enumerate() {
            assert!(
                (a - b).abs() < 3.0,
                "{name}: partial {} of the bowed note at {a:.1} dBFS against {b:.1} alone",
                k + 1
            );
        }

        // The plucked A speaks at once and dies away: its first two partials
        // stand far over what the bowed note alone has there, then fall.
        let early = |s: &Session, k: f64| partial_db(s.audio(at + 0.03, at + 0.23), k * plucked_hz);
        let late = |s: &Session, k: f64| partial_db(s.audio(at + 0.7, at + 0.9), k * plucked_hz);
        let over = (early(session, 1.0) - early(&alone_bowed, 1.0))
            .min(early(session, 2.0) - early(&alone_bowed, 2.0));
        let fall = early(session, 1.0) - late(session, 1.0);
        println!(
            "{name}: bowed E3 {level:.1} dBFS ({sustain:.1} alone); plucked A3 {:.1} dBFS, {over:.1} dB over the bow alone, {fall:.1} dB down after 0.7 s",
            early(session, 1.0),
        );
        assert!(
            over > 20.0,
            "{name}: no pluck to hear, {over:.1} dB over the bowed note alone"
        );
        assert!(
            early(session, 1.0) > sustain - 25.0,
            "{name}: a pluck at {:.1} dBFS",
            early(session, 1.0)
        );
        assert!(
            fall > 6.0,
            "{name}: the pluck does not die away, {fall:.1} dB"
        );
    }
    // The same two notes in either order are the same music.
    let (first, second) = (&cases[0].2, &cases[1].2);
    for (what, hz, from, to) in [
        ("bowed", bowed_hz, 1.1, 1.6),
        ("plucked", plucked_hz, 0.03, 0.23),
    ] {
        let apart = partial_db(first.audio(from, to), hz) - partial_db(second.audio(from, to), hz);
        assert!(
            apart.abs() < 1.5,
            "the {what} note is {apart:+.1} dB louder when the bowed one is sent first"
        );
    }
}

#[test]
fn a_string_lane_set_before_a_note_is_that_notes_vibrato() {
    let _alone = alone();
    const F3: f64 = 53.0;
    let hz = midi_hz(F3);
    // A lane of one string of the player, sent to its value at once on the
    // frame of the note, ahead of it.
    let run = |player: u16, string: usize, depth: f32| {
        let mut kernel = cello_kernel(&[]);
        let lane = GestureKind::StringLaneRamp {
            target: StringLaneTarget::String {
                player,
                string: string as u8,
            },
            param: ParamIdx(catalogue::VIBRATO_DEPTH as u16),
            value: depth,
            duration_frames: 0,
        };
        let events = [
            (0, lane),
            technique(0.0, 1, bowed(D_STRING, BowDirection::Down, 1)),
            note_on(0.0, 0, F3),
        ];
        let session = Session::play(&mut kernel, 2.4, &events);
        analyze_vibrato(session.audio(0.9, 2.4), SR, hz).extent_cents_pp
    };
    let (wide, none) = (run(0, D_STRING, 45.0), run(0, D_STRING, 0.0));
    // The same lane of another string, or of a player who is not there,
    // leaves the note the vibrato the catalogue gives it.
    let (other_string, other_player) = (run(0, G_STRING, 45.0), run(1, D_STRING, 45.0));
    let every_player = run(u16::MAX, D_STRING, 45.0);
    println!(
        "vibrato of F3 sul D, peak to peak: lane at 45 cents {wide:.1}, at 0 {none:.1}; lane of the G string {other_string:.1}, of a second player {other_player:.1}, of every player {every_player:.1}"
    );
    assert!(wide - none > 20.0, "{wide:.1} cents against {none:.1}");
    assert!(
        wide > 60.0 && none < 8.0,
        "{wide:.1} cents against {none:.1}"
    );
    for (name, extent) in [
        ("another string", other_string),
        ("another player", other_player),
    ] {
        assert!(
            wide - extent > 20.0 && extent - none > 20.0,
            "{name}: {extent:.1} cents"
        );
    }
    assert!(
        (every_player - wide).abs() < 1.0,
        "{every_player:.1} cents against {wide:.1}"
    );
}

/// The longest a host waits for 2,048 frames at 48 kHz, ms, and the most the
/// kernel may take for them in a release build with a tuning ramp under way.
const DEADLINE_MS: f64 = 1e3 * 2048.0 / 48_000.0;
const TUNING_RAMP_BUDGET_MS: f64 = 15.0;

#[test]
fn a_tuning_ramp_is_followed_inside_the_deadline() {
    let _alone = alone();
    const F3: f64 = 53.0;
    const BLOCK: usize = 2048;
    const RAMP_AT: usize = 24 * BLOCK;
    const RAMP_BLOCKS: usize = 16;
    let hz = midi_hz(F3);
    let ramp = GestureEvent {
        sample_offset: 0,
        kind: GestureKind::StringLaneRamp {
            target: StringLaneTarget::ToneExpression(DefId(1)),
            // The tuning lane of a voice, in semitones.
            param: ParamIdx(3),
            value: 1.0,
            duration_frames: (RAMP_BLOCKS * BLOCK) as u32,
        },
    };
    let start = [
        technique(0.0, 1, bowed(D_STRING, BowDirection::Down, 1)),
        note_on(0.0, 0, F3),
    ]
    .map(|(_, kind)| GestureEvent {
        sample_offset: 0,
        kind,
    });
    let silence = [0.0f32; BLOCK];
    let total = RAMP_AT + (RAMP_BLOCKS + 12) * BLOCK;
    let mut best = f64::INFINITY;
    let mut audio = Vec::new();
    for _ in 0..3 {
        let mut kernel = cello_kernel(&PLAIN);
        let (mut left, mut right) = (vec![0.0f32; total], vec![0.0f32; total]);
        let mut slowest: f64 = 0.0;
        let ops = heap_ops_during(|| {
            for (index, (l, r)) in left
                .chunks_mut(BLOCK)
                .zip(right.chunks_mut(BLOCK))
                .enumerate()
            {
                let at = index * BLOCK;
                let events: &[GestureEvent] = if at == 0 {
                    &start
                } else if at == RAMP_AT {
                    std::slice::from_ref(&ramp)
                } else {
                    &[]
                };
                let begun = Instant::now();
                render_block(&mut kernel, at, events, &silence, l, r);
                if (RAMP_AT..RAMP_AT + RAMP_BLOCKS * BLOCK).contains(&at) {
                    slowest = slowest.max(1e3 * begun.elapsed().as_secs_f64());
                }
            }
        });
        assert_eq!(ops, 0, "a kernel following a tuning ramp allocated");
        assert_eq!(kernel.section().diagnostics(), Diagnostics::default());
        best = best.min(slowest);
        audio = left;
    }
    // The pitch goes up a semitone at an even rate, and stays.
    let bent = |from: usize| {
        let (found, clarity) = pitch(&audio[from..from + 2 * BLOCK]);
        assert!(clarity > 0.9, "clarity {clarity} at frame {from}");
        cents(found, hz)
    };
    let before = bent(RAMP_AT - 3 * BLOCK);
    let halfway = bent(RAMP_AT + (RAMP_BLOCKS / 2 - 1) * BLOCK) - before;
    let after = bent(RAMP_AT + (RAMP_BLOCKS + 6) * BLOCK) - before;
    println!(
        "tuning ramp: slowest of its {RAMP_BLOCKS} blocks of {BLOCK} frames {best:.2} ms (deadline {DEADLINE_MS:.1} ms); pitch {halfway:+.1} cents halfway, {after:+.1} cents after"
    );
    assert!(
        (halfway - 50.0).abs() < 8.0,
        "{halfway:+.1} cents halfway up a semitone"
    );
    assert!(
        (after - 100.0).abs() < 4.0,
        "{after:+.1} cents after a semitone's ramp"
    );
    assert!(
        best < UNOPTIMIZED * TUNING_RAMP_BUDGET_MS,
        "{best:.2} ms for {BLOCK} frames"
    );
    assert!(best < DEADLINE_MS, "{best:.2} ms for {BLOCK} frames");
}

#[test]
fn a_moving_gain_does_not_depend_on_the_blocks_it_is_rendered_in() {
    let _alone = alone();
    let params = StringParamValues {
        family: 2,
        tier: 0,
        players: 2,
        ..StringParamValues::default()
    };
    let total = 6 * 1024;
    let run = |block: usize| {
        let mut unit = StringInstrumentUnit::new(params, SR);
        unit.dispatch(StringEvent::NoteOn {
            midi: 55.0,
            stroke: Stroke::Detache,
        });
        let (mut left, mut right) = (vec![0.0f32; total], vec![0.0f32; total]);
        // The gain is sent somewhere else three times, once before its
        // last move is over; a block ends early where it is.
        let moves = [(1000, -9.0), (1536, 3.0), (4099, -30.0)];
        let mut at = 0;
        while at < total {
            if let Some(&(_, gain_db)) = moves.iter().find(|&&(frame, _)| frame == at) {
                unit.set_params(StringParamValues { gain_db, ..params });
            }
            let next = moves
                .iter()
                .map(|&(frame, _)| frame)
                .find(|&frame| frame > at)
                .unwrap_or(total);
            let end = (at + block).min(next).min(total);
            unit.process(&mut left[at..end], &mut right[at..end]);
            at = end;
        }
        assert_eq!(unit.diagnostics(), Diagnostics::default());
        (left, right)
    };
    let whole = run(1024);
    for block in [1, 64, 512] {
        let parts = run(block);
        assert!(
            bits(&parts.0) == bits(&whole.0) && bits(&parts.1) == bits(&whole.1),
            "{block}-frame blocks differ"
        );
    }
    // The gain moved: 20 ms after it was sent to -9 dB the note is there.
    let unmoved = {
        let mut unit = StringInstrumentUnit::new(params, SR);
        unit.dispatch(StringEvent::NoteOn {
            midi: 55.0,
            stroke: Stroke::Detache,
        });
        let (mut left, mut right) = (vec![0.0f32; total], vec![0.0f32; total]);
        unit.process(&mut left, &mut right);
        left
    };
    let moved = db(rms(&whole.0[2560..4096])) - db(rms(&unmoved[2560..4096]));
    println!(
        "gain sent to 3 dB while on its way to -9 dB: {moved:+.2} dB, the same bits in blocks of 1, 64, 512 and 1024 frames"
    );
    assert!((moved - 3.0).abs() < 0.1, "{moved:+.2} dB");
}

#[test]
fn a_checkpoint_carries_the_rosin_into_a_fresh_player() {
    let _alone = alone();
    let config = PlayerConfig::new(StringFamily::Cello, QualityTier::Standard, SR);
    let mut first = PlayerInstrument::new(config);
    let stock = first.friction_params();
    let rosin = muz_kernels::string_instrument::FrictionParams {
        mu_static: 0.92 * stock.mu_static,
        mu_dynamic: 1.15 * stock.mu_dynamic,
        roughness: 0.5 * stock.roughness,
        ..stock
    };
    first.set_friction_params(rosin);
    first.bow_note(55.0, None);
    let (mut left, mut right) = (vec![0.0f32; 9600], vec![0.0f32; 9600]);
    first.process(&mut left, &mut right);
    let mut blob = vec![0u8; first.snapshot_byte_len()];
    let written = first.write_snapshot(SR, &mut blob).unwrap();

    // A player that never heard of this rosin takes the checkpoint up.
    let mut second = PlayerInstrument::new(config);
    assert_eq!(second.friction_params(), stock);
    second.read_snapshot(SR, &blob[..written]).unwrap();
    assert_eq!(second.friction_params(), rosin);
    let mut went_on = [vec![0.0f32; 9600], vec![0.0f32; 9600]];
    let mut restored = [vec![0.0f32; 9600], vec![0.0f32; 9600]];
    {
        let [l, r] = &mut went_on;
        first.process(l, r);
        let [l, r] = &mut restored;
        second.process(l, r);
    }
    assert!(bits(&went_on[0]) == bits(&restored[0]) && bits(&went_on[1]) == bits(&restored[1]));

    // With the stock rosin the same checkpoint would have gone on otherwise.
    let mut stock_player = PlayerInstrument::new(config);
    stock_player.read_snapshot(SR, &blob[..written]).unwrap();
    stock_player.set_friction_params(stock);
    let mut other = [vec![0.0f32; 9600], vec![0.0f32; 9600]];
    let [l, r] = &mut other;
    stock_player.process(l, r);
    assert_ne!(bits(&other[0]), bits(&restored[0]));
    println!(
        "rosin restored into a fresh player: {} frames bit for bit; the stock rosin from the same checkpoint differs by {:.1} dB",
        restored[0].len(),
        db(rms(&other[0]
            .iter()
            .zip(&restored[0])
            .map(|(a, b)| a - b)
            .collect::<Vec<f32>>()))
            - db(rms(&restored[0])),
    );
}
