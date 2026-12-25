//! A player holding the instrument.
//!
//! Four layers, each driving the one below and each open to the caller:
//!
//! 0. Raw mechanics in SI units: [`RawBowCommand`] and
//!    [`StringLeftHandCommand`].
//! 1. The bow's own dynamics: the stick and hair between the arm's force and
//!    the string, which settle, lag and bounce.
//! 2. [`MusicalIntent`] and note gestures: the player picks string, finger
//!    place, bow speed, force, contact point and attack from what the music
//!    asks.
//! 3. `reflex_assist`: off by default; the player's slow correction of bow
//!    force from what the string is felt to do.
//!
//! [`StringInstrumentBank`] seats up to sixteen such players side by side.

use muz_rt::{SnapshotBlob, SnapshotError, SnapshotReader, SnapshotWriter};
use muz_types::StringConstraint;
use rustfft::num_complex::Complex64;

use super::Diagnostics;
use super::bridge::CoupledBridge;
use super::calibration::{InstrumentCalibration, QualityTier, SeedStream, StringFamily, midi_hz};
use super::corpus::DirectionalCorpus;
use super::friction::{
    BowStickDynamics, BowStickParams, FrictionLawKind, FrictionParams, HairMode, ribbon_shares,
    roughness_seed,
};
use super::playability::PlayabilityMap;
use super::waveguide::{
    DECIMATED_CHANNELS, MAX_SITES, PhysicalString, PolyphaseDecimator, StringDrive,
};
use crate::state::State;

/// Most strings an instrument carries.
pub const MAX_STRINGS: usize = 5;

/// The friction law an instrument uses unless told otherwise: the one that
/// comes first, or level with the first, in the bake-off of
/// `M1_M2_string_instrument`.
pub const DEFAULT_FRICTION: FrictionLawKind = FrictionLawKind::ElastoPlastic;

/// One player's instrument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerConfig {
    pub family: StringFamily,
    pub tier: QualityTier,
    pub sample_rate: u32,
    /// Which instrument of the family; 0 is the nominal one.
    pub instrument_seed: u64,
    /// Whose hands: the player's own small irregularities.
    pub player_seed: u64,
    /// A fifth string below the contrabass's four.
    pub low_extension: bool,
    pub friction: FrictionLawKind,
}

impl PlayerConfig {
    pub fn new(family: StringFamily, tier: QualityTier, sample_rate: u32) -> Self {
        Self {
            family,
            tier,
            sample_rate,
            instrument_seed: 0,
            player_seed: 0,
            low_extension: false,
            friction: DEFAULT_FRICTION,
        }
    }
}

/// Layer 0: where the bow is and how the arm drives it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawBowCommand {
    /// Along the bow; positive is a down-bow.
    pub speed_m_s: f64,
    /// The arm's force toward the string; negative lifts the bow.
    pub force_n: f64,
    /// Distance from the bridge over the open string's length.
    pub beta: f64,
    /// 0 with the hair flat on the string, 1 on its edge.
    pub tilt: f64,
    /// Where along the hair the string is: 0 at the frog, 1 at the tip.
    pub bow_point: f64,
    /// Which string the bow leans on, counted from the lowest; halfway
    /// between two it plays both.
    pub string_angle: f64,
    pub hair_mode: HairMode,
    /// 0 lets the stick bounce, 1 holds it.
    pub grip: f64,
}

impl Default for RawBowCommand {
    fn default() -> Self {
        Self {
            speed_m_s: 0.0,
            force_n: LIFT_FORCE,
            beta: 0.1,
            tilt: 0.0,
            bow_point: 0.3,
            string_angle: 0.0,
            hair_mode: HairMode::Hair,
            grip: 1.0,
        }
    }
}

/// A pluck: the finger pulls the string aside and lets it go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PluckCommand {
    /// Distance from the bridge over the open string's length.
    pub position: f64,
    /// Largest pull along and across the bowing plane, N; across and
    /// positive is away from the fingerboard.
    pub force_n: [f64; 2],
    /// Lets the string strike the fingerboard on its way back.
    pub snap: bool,
}

/// Layer 0: the left hand on one string.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringLeftHandCommand {
    /// Sounding length over the open length; ignored while
    /// `finger_pressure` is 0.
    pub stop_ratio: f64,
    /// 0 no finger, 1 a firm stop; between, a finger that damps.
    pub finger_pressure: f64,
    /// Where a second finger only touches the string, as a length ratio;
    /// 0 for none.
    pub touch_ratio: f64,
    pub pluck: Option<PluckCommand>,
}

impl Default for StringLeftHandCommand {
    fn default() -> Self {
        Self {
            stop_ratio: 1.0,
            finger_pressure: 0.0,
            touch_ratio: 0.0,
            pluck: None,
        }
    }
}

/// How a bowed note is begun and carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Technique {
    /// From the string, no accent.
    #[default]
    Legato,
    /// From the string with a small swell at the start of each stroke.
    Detache,
    /// Bitten: pressed, released fast, then relaxed.
    Marcato,
    /// Thrown from the air and left to bounce off.
    Spiccato,
    /// Thrown with the wood of the stick.
    ColLegno,
}

impl Technique {
    fn index(self) -> u32 {
        match self {
            Self::Legato => 0,
            Self::Detache => 1,
            Self::Marcato => 2,
            Self::Spiccato => 3,
            Self::ColLegno => 4,
        }
    }
}

/// Layer 2: what the music asks of the bow arm and the left hand.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MusicalIntent {
    /// 0 pianissimo to 1 fortissimo.
    pub dynamic: f32,
    /// 0 airy (a light bow, a little toward the fingerboard) to 1 pressed
    /// (a heavy bow, a little toward the bridge).
    pub color: f32,
    /// 0 over the fingerboard, 0.5 ordinary, 1 at the bridge.
    pub contact: f32,
    pub technique: Technique,
    /// Peak deviation, cents.
    pub vibrato_depth: f32,
    /// Hz.
    pub vibrato_rate: f32,
}

impl Default for MusicalIntent {
    fn default() -> Self {
        Self {
            dynamic: 0.6,
            color: 0.5,
            contact: 0.5,
            technique: Technique::Legato,
            vibrato_depth: 0.0,
            vibrato_rate: 5.6,
        }
    }
}

/// What the player feels and does, for meters and for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Telemetry {
    /// Force of the hair on the strings, N.
    pub bow_normal_force_n: f64,
    pub bow_speed_m_s: f64,
    /// Distance of the bow from the bridge as a fraction of open string length.
    pub contact_fraction: f64,
    /// Height of the hair over the string, m; negative while it presses.
    pub bow_height_m: f64,
    /// Force on the bridge feet along and across the bowing plane, N.
    pub bridge_force_n: [f64; 2],
    /// Share of the time the bowed string spends sliding under the hair.
    pub slip_duty: f64,
    /// Layer 3's present correction: bow force is scaled by its exponential.
    pub reflex_correction: f64,
    /// String the bow is on.
    pub string: usize,
}

const LIFT_FORCE: f64 = -0.4;
const IDLE: u32 = 0;
const STROKE: u32 = 1;
const LIFTING: u32 = 2;
const THROWN: u32 = 3;

// One fingering, resolved before it is sent to the hands and the bow.
state! {
    pub(crate) struct ResolvedPose {
        string: u32,
        hz: f64,
        ratio: f64,
        touch: f64, // calibrated fraction of the resolved sounding length
        node_share: f64, // geometric node, before propagation phase correction
        node_mute_grams: f64,
        mode_share: f64, // played half-wavelength over the physical sounding length
    }
}
opaque_debug!(ResolvedPose);

impl ResolvedPose {
    pub(crate) fn string(self) -> usize {
        self.string as usize
    }
}

state! {
    pub(crate) struct Hand {
        stop_ratio: f64,
        stop_from: f64,
        glide_left: u32,
        glide_len: u32,
        tune_from: f64,
        tune_ratio: f64,
        tune_left: u32,
        tune_len: u32,
        pressure: f64,
        pressure_target: f64,
        touch_ratio: f64,
        vibrato: u32,
        node_share: f64,
        node_goal: f64,
        node_mute_grams: f64,
        node_now: f64,
        node_step: f64,
        pitch_hz: f64,
        mode_share: f64,
        round_trip_loss: f64,
        vibrato_cents: f64,
        vibrato_rate: f64,
        vibrato_age: u64,
        vibrato_phase: f64,
        pluck_phase: u32,
        pluck_at: u32,
        pluck_ratio: f64,
        pluck_peak: [f64; 2],
        snap_left: u32,
        tap_left: u32,
        tap_len: u32,
        tap_peak: f64,
        // Whose the string is: `OWN_BOW` the bow's, any other count the
        // frames a pluck still has it for, 0 nobody's.
        own: u32,
        // The lever the string meets the bridge through.
        coupling: f64,
    }
}

state! {
    pub(crate) struct Performer {
        // Layer 0, as last commanded by the caller or by layer 2.
        speed: f64,
        force: f64,
        beta: f64,
        tilt: f64,
        bow_point: f64,
        string_angle: f64,
        wood: u32,
        grip: f64,
        manual: u32,
        // Layer 1.
        stick: [f64; 4],
        normal: f64,
        // Layer 2.
        dynamic: f64,
        color: f64,
        contact: f64,
        technique: u32,
        vibrato_cents: f64,
        vibrato_rate: f64,
        humanize: f64,
        roughness: f64,
        stroke: u32,
        note_string: u32,
        other_string: u32,
        primary_share: f64,
        note_hz: f64,
        note_ratio: f64,
        direction: f64,
        age: u64,
        arrived: u32,
        turning: u32,
        turn_accel: f64,
        attack_accel: f64,
        catch_speed: f64,
        angle_goal: f64,
        touched: u32,
        impedance: f64,
        loss: f64,
        rng: u64,
        // Independent RNG stream for slow intonation & vibrato-depth drift.
        drift_rng: u64,
        per_stroke: [f64; 4],
        drift: [f64; 5],
        // Per-seat open-string peg micro-detune, cents.
        open_detune_cents: f64,
        // Per-seat slow intonation drift scale on stopped notes, cents.
        intonation_drift_cents: f64,
        // Layer 3.
        reflex_assist: f64,
        reflex: f64,
        slip_duty: f64,
        mute_grams: f64,
        mute_target: f64,
        ticks: u64,
        // 1 while nothing vibrates and nothing sets it going: every string
        // and the body hold exact zeros, and only the player is followed.
        asleep: u32,
        bridge_force: [f64; 2],
        // Stochastic 4.0-12.5 kHz horsehair-on-rosin broadband air radiation state.
        air_rng: u64,
        air_hp_in: [f64; 2],
        air_hp_out: [f64; 2],
        air_lp_out: [f64; 2],
        air_env: f64,
        air_bite: f64,
        air_prev_speed: f64,
        air_prev_normal: f64,
    }
}

opaque_debug!(Hand, Performer);

impl Hand {
    /// The note glide and the tuning lane are independent finger motions.
    fn ratio_now(&self) -> f64 {
        let ratio = if self.glide_left == 0 {
            self.stop_ratio
        } else {
            let t = 1.0 - f64::from(self.glide_left) / f64::from(self.glide_len);
            let ease = 0.5 - 0.5 * (std::f64::consts::PI * t).cos();
            self.stop_from + (self.stop_ratio - self.stop_from) * ease
        };
        ratio * self.tuning_now()
    }

    fn tuning_now(&self) -> f64 {
        if self.tune_left == 0 {
            return self.tune_ratio;
        }
        self.tune_ratio
            * (self.tune_from / self.tune_ratio)
                .powf(f64::from(self.tune_left) / f64::from(self.tune_len))
    }

    fn reset_tuning(&mut self) {
        self.tune_ratio = 1.0;
        self.tune_left = 0;
    }

    fn target_ratio(&self) -> f64 {
        self.stop_ratio * self.tune_ratio
    }

    fn take_node(&mut self, pose: ResolvedPose, carry: bool) {
        if !carry || self.node_share != pose.node_share {
            self.node_now = pose.touch;
        }
        self.node_share = pose.node_share;
        self.node_goal = pose.touch;
        self.node_mute_grams = pose.node_mute_grams;
        self.mode_share = pose.mode_share;
        self.node_step = 0.0;
    }
}

/// How a family is bowed across the dynamic range.
#[derive(Clone, Copy, Debug)]
struct Bowing {
    speed: (f64, f64),
    beta: (f64, f64),
    beta_tasto: f64,
    beta_ponticello: f64,
    /// Share of the sustained bow force a bow at rest on the string bears
    /// before a legato, a detache and a marcato stroke.
    start_share: (f64, f64, f64),
    /// Pull of a soft and of a loud pluck, m.
    pull_m: (f64, f64),
    fingerboard_gap_m: f64,
    /// Where in the force wedge the ordinary colour sits at the softest,
    /// medium (`0.6`) and loudest dynamic.
    depth: (f64, f64, f64),
    /// On heavy low-frequency strings, bow-turn acceleration takes many
    /// periods; capping force during `TURN_LEAVING` to `scale * max_force`
    /// at `speed.max(floor * speed_goal)` prevents raucous choking without
    /// slowing lighter instruments' turns.
    turn_leave_cap: Option<(f64, f64)>,
}

impl Bowing {
    fn start(&self, technique: u32) -> f64 {
        match technique {
            2 => self.start_share.2,
            1 => self.start_share.1,
            _ => self.start_share.0,
        }
    }

    fn of(family: StringFamily) -> Self {
        match family {
            StringFamily::Violin => Self {
                speed: (0.065, 0.46),
                beta: (0.142, 0.080),
                beta_tasto: 0.2,
                beta_ponticello: 0.045,
                start_share: (0.45, 0.7, 0.95),
                pull_m: (0.0005, 0.003),
                fingerboard_gap_m: 0.0035,
                depth: (0.10, 0.62, 0.80),
                turn_leave_cap: None,
            },
            StringFamily::Viola => Self {
                speed: (0.065, 0.46),
                beta: (0.155, 0.078),
                beta_tasto: 0.2,
                beta_ponticello: 0.045,
                start_share: (0.45, 0.7, 0.95),
                pull_m: (0.0005, 0.003),
                fingerboard_gap_m: 0.0035,
                depth: (0.10, 0.62, 0.84),
                turn_leave_cap: None,
            },
            StringFamily::Cello => Self {
                speed: (0.065, 0.46),
                beta: (0.145, 0.076),
                beta_tasto: 0.19,
                beta_ponticello: 0.04,
                start_share: (0.45, 0.7, 0.95),
                pull_m: (0.0011, 0.0065),
                fingerboard_gap_m: 0.006,
                depth: (0.10, 0.62, 0.80),
                turn_leave_cap: None,
            },
            StringFamily::Contrabass => Self {
                speed: (0.068, 0.41),
                beta: (0.130, 0.076),
                beta_tasto: 0.19,
                beta_ponticello: 0.045,
                start_share: (0.42, 0.7, 0.90),
                pull_m: (0.0020, 0.0110),
                fingerboard_gap_m: 0.008,
                depth: (0.04, 0.62, 0.78),
                turn_leave_cap: Some((0.85, 0.48)),
            },
        }
    }
}

/// Partials a bowed string's pitch is taken over, and how fast their say
/// falls with their number.
const PITCH_PARTIALS: usize = 10;
const PITCH_WEIGHT_POWER: i32 = 1;

/// How far a round trip of string `s`, `cells` long, is from a whole number
/// of periods at the pitch `theta` (radians per sample at the string's
/// rate), in radians of the first partial. A bowed string locks its
/// partials to one period, and each has its own round trip: the bridge
/// pulls the low ones about and stiffness hurries the high ones. The pitch
/// that comes out is the one they agree on, each with a say that falls
/// with its number.
fn bowed_phase(
    string: &PhysicalString,
    bridge: &CoupledBridge,
    s: usize,
    cells: f64,
    stopped: bool,
    theta: f64,
) -> f64 {
    let alpha = (cells / string.nut_cells()).min(1.0);
    let pressure = if stopped { 1.0 } else { 0.0 };
    let (mut sum, mut total) = (0.0, 0.0);
    for k in 1..=PITCH_PARTIALS {
        let at = k as f64 * theta;
        if at > 2.5 {
            break;
        }
        let weight = (k as f64).powi(-PITCH_WEIGHT_POWER);
        let gain = string.loop_gain(cells, pressure, at, bridge.reflection(s, alpha, at));
        sum += weight * gain.arg() / k as f64;
        total += weight;
    }
    sum / total
}

/// A player and an instrument.
#[derive(Clone, Debug)]
pub struct PlayerInstrument {
    config: PlayerConfig,
    calibration: InstrumentCalibration,
    oversampling: usize,
    loop_rate: f64,
    bowing: Bowing,
    stick_params: BowStickParams,
    rosin: FrictionParams,
    strings: Vec<PhysicalString>,
    bridge: CoupledBridge,
    decimator: PolyphaseDecimator,
    corpus: DirectionalCorpus,
    performer: Performer,
    hands: [Hand; MAX_STRINGS],
    drives: [StringDrive; MAX_STRINGS],
    diagnostics: Diagnostics,
    /// Seeded per-player vibrato rate offset (±4% for non-zero player seeds).
    vibrato_rate_bias: f64,
    /// Seeded per-player vibrato onset delay multiplier (0.6..1.5 for non-zero seeds).
    vibrato_delay_scale: f64,
    /// Nominal calibrated open-string nut positions (cells), before peg micro-detune.
    base_nut_cells: [f64; MAX_STRINGS],
    /// Output samples between two looks of the player at arm and hand.
    interval: usize,
    /// Where the last look left each string heading, and how fast.
    targets: [StringDrive; MAX_STRINGS],
    rates: [StringDrive; MAX_STRINGS],
    /// What a string's drive is doing until the next look: [`RESTING`],
    /// [`HELD`] or [`GLIDING`].
    pace: [u8; MAX_STRINGS],
    // Scratch of one span.
    arriving: [[f64; 2]; MAX_STRINGS],
    leaving: [[f64; 2]; MAX_STRINGS],
    frames: [[f64; DECIMATED_CHANNELS]; SPAN],
}

payload!(
    StringDrive,
    stop_cells,
    finger_pressure,
    touch_cells,
    dispersion,
    bow_cells,
    bow_velocity,
    site_force,
    pluck_cells,
    pluck_force,
    pluck_damping,
    fingerboard_gap_m
);

const SNAPSHOT_MAGIC: u32 = 0x5354_5249;
/// Ticks between looks over the strings for a non-finite state that has not
/// reached the output yet.
const NON_FINITE_CHECK_TICKS: u64 = 64;
// Output samples between phase corrections of a moving harmonic touch.
// A held node is solved at the event, not in the audio loop.
const HARMONIC_GRID: u64 = 64;
/// Ticks between looks at whether the instrument has fallen silent.
const REST_CHECK_TICKS: u64 = 4096;
/// Most output samples rendered in one go.
const SPAN: usize = 64;
// What a string's drive does between two looks of the player.
/// Nothing touches the string and nothing is on its way to it.
const RESTING: u8 = 0;
/// The drive stays as it is.
const HELD: u8 = 1;
/// The drive moves toward its target.
const GLIDING: u8 = 2;

fn pace(drive: &StringDrive, rate: &StringDrive) -> u8 {
    if *rate != StringDrive::default() {
        GLIDING
    } else if drive.touches_nothing() {
        RESTING
    } else {
        HELD
    }
}
/// Energy in strings and bridge under which an instrument left alone is put
/// to rest, J. Far below hearing, because bowed strings are chaotic: raising
/// it lets players sleep earlier, but what is then missing under a later note
/// can turn that note into another take, louder or softer by some dB.
const REST_ENERGY: f64 = 1e-60;

impl PlayerInstrument {
    pub fn new(config: PlayerConfig) -> Self {
        let calibration = InstrumentCalibration::build(
            config.family,
            config.tier,
            config.instrument_seed,
            config.low_extension,
        );
        let oversampling = config.tier.oversampling();
        let loop_rate = f64::from(config.sample_rate) * oversampling as f64;
        let stick_params = match config.family {
            StringFamily::Violin => BowStickParams::violin(),
            StringFamily::Viola => BowStickParams::viola(),
            StringFamily::Cello => BowStickParams::cello(),
            StringFamily::Contrabass => BowStickParams::contrabass(),
        };
        let mut bridge = CoupledBridge::new(
            &calibration.in_loop,
            &calibration.strings,
            &calibration.notch_angles,
            loop_rate,
        );
        bridge.set_listening(calibration.notch_coupling);
        let mut base_nut_cells = [0.0; MAX_STRINGS];
        let strings: Vec<PhysicalString> = calibration
            .strings
            .iter()
            .enumerate()
            .map(|(i, spec)| {
                let mut string = PhysicalString::new(
                    spec,
                    config.tier,
                    loop_rate,
                    stick_params.hair_width_m,
                    roughness_seed(config.player_seed, i),
                );
                // The pegs: move the nut until the open string, bowed,
                // sounds where the table says.
                let theta = std::f64::consts::TAU * spec.f0_hz / loop_rate;
                let mut cells = string.nut_cells();
                for _ in 0..16 {
                    string.set_nut_cells(cells);
                    let error = bowed_phase(&string, &bridge, i, cells, false, theta);
                    cells += error / (2.0 * theta);
                }
                string.set_nut_cells(cells);
                base_nut_cells[i] = cells;
                string
            })
            .collect();
        let (vibrato_rate_bias, vibrato_delay_scale) = if config.player_seed != 0 {
            let mut s = SeedStream::new(config.player_seed, 5);
            let _ = s.unit();
            let rate_bias = 0.04 * s.bipolar();
            let delay_scale = 0.6 + 0.9 * s.unit();
            (rate_bias, delay_scale)
        } else {
            (0.0, 1.0)
        };
        let mut player = Self {
            config,
            oversampling,
            loop_rate,
            bowing: Bowing::of(config.family),
            stick_params,
            rosin: FrictionParams::rosin(calibration.mu_static, calibration.mu_dynamic),
            strings,
            bridge,
            decimator: PolyphaseDecimator::new(oversampling),
            corpus: DirectionalCorpus::new(&calibration, f64::from(config.sample_rate)),
            calibration,
            performer: Performer::default(),
            hands: [Hand::default(); MAX_STRINGS],
            drives: [StringDrive::default(); MAX_STRINGS],
            diagnostics: Diagnostics::default(),
            vibrato_rate_bias,
            vibrato_delay_scale,
            base_nut_cells,
            interval: config.tier.control_interval(),
            targets: [StringDrive::default(); MAX_STRINGS],
            rates: [StringDrive::default(); MAX_STRINGS],
            pace: [HELD; MAX_STRINGS],
            arriving: [[0.0; 2]; MAX_STRINGS],
            leaving: [[0.0; 2]; MAX_STRINGS],
            frames: [[0.0; DECIMATED_CHANNELS]; SPAN],
        };
        player.reset();
        player
    }

    pub fn config(&self) -> &PlayerConfig {
        &self.config
    }

    pub fn calibration(&self) -> &InstrumentCalibration {
        &self.calibration
    }

    pub fn string_count(&self) -> usize {
        self.strings.len()
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.diagnostics
    }

    /// Everything still, the bow in the air, no finger down, no mute, the
    /// intent at its default.
    pub fn reset(&mut self) {
        for string in &mut self.strings {
            string.reset();
        }
        self.bridge.clear();
        self.bridge.set_mute(0.0);
        self.decimator.clear();
        self.corpus.clear();
        self.diagnostics = Diagnostics::default();
        let raw = RawBowCommand::default();
        let intent = MusicalIntent::default();
        let stick = BowStickDynamics::resting(&self.stick_params, raw.bow_point, raw.force_n);
        let vibrato_phase = if self.config.player_seed != 0 {
            SeedStream::new(self.config.player_seed, 5).unit() * std::f64::consts::TAU
        } else {
            0.0
        };
        self.performer = Performer {
            speed: raw.speed_m_s,
            force: raw.force_n,
            beta: raw.beta,
            tilt: raw.tilt,
            bow_point: raw.bow_point,
            string_angle: raw.string_angle,
            grip: raw.grip,
            other_string: u32::MAX,
            primary_share: 1.0,
            stick: [
                stick.position,
                stick.velocity,
                stick.flex,
                stick.flex_velocity,
            ],
            dynamic: f64::from(intent.dynamic),
            color: f64::from(intent.color),
            contact: f64::from(intent.contact),
            technique: intent.technique.index(),
            vibrato_rate: f64::from(intent.vibrato_rate),
            humanize: 1.0,
            roughness: 1.0,
            direction: -1.0,
            rng: SeedStream::new(self.config.player_seed, 1).0,
            drift_rng: SeedStream::new(self.config.player_seed, 2).0,
            air_rng: SeedStream::new(self.config.player_seed, 9).0,
            per_stroke: [1.0; 4],
            open_detune_cents: 0.0,
            intonation_drift_cents: if self.config.player_seed != 0 {
                1.5
            } else {
                0.0
            },
            asleep: 1,
            ..Performer::default()
        };
        self.apply_open_detune();
        self.hands = [Hand {
            stop_ratio: 1.0,
            stop_from: 1.0,
            tune_ratio: 1.0,
            mode_share: 1.0,
            coupling: self.calibration.notch_coupling,
            vibrato_phase,
            ..Hand::default()
        }; MAX_STRINGS];
        for (i, string) in self.strings.iter().enumerate() {
            self.bridge.set_coupling(i, self.calibration.notch_coupling);
            self.drives[i] = StringDrive {
                stop_cells: string.nut_cells(),
                dispersion: string.dispersion_for(1.0),
                bow_cells: raw.beta * string.nut_cells(),
                pluck_cells: 0.2 * string.nut_cells(),
                ..StringDrive::default()
            };
        }
        self.targets = self.drives;
        self.rates = [StringDrive::default(); MAX_STRINGS];
        self.pace = [HELD; MAX_STRINGS];
    }

    // ---- Layer 0 -------------------------------------------------------

    /// Takes the bow out of layer 2's hands (`Some`) or gives it back
    /// (`None`). The bow moves under the command through its own dynamics.
    pub fn set_raw_bow(&mut self, command: Option<RawBowCommand>) {
        let p = &mut self.performer;
        match command {
            Some(raw) => {
                p.manual = 1;
                p.other_string = u32::MAX;
                p.stroke = IDLE;
                p.speed = raw.speed_m_s;
                p.force = raw.force_n;
                p.beta = raw.beta;
                p.tilt = raw.tilt;
                p.bow_point = raw.bow_point;
                p.string_angle = raw.string_angle;
                p.wood = u32::from(raw.hair_mode == HairMode::ColLegno);
                p.grip = raw.grip;
            }
            None => p.manual = 0,
        }
    }

    /// [`Self::set_raw_bow`], with the bow already resting on the string
    /// under the commanded force instead of coming down on it.
    pub fn rest_raw_bow(&mut self, command: RawBowCommand) {
        self.set_raw_bow(Some(command));
        self.place_stick(command.force_n);
    }

    pub fn set_left_hand(&mut self, string: usize, command: StringLeftHandCommand) {
        let snap = self.snap_ticks() + self.pull_ticks();
        let Some(hand) = self.hands.get_mut(string) else {
            return;
        };
        hand.stop_ratio = command.stop_ratio;
        hand.stop_from = command.stop_ratio;
        hand.glide_left = 0;
        hand.reset_tuning();
        hand.pressure = command.finger_pressure;
        hand.pressure_target = command.finger_pressure;
        hand.touch_ratio = command.touch_ratio;
        hand.node_share = 0.0;
        hand.mode_share = 1.0;
        hand.vibrato = 0;
        if let Some(pluck) = command.pluck {
            hand.pluck_phase = 1;
            hand.pluck_at = 0;
            hand.pluck_ratio = pluck.position;
            hand.pluck_peak = pluck.force_n;
            hand.snap_left = if pluck.snap { snap } else { 0 };
        }
    }

    /// The constants of the friction between hair and string.
    pub fn friction_params(&self) -> FrictionParams {
        self.rosin
    }

    /// Replaces the constants of the friction between hair and string: a
    /// different rosin.
    pub fn set_friction_params(&mut self, params: FrictionParams) {
        self.rosin = params;
    }

    /// Clips a mute of `grams` on the bridge; zero takes it off.
    pub fn set_mute_grams(&mut self, grams: f64) {
        let target = grams.max(0.0);
        self.performer.mute_target = target;
        if self.performer.ticks == 0 && self.stored_energy() < REST_ENERGY {
            self.performer.mute_grams = target;
            self.bridge.set_mute(1e-3 * target);
        }
    }

    // ---- Layer 2 -------------------------------------------------------

    pub fn set_intent(&mut self, intent: MusicalIntent) {
        let p = &mut self.performer;
        p.dynamic = f64::from(intent.dynamic).clamp(0.0, 1.0);
        p.color = f64::from(intent.color).clamp(0.0, 1.0);
        p.contact = f64::from(intent.contact).clamp(0.0, 1.0);
        p.technique = intent.technique.index();
        p.vibrato_cents = f64::from(intent.vibrato_depth).max(0.0);
        p.vibrato_rate = f64::from(intent.vibrato_rate).max(0.0);
        if p.other_string == u32::MAX {
            let hand = &mut self.hands[p.note_string as usize];
            hand.vibrato_cents = p.vibrato_cents;
            hand.vibrato_rate = p.vibrato_rate;
        }
    }

    /// Scales the player's own irregularities: 1 is a person, 0 a machine.
    pub fn set_humanize(&mut self, amount: f64) {
        self.performer.humanize = amount.max(0.0);
    }

    /// Scales the roughness of the rosin: 1 is the calibrated hair, 0 a
    /// perfectly even one that makes no bow noise.
    pub fn set_roughness(&mut self, amount: f64) {
        self.performer.roughness = amount.max(0.0);
    }

    /// Layer 3: how much the player corrects bow force by feel, 0 to 1.
    pub fn set_reflex_assist(&mut self, assist: f32) {
        self.performer.reflex_assist = f64::from(assist).clamp(0.0, 1.0);
    }

    /// Applies a subtle open-string peg micro-detune in cents for section
    /// decorrelation (non-zero `player_seed` seats).
    pub(crate) fn set_open_detune_cents(&mut self, cents: f64) {
        let cents = if self.config.player_seed != 0 {
            cents.clamp(-15.0, 15.0)
        } else {
            0.0
        };
        if (self.performer.open_detune_cents - cents).abs() > 1e-12 {
            self.performer.open_detune_cents = cents;
            self.apply_open_detune();
        }
    }

    fn apply_open_detune(&mut self) {
        let scale = 2f64.powf(-self.performer.open_detune_cents / 1200.0);
        for (i, string) in self.strings.iter_mut().enumerate() {
            string.set_nut_cells(self.base_nut_cells[i] * scale);
        }
    }

    /// Scales the slow per-seat intonation wander on stopped notes, cents.
    pub(crate) fn set_intonation_drift_cents(&mut self, cents: f64) {
        self.performer.intonation_drift_cents = if self.config.player_seed != 0 {
            cents.clamp(0.0, 8.0)
        } else {
            0.0
        };
    }

    /// Whether any string is currently ringing from a pluck.
    pub(crate) fn has_ringing_pluck(&self) -> bool {
        self.hands
            .iter()
            .any(|h| h.pluck_phase != 0 || (h.own > 0 && h.own != OWN_BOW))
    }

    /// Begins a bowed note with a new stroke. `string` picks the string,
    /// counted from the lowest; `None` leaves it to the player.
    pub fn bow_note(&mut self, midi: f64, string: Option<usize>) {
        if let Some(pose) = self.plain_pose(midi, string, self.performer.vibrato_cents > 0.0, None)
        {
            self.bow_pose(pose);
        }
    }

    pub(crate) fn bow_pose(&mut self, pose: ResolvedPose) {
        self.performer.manual = 0;
        self.performer.other_string = u32::MAX;
        self.performer.primary_share = 1.0;
        let s = pose.string();
        let ratio = pose.ratio;
        let ringing = self.strings[s].stored_energy() > 1e-12;
        let ramp = (SLUR_S * f64::from(self.config.sample_rate)) as u32;
        let hand = &mut self.hands[s];
        let current = hand.ratio_now();
        hand.reset_tuning();
        if !ringing {
            hand.glide_left = 0;
            hand.stop_ratio = ratio;
            hand.stop_from = ratio;
            let p_val = if ratio < 1.0 { 1.0 } else { 0.0 };
            hand.pressure = p_val;
            hand.pressure_target = p_val;
            hand.coupling = 1.0;
            self.bridge.set_coupling(s, 1.0);
        } else if ratio >= 1.0 {
            hand.glide_left = 0;
            hand.stop_ratio = if hand.pressure > 0.0 { current } else { 1.0 };
            hand.pressure_target = 0.0;
        } else if hand.pressure > 0.0 && (current - ratio).abs() > 1e-6 {
            hand.stop_from = current;
            hand.stop_ratio = ratio;
            hand.glide_left = ramp;
            hand.glide_len = ramp;
            hand.pressure_target = 1.0;
        } else {
            hand.glide_left = 0;
            hand.stop_ratio = ratio;
            hand.stop_from = ratio;
            hand.pressure_target = 1.0;
        }
        hand.vibrato = u32::from(ratio < 1.0);
        hand.touch_ratio = 0.0;
        hand.take_node(pose, false);
        hand.pitch_hz = pose.hz;
        hand.vibrato_cents = self.performer.vibrato_cents;
        hand.vibrato_rate = self.performer.vibrato_rate;
        hand.vibrato_age = 0;
        self.aim(pose);
        self.new_stroke_factors();
        self.set_attack();
        let thrown = self.performer.technique >= Technique::Spiccato.index();
        let (speed, beta) = self.bow_goal();
        let force = self.force_goal(speed, beta);
        let playability = self.playability();
        let start_share = self.effective_start_share();
        let on_string = self.performer.normal > 0.0
            && (self.performer.stroke == STROKE || self.performer.stroke == LIFTING);
        let any_ringing = self.stored_energy() > 1e-10;
        let thrown_hair = if thrown && self.performer.technique != Technique::ColLegno.index() {
            let speed_boost = 1.10 + 0.10 * self.performer.dynamic;
            let throw_speed = speed * speed_boost;
            let f_max = playability.max_force(beta, throw_speed);
            let f_goal_boost = self.force_goal(throw_speed, beta);
            let f_peak_goal =
                ((0.68 + 0.14 * self.performer.dynamic) * f_max).min(1.15 * f_goal_boost);
            let f_arm = (0.18 * f_peak_goal).min(0.25 * f_max);
            let (k_series, m_eff) = self.stick_params.series_and_mass(0.45);
            let v_drop = ((f_peak_goal - f_arm).max(0.0) / (k_series * m_eff).sqrt()).max(0.03);
            let h_drop = (0.004 * v_drop).clamp(0.0004, 0.0025);
            Some((throw_speed, f_arm, h_drop, v_drop))
        } else {
            None
        };
        let bow_pt_rand = if !thrown
            && !on_string
            && self.performer.humanize > 0.0
            && self.config.player_seed != 0
        {
            Some(self.random())
        } else {
            None
        };
        let p = &mut self.performer;
        p.age = 0;
        p.arrived = 0;
        p.angle_goal = s as f64;
        p.wood = u32::from(p.technique == Technique::ColLegno.index());
        if thrown {
            p.direction = -p.direction;
            p.stroke = THROWN;
            p.touched = 0;
            p.turning = 0;
            p.string_angle = s as f64;
            p.beta = beta * ratio * pose.mode_share;
            p.bow_point = 0.45;
            if let Some((throw_speed, f_arm, h_drop, v_drop)) = thrown_hair {
                p.speed = p.direction * throw_speed;
                p.force = f_arm;
                p.grip = 0.05;
                p.stick = [-h_drop, v_drop, 0.0, 0.0];
            } else {
                p.speed = p.direction * speed;
                p.force = (0.25 * force).min(0.85 * playability.max_force(beta, speed));
                p.grip = 0.05;
                // Wood col legno battuto dropped crisply from above the string.
                p.stick = [-0.003, 0.25 + 0.35 * p.dynamic, 0.0, 0.0];
            }
        } else if on_string {
            // The bow is already sounding a note (or still touching during lift): turn it.
            p.turning = TURN_STOPPING;
            p.turn_accel = p.speed.abs().max(0.02) / turn_time(p.note_hz, p.dynamic);
            p.stroke = STROKE;
            p.grip = 1.0;
        } else {
            p.direction = -p.direction;
            p.turning = 0;
            p.stroke = STROKE;
            p.string_angle = s as f64;
            p.beta = beta * ratio * pose.mode_share;
            p.speed = p.direction * p.catch_speed;
            let (eff_floor, start_cap) = if p.technique == Technique::Marcato.index() {
                (0.22, 0.78)
            } else {
                (0.50, 0.90)
            };
            let eff_speed = p.catch_speed.abs().max(eff_floor * speed);
            let start_force =
                (start_share * force).min(start_cap * playability.max_force(beta, eff_speed));
            p.grip = 1.0;
            p.bow_point = match bow_pt_rand {
                Some(r) => {
                    if p.direction > 0.0 {
                        0.20 + 0.08 * r
                    } else {
                        0.80 + 0.08 * r
                    }
                }
                None => {
                    if p.direction > 0.0 {
                        0.15
                    } else {
                        0.85
                    }
                }
            };
            if any_ringing {
                // Smoothly land onto a still-ringing string instead of teleporting stick compression.
                p.force = 0.0;
                p.stick = [0.0, 0.0, 0.0, 0.0];
            } else {
                p.force = start_force;
                self.place_stick(start_force);
            }
        }
    }

    /// Goes on to another note inside the same stroke: the finger moves (or
    /// the bow crosses to another string) and the bow keeps going. Without a
    /// stroke under way this is [`Self::bow_note`].
    pub fn slur_to(&mut self, midi: f64, string: Option<usize>) {
        self.slur_to_over(midi, string, 0);
    }

    /// [`Self::slur_to`], sliding the finger over `glide_frames` output frames
    /// (`0` uses the default crisp 3 ms fingered slur).
    pub fn slur_to_over(&mut self, midi: f64, string: Option<usize>, glide_frames: u32) {
        let from = self.performer.note_string as usize;
        if let Some(pose) =
            self.plain_pose(midi, string, self.performer.vibrato_cents > 0.0, Some(from))
        {
            self.slide_pose(from, pose, glide_frames);
        }
    }

    pub(crate) fn slide_pose(&mut self, from: usize, pose: ResolvedPose, glide_frames: u32) {
        if self.performer.stroke != STROKE {
            return self.bow_pose(pose);
        }
        let s = pose.string();
        let ratio = pose.ratio;
        let is_primary = self.performer.note_string as usize == from;
        if s != from {
            self.hands[from].node_share = 0.0;
            self.hands[from].vibrato = 0;
        }
        let glide = if glide_frames > 0 {
            glide_frames
        } else {
            (SLUR_S * f64::from(self.config.sample_rate)) as u32
        };
        let tap = (TAP_S * f64::from(self.config.sample_rate)) as u32;
        let dynamic = self.performer.dynamic;
        let hand = &mut self.hands[s];
        if ratio >= 1.0 {
            // The finger comes off smoothly over 3 ms and the open string speaks.
            hand.pressure_target = 0.0;
            hand.glide_left = 0;
            hand.vibrato = 0;
        } else {
            if s == from && (hand.pressure > 0.0 || glide_frames > 0) {
                hand.stop_from = if hand.pressure > 0.0 {
                    hand.ratio_now()
                } else {
                    1.0
                };
                hand.glide_left = glide;
                hand.glide_len = glide;
            } else {
                hand.stop_from = ratio;
                hand.glide_left = 0;
            }
            hand.stop_ratio = ratio;
            hand.pressure_target = 1.0;
            hand.vibrato = 1;
            if glide_frames == 0 {
                // The finger lands with a small knock of its own.
                hand.tap_left = tap;
                hand.tap_len = tap;
                hand.tap_peak = 0.02 + 0.08 * dynamic;
            }
        }
        hand.reset_tuning();
        if ratio >= 1.0 {
            hand.stop_ratio = 1.0;
        }
        hand.touch_ratio = 0.0;
        hand.take_node(pose, s == from);
        hand.pitch_hz = pose.hz;
        if is_primary {
            self.aim(pose);
        } else {
            self.hands[s].round_trip_loss = self.pose_loss(pose);
            self.performer.other_string = s as u32;
        }
        self.aim_angle();
    }

    /// A second fingered string under the same stick, not another stroke.
    pub(crate) fn join_pose(&mut self, pose: ResolvedPose) {
        let loss = self.pose_loss(pose);
        let hand = &mut self.hands[pose.string()];
        hand.stop_ratio = pose.ratio;
        hand.stop_from = pose.ratio;
        hand.glide_left = 0;
        hand.reset_tuning();
        hand.pressure_target = if pose.ratio < 1.0 { 1.0 } else { 0.0 };
        hand.touch_ratio = 0.0;
        hand.take_node(pose, false);
        hand.pitch_hz = pose.hz;
        hand.round_trip_loss = loss;
        hand.vibrato = u32::from(pose.ratio < 1.0);
        hand.vibrato_age = 0;
        self.performer.other_string = pose.string;
        self.aim_angle();
        self.performer.string_angle = self.performer.angle_goal;
    }

    pub(crate) fn stop_wood_pose(&mut self, pose: ResolvedPose) {
        let string = pose.string();
        self.set_left_hand(
            string,
            StringLeftHandCommand {
                stop_ratio: pose.ratio,
                finger_pressure: if pose.ratio < 1.0 { 1.0 } else { 0.0 },
                ..StringLeftHandCommand::default()
            },
        );
        self.hands[string].pitch_hz = pose.hz;
        self.hands[string].take_node(pose, false);
        self.aim(pose);
    }

    pub(crate) fn leave_pose(&mut self, string: usize) {
        let hand = &mut self.hands[string];
        hand.vibrato = 0;
        hand.node_share = 0.0;
        if self.performer.other_string == u32::MAX {
            self.lift_bow();
            return;
        }
        if string == self.performer.note_string as usize {
            let next = self.performer.other_string;
            self.performer.beta *=
                self.strings[string].spec().length_m / self.strings[next as usize].spec().length_m;
            let hand = &self.hands[next as usize];
            self.aim(ResolvedPose {
                string: next,
                hz: hand.pitch_hz,
                ratio: hand.target_ratio(),
                touch: hand.node_goal,
                node_share: hand.node_share,
                node_mute_grams: hand.node_mute_grams,
                mode_share: hand.mode_share,
            });
        }
        self.performer.other_string = u32::MAX;
        self.performer.primary_share = 1.0;
        self.aim_angle();
        self.performer.string_angle = self.performer.angle_goal;
    }

    pub(crate) fn clear_touch(&mut self, string: usize) {
        self.hands[string].node_share = 0.0;
    }

    fn aim_angle(&mut self) {
        let p = &mut self.performer;
        p.angle_goal = if p.other_string == u32::MAX {
            f64::from(p.note_string)
        } else {
            0.5 * (f64::from(p.note_string) + f64::from(p.other_string))
        };
    }

    pub(crate) fn set_string_vibrato(&mut self, string: usize, depth: f32, rate: f32) {
        let hand = &mut self.hands[string];
        hand.vibrato_cents = f64::from(depth).max(0.0);
        hand.vibrato_rate = f64::from(rate).max(0.0);
    }

    pub(crate) fn bowed_pose(&self) -> ResolvedPose {
        let string = self.performer.note_string;
        let hand = &self.hands[string as usize];
        ResolvedPose {
            string,
            hz: hand.pitch_hz,
            ratio: hand.target_ratio(),
            touch: hand.node_goal,
            node_share: hand.node_share,
            node_mute_grams: hand.node_mute_grams,
            mode_share: hand.mode_share,
        }
    }

    pub(crate) fn bow_is_shared(&self) -> bool {
        self.performer.other_string != u32::MAX
    }

    /// Mixes an onset seed into the performer's RNG so repeated or shifted
    /// onsets vary naturally while staying independent of host note IDs.
    pub fn mix_onset_seed(&mut self, seed: u64) {
        if self.performer.humanize > 0.0 {
            self.performer.rng = SeedStream::new(self.performer.rng ^ seed, 7).0;
        }
    }

    /// Retunes the currently sounding string in place (for pitch bend or
    /// per-note tuning expression lanes).
    pub fn retune_active(&mut self, midi: f64) {
        self.retune_active_over(midi, 0);
    }

    /// [`Self::retune_active`], with the finger sliding there over `frames`
    /// output frames at an even rate in cents. The place the finger ends on
    /// is found once, here; the slide itself costs no more than a held note.
    pub fn retune_active_over(&mut self, midi: f64, frames: u32) {
        let s = self.performer.note_string as usize;
        if let Some(pose) = self.plain_pose(midi, Some(s), false, None) {
            self.retune_pose(pose, frames);
        }
    }

    pub(crate) fn retune_pose(&mut self, pose: ResolvedPose, frames: u32) {
        let s = pose.string();
        let ratio = pose.ratio;
        let hand = &mut self.hands[s];
        let can_slide = ratio < 1.0 && hand.pressure_target > 0.0;
        if can_slide {
            hand.tune_from = hand.tuning_now();
            hand.tune_ratio = ratio / hand.stop_ratio;
            hand.tune_left = frames;
            hand.tune_len = frames;
        } else {
            hand.stop_ratio = ratio;
            hand.glide_left = 0;
            hand.reset_tuning();
        }
        hand.pressure_target = if ratio < 1.0 { 1.0 } else { 0.0 };
        hand.vibrato = u32::from(ratio < 1.0);
        hand.touch_ratio = 0.0;
        hand.take_node(pose, frames > 0 || hand.glide_left > 0);
        hand.pitch_hz = pose.hz;
        if self.performer.note_string as usize == s {
            self.aim(pose);
        } else {
            self.hands[s].round_trip_loss = self.pose_loss(pose);
        }
    }

    /// Chooses the direction of the next stroke that starts from rest: a
    /// down-bow (`true`) or an up-bow. A bow that is on the string keeps
    /// its course.
    pub fn set_next_bow(&mut self, down: bool) {
        let p = &mut self.performer;
        if p.stroke != STROKE {
            // The stroke turns from the direction the bow last had.
            p.direction = if down { -1.0 } else { 1.0 };
        }
    }

    /// Sends the bow the way asked: a bow sounding a note the other way is
    /// turned on the string ([`Self::rebow`]), one already going that way
    /// keeps its course, and a bow at rest starts its next stroke that way.
    pub fn turn_bow_to(&mut self, down: bool) {
        let p = &self.performer;
        if p.stroke != STROKE {
            return self.set_next_bow(down);
        }
        if p.turning == TURN_STOPPING {
            if (p.direction > 0.0) == down {
                // The next requested heading arrived before the previous one
                // crossed zero: keep travelling in the old direction.
                self.performer.turning = TURN_LEAVING;
            }
        } else if (p.direction > 0.0) != down {
            self.rebow();
        }
    }

    /// Turns the bow: a new stroke on the same note.
    pub fn rebow(&mut self) {
        let p = &mut self.performer;
        if p.stroke == STROKE {
            p.turning = TURN_STOPPING;
            p.turn_accel = p.speed.abs().max(0.02) / turn_time(p.note_hz, p.dynamic);
            self.new_stroke_factors();
        }
    }

    /// Lifts the bow off the string and lets the note ring.
    pub fn lift_bow(&mut self) {
        let p = &mut self.performer;
        if p.stroke == STROKE || p.stroke == THROWN {
            p.stroke = LIFTING;
            p.age = 0;
            p.grip = 1.0;
        }
    }

    /// Plucks a note; with `snap` the string is pulled up and let slap the
    /// fingerboard.
    pub fn pluck_note(&mut self, midi: f64, string: Option<usize>, snap: bool) {
        self.pluck_note_at(midi, string, snap, self.performer.dynamic);
    }

    /// [`Self::pluck_note`] at a dynamic of the pluck's own (0 to 1),
    /// whatever the bow is doing: a finger of the stopping hand plucks one
    /// string while the bow goes on with another.
    pub fn pluck_note_at(&mut self, midi: f64, string: Option<usize>, snap: bool, dynamic: f64) {
        if let Some(pose) = self.plain_pose(midi, string, false, None) {
            self.pluck_pose(pose, snap, dynamic);
        }
    }

    pub(crate) fn pluck_pose(&mut self, pose: ResolvedPose, snap: bool, dynamic: f64) {
        let s = pose.string();
        let ratio = pose.ratio;
        let spec = *self.strings[s].spec();
        let (soft, loud) = self.bowing.pull_m;
        let jitter = 1.0 + 0.08 * self.performer.humanize * self.random();
        let pull = (soft + (loud - soft) * dynamic.clamp(0.0, 1.0))
            * jitter
            * if snap { 2.2 } else { 1.0 };
        let position = (0.2f64).min(0.45 * ratio);
        // Force that holds the string `pull` aside at the plucking point.
        let (x, sounding) = (position * spec.length_m, ratio * spec.length_m);
        let peak = pull * spec.tension_n * sounding / (x * (sounding - x));
        let angle = if snap { 80.0f64 } else { 20.0 }.to_radians();
        let pull_ticks = self.pull_ticks();
        let snap_ticks = self.snap_ticks();
        let hand = &mut self.hands[s];
        hand.glide_left = 0;
        hand.reset_tuning();
        hand.stop_ratio = ratio;
        hand.stop_from = ratio;
        let p_val = if ratio < 1.0 { 1.0 } else { 0.0 };
        hand.pressure = p_val;
        hand.pressure_target = p_val;
        hand.vibrato = u32::from(ratio < 1.0);
        hand.touch_ratio = 0.0;
        hand.take_node(pose, false);
        hand.pitch_hz = pose.hz;
        hand.vibrato_age = 0;
        hand.pluck_phase = 1;
        hand.pluck_at = 0;
        hand.pluck_ratio = position;
        hand.pluck_peak = [peak * angle.cos(), peak * angle.sin()];
        hand.snap_left = if snap { snap_ticks + pull_ticks } else { 0 };
        hand.vibrato_cents = self.performer.vibrato_cents;
        hand.vibrato_rate = self.performer.vibrato_rate;
    }

    /// Lays (`true`) or lifts a damping finger on a string that is not
    /// being stopped.
    pub fn damp_string(&mut self, string: usize, damp: bool) {
        if let Some(hand) = self.hands.get_mut(string) {
            hand.touch_ratio = if damp { 0.62 } else { 0.0 };
        }
    }

    /// String and length ratio the player would use for `midi`.
    /// The ratio is NaN if the requested fingering is unplayable.
    pub fn fingering(&self, midi: f64, string: Option<usize>) -> (usize, f64) {
        self.plain_pose(midi, string, false, None)
            .map_or((string.unwrap_or(0), f64::NAN), |pose| {
                (pose.string(), pose.ratio)
            })
    }

    /// The playable region of the note now under the bow.
    pub fn playability(&self) -> PlayabilityMap {
        PlayabilityMap {
            impedance: self.performer.impedance,
            fundamental_hz: self.performer.note_hz,
            mu_static: self.calibration.mu_static,
            mu_dynamic: self.calibration.mu_dynamic,
            round_trip_loss: self.performer.loss,
        }
    }

    pub fn telemetry(&self) -> Telemetry {
        let p = &self.performer;
        Telemetry {
            bow_normal_force_n: p.normal,
            bow_speed_m_s: p.speed,
            contact_fraction: p.beta,
            bow_height_m: -(p.stick[0] - p.stick[2]),
            bridge_force_n: p.bridge_force,
            slip_duty: p.slip_duty,
            reflex_correction: p.reflex,
            string: p.string_angle.round().max(0.0) as usize,
        }
    }

    /// Energy held by the strings and the bridge, J.
    pub fn stored_energy(&self) -> f64 {
        self.strings
            .iter()
            .map(PhysicalString::stored_energy)
            .sum::<f64>()
            + self.bridge.stored_energy()
    }

    // ---- Rendering -----------------------------------------------------

    /// Renders `left.len()` samples.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let total = left.len().min(right.len());
        let mut done = 0;
        while done < total {
            // The player looks at arm and hand on a grid of the sample count
            // and not of the blocks asked for, so that a render does not
            // depend on how it is cut up.
            let phase = (self.performer.ticks % self.interval as u64) as usize;
            if phase == 0 {
                self.control();
            }
            let n = (self.interval - phase).min(total - done).min(SPAN);
            let (left, right) = (&mut left[done..done + n], &mut right[done..done + n]);
            if self.performer.asleep == 1 {
                left.fill(0.0);
                right.fill(0.0);
                self.performer.ticks += n as u64;
            } else {
                self.render(left, right);
                if self.performer.ticks.is_multiple_of(REST_CHECK_TICKS) {
                    self.rest_if_silent();
                }
            }
            done += n;
        }
    }

    /// The player's look at arm and hand: where each string is to be by
    /// the next look.
    fn control(&mut self) {
        let rate = f64::from(self.config.sample_rate);
        let count = self.strings.len();
        let p = &mut self.performer;
        let bowed = (p.string_angle.round().max(0.0) as usize).min(count - 1);
        let (mut on, mut slid) = (0, 0);
        for (i, string) in self.strings.iter_mut().enumerate() {
            let counts = string.take_slip_counts();
            if i == bowed {
                (on, slid) = counts;
            }
        }
        if p.ticks > 0 {
            let duty = if on > 0 { slid as f64 / on as f64 } else { 0.0 };
            p.slip_duty +=
                (duty - p.slip_duty) * (self.interval as f64 / (REFLEX_TAU_S * rate)).min(1.0);
        }

        if self.performer.mute_grams != self.performer.mute_target {
            let dt = self.interval as f64 / rate;
            let p = &mut self.performer;
            let alpha = (dt / MUTE_TAU_S).min(1.0);
            p.mute_grams += (p.mute_target - p.mute_grams) * alpha;
            if (p.mute_target - p.mute_grams).abs() < 1e-4 {
                p.mute_grams = p.mute_target;
            }
            self.bridge.set_mute(1e-3 * p.mute_grams);
        }

        if self.performer.manual == 0 {
            self.perform();
        }
        let normal = self.move_bow();
        if self.performer.asleep == 1 && self.is_driven() {
            self.performer.asleep = 0;
        }
        // Detect bow touchdown or direction reversal on the fixed control grid
        // so stochastic rosin onset catch is bit-exact across all block sizes.
        {
            let p = &mut self.performer;
            let engaged = p.normal > 0.0 && p.wood == 0 && p.roughness > 0.0;
            if engaged && (p.air_prev_normal <= 0.0 || p.speed * p.air_prev_speed < -1e-6) {
                p.air_bite = 1.0;
            }
            p.air_prev_speed = p.speed;
            p.air_prev_normal = p.normal;
        }
        let shares = ribbon_shares(self.config.tier.bow_sites(), self.performer.tilt);
        let step = 1.0 / (self.interval * self.oversampling) as f64;
        let coarse = self.config.tier.coarse_nut();
        for i in 0..count {
            let target = self.target(i, normal, shares);
            let now = &mut self.drives[i];
            // A finger or a bow that was not there arrives where it lands.
            if now.finger_pressure == 0.0 {
                now.stop_cells = target.stop_cells;
            }
            if now.touch_cells == 0.0 || target.touch_cells == 0.0 {
                now.touch_cells = target.touch_cells;
            }
            if now.site_force == [0.0; MAX_SITES] {
                now.bow_cells = target.bow_cells;
                now.bow_velocity = target.bow_velocity;
            }
            now.pluck_cells = target.pluck_cells;
            now.pluck_damping = target.pluck_damping;
            now.fingerboard_gap_m = target.fingerboard_gap_m;
            if coarse {
                // Where things touch the string moves in steps of one look:
                // their footprints are then built once per look.
                now.stop_cells = target.stop_cells;
                now.touch_cells = target.touch_cells;
                now.dispersion = target.dispersion;
                now.bow_cells = target.bow_cells;
            }
            let mut rate = StringDrive {
                stop_cells: step * (target.stop_cells - now.stop_cells),
                finger_pressure: step * (target.finger_pressure - now.finger_pressure),
                touch_cells: step * (target.touch_cells - now.touch_cells),
                dispersion: step * (target.dispersion - now.dispersion),
                bow_cells: step * (target.bow_cells - now.bow_cells),
                bow_velocity: step * (target.bow_velocity - now.bow_velocity),
                ..StringDrive::default()
            };
            for k in 0..MAX_SITES {
                rate.site_force[k] = step * (target.site_force[k] - now.site_force[k]);
            }
            for k in 0..2 {
                rate.pluck_force[k] = step * (target.pluck_force[k] - now.pluck_force[k]);
            }
            self.pace[i] = pace(&self.drives[i], &rate);
            self.rates[i] = rate;
            self.targets[i] = target;
            if coarse {
                self.strings[i].retension(&self.drives[i]);
            }
        }
        if self.performer.asleep == 1 {
            self.drives = self.targets;
        }
    }

    /// Renders up to [`SPAN`] samples that lie between two looks of the
    /// player.
    fn render(&mut self, left: &mut [f32], right: &mut [f32]) {
        let friction = {
            let mut params = if self.performer.wood == 1 {
                self.rosin.wood()
            } else {
                self.rosin
            };
            params.roughness *= self.performer.roughness;
            params
        };
        let law = self.config.friction;
        let count = self.strings.len().min(MAX_STRINGS);
        let os = self.oversampling;
        let interval = self.interval as u64;
        let coarse = self.config.tier.coarse_nut();
        // A coarse string's swing is weighed once per output sample.
        let (every, weight) = if coarse {
            (os - 1, os as f64)
        } else {
            (0, 1.0)
        };
        // Frames the body has already been given.
        let mut heard = 0;
        for k in 0..left.len() {
            let lands = (self.performer.ticks + 1).is_multiple_of(interval);
            if !coarse {
                for (string, drive) in self.strings.iter_mut().zip(&self.drives) {
                    string.retension(drive);
                }
            }
            let mut frame = [0.0; DECIMATED_CHANNELS];
            for sub in 0..os {
                let last = sub + 1 == os;
                for (i, string) in self.strings[..count].iter_mut().enumerate() {
                    let drive = &mut self.drives[i];
                    self.arriving[i] = match self.pace[i] {
                        RESTING if string.is_free() => string.ring(drive.dispersion),
                        at => {
                            if at == GLIDING {
                                if lands && last {
                                    *drive = self.targets[i];
                                } else {
                                    drive.glide(&self.rates[i]);
                                }
                            }
                            string.excite(drive, law, &friction, &mut self.diagnostics)
                        }
                    };
                }
                let out = self
                    .bridge
                    .step(&self.arriving[..count], &mut self.leaving[..count]);
                for (i, string) in self.strings[..count].iter_mut().enumerate() {
                    string.advance(self.leaving[i]);
                    if sub >= every {
                        let d = &self.drives[i];
                        let sounding = if d.finger_pressure > 0.0 {
                            d.stop_cells
                        } else {
                            string.nut_cells()
                        };
                        string.weigh(self.arriving[i], self.leaving[i], sounding, weight);
                    }
                }
                if let Some(decimated) = self.decimator.push([
                    out.radiated[0],
                    out.radiated[1],
                    out.foot_force[0],
                    out.foot_force[1],
                ]) {
                    frame = decimated;
                }
            }
            self.frames[k] = frame;
            self.performer.bridge_force = [frame[2], frame[3]];
            self.performer.ticks += 1;
            let ticks = self.performer.ticks;

            if !frame.iter().all(|x| x.is_finite())
                || ticks.is_multiple_of(NON_FINITE_CHECK_TICKS)
                    && self.strings.iter().any(|s| !s.seems_finite())
            {
                // What was sound before this sample is still heard.
                self.corpus.process_block(
                    &self.frames[heard..k],
                    &mut left[heard..k],
                    &mut right[heard..k],
                );
                self.diagnostics.non_finite_resets += 1;
                self.silence();
                (left[k], right[k]) = (0.0, 0.0);
                heard = k + 1;
            }
        }
        let n = left.len();
        self.corpus.process_block(
            &self.frames[heard..n],
            &mut left[heard..n],
            &mut right[heard..n],
        );
        self.add_rosin_air(&mut left[..n], &mut right[..n]);
    }

    /// Radiates broadband stochastic horsehair-on-rosin friction air (`~4-12 kHz`)
    /// directly from the bow-string contact when the bow hair is engaged on a string.
    /// Strictly zero during pizzicato, col legno, rests, or when `roughness == 0.0`.
    fn add_rosin_air(&mut self, left: &mut [f32], right: &mut [f32]) {
        let p = &mut self.performer;
        let engaged = p.normal > 0.0 && p.wood == 0 && p.roughness > 0.0;
        if !engaged && p.air_env < 1e-9 && p.air_bite < 1e-9 {
            p.air_env = 0.0;
            p.air_bite = 0.0;
            return;
        }
        let rate = f64::from(self.config.sample_rate);
        let (speed_ref, normal_ref, base_gain) = match self.config.family {
            StringFamily::Violin => (0.28, 0.85, 0.0042),
            StringFamily::Viola => (0.28, 1.05, 0.0038),
            StringFamily::Cello => (0.26, 1.60, 0.0036),
            StringFamily::Contrabass => (0.24, 2.80, 0.0028),
        };

        let target_env = if engaged {
            let spd = (p.speed.abs() / speed_ref).clamp(0.0, 2.2).powf(0.80);
            let frc = (p.normal / normal_ref).clamp(0.0, 2.4).sqrt();
            // Closer to bridge (`smaller beta`) radiates slightly crisper hair friction.
            let pos = (0.11 / p.beta.clamp(0.04, 0.22)).sqrt().clamp(0.75, 1.45);
            // Bridge mute damps upper-air radiation gently alongside the corpus.
            let mute_atten = 1.0 / (1.0 + 0.08 * p.mute_grams);
            p.roughness.min(2.0) * spd * frc * pos * mute_atten
        } else {
            0.0
        };

        let env_atk = 1.0 - (-1.0 / (0.006 * rate)).exp();
        let env_rel = 1.0 - (-1.0 / (0.022 * rate)).exp();
        let bite_dec = (-1.0 / (0.032 * rate)).exp();
        // Band-shape stochastic hair grain to ~4.0-11.5 kHz (1-pole HP + 1-pole LP).
        let hp_a = (-std::f64::consts::TAU * 4200.0 / rate).exp();
        let lp_a = 1.0 - (-std::f64::consts::TAU * 11_200.0 / rate).exp();

        let mut rng = SeedStream(p.air_rng);
        for (ol, or) in left.iter_mut().zip(right.iter_mut()) {
            let coef = if target_env > p.air_env {
                env_atk
            } else {
                env_rel
            };
            p.air_env += (target_env - p.air_env) * coef;
            p.air_bite *= bite_dec;

            let amp = base_gain * p.air_env * (1.0 + 1.55 * p.air_bite);
            if amp < 1e-10 {
                continue;
            }
            // 76% center-correlated + 24% stereo hair micro-grain so soloists stay mono-focused.
            let c = rng.bipolar();
            let xl = 0.76 * c + 0.24 * rng.bipolar();
            let xr = 0.76 * c + 0.24 * rng.bipolar();

            let hpl = hp_a * (p.air_hp_out[0] + xl - p.air_hp_in[0]);
            let hpr = hp_a * (p.air_hp_out[1] + xr - p.air_hp_in[1]);
            p.air_hp_in = [xl, xr];
            p.air_hp_out = [hpl, hpr];

            p.air_lp_out[0] += (hpl - p.air_lp_out[0]) * lp_a;
            p.air_lp_out[1] += (hpr - p.air_lp_out[1]) * lp_a;

            *ol += (amp * p.air_lp_out[0]) as f32;
            *or += (amp * p.air_lp_out[1]) as f32;
        }
        p.air_rng = rng.0;
    }

    /// Puts every vibrating thing at rest without touching the player.
    fn silence(&mut self) {
        for string in &mut self.strings {
            string.clear();
        }
        self.bridge.clear();
        self.decimator.clear();
        self.corpus.clear();
        self.performer.air_hp_in = [0.0; 2];
        self.performer.air_hp_out = [0.0; 2];
        self.performer.air_lp_out = [0.0; 2];
        self.performer.air_env = 0.0;
        self.performer.air_bite = 0.0;
    }

    /// Whether something puts energy into the strings. A finger or a mute
    /// that moves on a still string leaves it still.
    fn is_driven(&self) -> bool {
        self.performer.normal > 0.0
            || (self.hands.iter()).any(|h| h.pluck_phase != 0 || h.tap_left > 0)
    }

    /// A sound that has died away far below anything representable in the
    /// output is ended exactly, before its tail reaches subnormal numbers,
    /// and the instrument sleeps until the player next bows or plucks it.
    /// Asked on a grid of the sample count, so that where a sound ends does
    /// not depend on the blocks or on a restored snapshot.
    fn rest_if_silent(&mut self) {
        if !self.is_driven()
            && self.stored_energy() < REST_ENERGY
            && self.corpus.is_quiet(REST_ENERGY.sqrt())
            && self.performer.air_env < 1e-7
            && self.strings.iter().all(|s| !s.any_non_finite())
        {
            self.silence();
            self.performer.bridge_force = [0.0; 2];
            self.performer.asleep = 1;
        }
    }

    // ---- Layer 1 -------------------------------------------------------

    fn place_stick(&mut self, force: f64) {
        let stick = BowStickDynamics::resting(&self.stick_params, self.performer.bow_point, force);
        self.performer.stick = [
            stick.position,
            stick.velocity,
            stick.flex,
            stick.flex_velocity,
        ];
    }

    /// Moves the stick one tick under the arm and returns the hair's force
    /// on the strings.
    fn move_bow(&mut self) -> f64 {
        let rate = f64::from(self.config.sample_rate) / self.interval as f64;
        let max_normal = if self.performer.manual == 0
            && self.performer.wood == 0
            && self.performer.stroke == THROWN
            && self.performer.note_ratio > 0.0
        {
            let share = self.hands[self.performer.note_string as usize].mode_share;
            let rel_beta = (self.performer.beta / (self.performer.note_ratio * share).max(0.05))
                .clamp(0.01, 0.5);
            let f_max = self
                .playability()
                .max_force(rel_beta, self.performer.speed.abs().max(0.05));
            Some(0.88 * f_max)
        } else {
            None
        };
        let p = &mut self.performer;
        // Layer 3: a slow correction of the arm's force toward one slip per
        // period, never faster than its slew and never on unless asked.
        let bowing = p.normal > 0.0 && p.speed.abs() > 1e-3;
        let goal = if p.reflex_assist > 0.0 && bowing && p.note_ratio > 0.0 {
            let share = if p.manual == 0 {
                self.hands[p.note_string as usize].mode_share
            } else {
                1.0
            };
            let ideal = (p.beta / (p.note_ratio * share)).clamp(0.01, 0.5);
            (p.slip_duty.max(1e-3) / ideal).ln().clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let slew = REFLEX_SLEW_PER_S / rate;
        p.reflex += (goal - p.reflex).clamp(-slew, slew);
        let arm = if p.force > 0.0 {
            p.force * (REFLEX_DEPTH * p.reflex_assist * p.reflex).exp()
        } else {
            p.force
        };
        let mut stick = BowStickDynamics {
            position: p.stick[0],
            velocity: p.stick[1],
            flex: p.stick[2],
            flex_velocity: p.stick[3],
        };
        let normal = stick.step(
            &self.stick_params,
            p.bow_point,
            arm,
            p.grip,
            p.wood == 1,
            max_normal,
            1.0 / rate,
        );
        p.stick = [
            stick.position,
            stick.velocity,
            stick.flex,
            stick.flex_velocity,
        ];
        p.normal = normal;
        normal
    }

    /// What string `i` is to be doing by the player's next look.
    fn target(&mut self, i: usize, normal: f64, shares: [f64; MAX_SITES]) -> StringDrive {
        let rate = f64::from(self.config.sample_rate);
        let passed = self.interval as u32;
        let p = &self.performer;
        let hand = &mut self.hands[i];
        let string = &self.strings[i];
        let nut = string.nut_cells();
        let (low, high) = string.stop_range();

        hand.glide_left = hand.glide_left.saturating_sub(passed);
        hand.tune_left = hand.tune_left.saturating_sub(passed);
        if hand.pressure != hand.pressure_target {
            let ramp_s = if hand.pressure_target > hand.pressure {
                PRESSURE_LAND_S
            } else {
                PRESSURE_LIFT_S
            };
            let pressure_step = f64::from(passed) / (ramp_s * rate);
            hand.pressure +=
                (hand.pressure_target - hand.pressure).clamp(-pressure_step, pressure_step);
        }
        let mut ratio = hand.ratio_now();
        if hand.pressure > 0.0
            && hand.node_share == 0.0
            && p.manual == 0
            && p.humanize > 0.0
            && p.intonation_drift_cents > 0.0
        {
            let drift_cents =
                p.intonation_drift_cents * p.humanize.min(1.0) * p.drift[3].clamp(-1.5, 1.5);
            ratio *= 2f64.powf(-drift_cents / 1200.0);
        }
        if hand.vibrato != 0 && p.manual == 0 {
            if hand.vibrato_cents > 0.0 {
                let age = hand.vibrato_age as f64 / rate;
                let delay_s = VIBRATO_DELAY_S
                    * (1.0 + p.humanize.min(1.0) * (self.vibrato_delay_scale - 1.0));
                let u = ((age - delay_s) / VIBRATO_SWELL_S).clamp(0.0, 1.0);
                let swell = u * u * (3.0 - 2.0 * u);
                let depth_wander = if self.config.player_seed != 0 {
                    (1.0 + 0.26 * p.humanize.min(1.0) * p.drift[4]).clamp(0.58, 1.40)
                } else {
                    1.0
                };
                let wave = if self.config.player_seed != 0 && p.humanize > 0.0 {
                    let phi = hand.vibrato_phase;
                    (phi.sin() + 0.07 * (2.0 * phi + 0.45).sin()) / 1.04
                } else {
                    hand.vibrato_phase.sin()
                };
                let cents = hand.vibrato_cents * depth_wander * swell * wave;
                ratio *= 2f64.powf(-cents / 1200.0);
            }
            let h = p.humanize;
            let scale = 1.0 + h.min(1.0) * self.vibrato_rate_bias + 0.095 * h * p.drift[2];
            hand.vibrato_phase = (hand.vibrato_phase
                + std::f64::consts::TAU * hand.vibrato_rate * scale * f64::from(passed) / rate)
                % std::f64::consts::TAU;
            hand.vibrato_age += u64::from(passed);
        }
        let stopped = hand.pressure > 0.0;
        let sounding = if stopped { ratio.min(1.0) } else { 1.0 };
        self.bridge.set_sounding(i, sounding);

        // The bow leans on the string it is turned to and, halfway between
        // two, on both.
        let lean = if p.manual != 0 || p.other_string == u32::MAX {
            (1.5 - 2.0 * (p.string_angle - i as f64).abs()).clamp(0.0, 1.0)
        } else if i == p.note_string as usize {
            p.primary_share
        } else if i == p.other_string as usize {
            1.0 - p.primary_share
        } else {
            0.0
        };

        // A string is the bow's from when the hair lands on it until the
        // hair sounds another, and a pluck's for as long as a pluck rings.
        // A string that is somebody's meets the bridge whole, at once; one
        // that is let go comes to listen only, slowly enough that what it
        // still rings with fades and does not drop.
        if normal > 0.0 && lean > 0.0 {
            hand.own = OWN_BOW;
        } else if normal > 0.0 && hand.own == OWN_BOW {
            hand.own = 0;
        } else if hand.pluck_phase != 0 && hand.own != OWN_BOW {
            hand.own = (PLUCK_RING_S * rate) as u32;
        } else if hand.own != OWN_BOW {
            hand.own = hand.own.saturating_sub(passed);
        }
        let listening = self.calibration.notch_coupling;
        hand.coupling = if hand.own > 0 {
            (hand.coupling + (1.0 - listening) * f64::from(passed) / (TAKE_NOTCH_S * rate)).min(1.0)
        } else {
            (hand.coupling - (1.0 - listening) * f64::from(passed) / (LET_GO_NOTCH_S * rate))
                .max(listening)
        };
        self.bridge.set_coupling(i, hand.coupling);
        let mut site_force = [0.0; MAX_SITES];
        for (force, share) in site_force.iter_mut().zip(shares) {
            *force = normal * lean * share;
        }

        let touch = if hand.node_share == 0.0 {
            hand.touch_ratio
        } else {
            let goal = hand.target_ratio().min(1.0);
            let moving = sounding != goal;
            let boundary_changed = hand.node_mute_grams != p.mute_grams;
            if (moving || boundary_changed) && p.ticks.is_multiple_of(HARMONIC_GRID) {
                // Length gives the nearby mode's frequency to first order.
                // Correct its phase for the current stop and bridge, then
                // steer the touch through to that node over one control span.
                let cells = (sounding * nut).clamp(low, high);
                let tau = std::f64::consts::TAU;
                let mut theta = tau * hand.pitch_hz * goal / (self.loop_rate * sounding);
                let pressure = if stopped { 1.0 } else { 0.0 };
                for _ in 0..2 {
                    let reflection = self.bridge.reflection(i, sounding, theta);
                    theta +=
                        string.loop_gain(cells, pressure, theta, reflection).arg() / (2.0 * cells);
                }
                let reflection = self.bridge.reflection(i, sounding, theta);
                let node = string.touch_node(cells, theta, reflection, hand.node_share) / cells;
                if moving {
                    hand.node_step =
                        (node - hand.node_now) * (f64::from(passed) / HARMONIC_GRID as f64);
                } else {
                    hand.node_goal = node;
                    hand.node_mute_grams = p.mute_grams;
                }
            }
            if !moving {
                hand.node_now = hand.node_goal;
                hand.node_step = 0.0;
            }
            hand.node_now += hand.node_step;
            hand.node_now * sounding
        };
        let beta = if p.other_string as usize == i {
            p.beta * self.strings[p.note_string as usize].spec().length_m / string.spec().length_m
        } else {
            p.beta
        };
        let mut drive = StringDrive {
            stop_cells: (ratio * nut).clamp(low, high.min(nut)),
            finger_pressure: hand.pressure,
            touch_cells: if touch > 0.0 {
                (touch * nut).clamp(low, nut)
            } else {
                0.0
            },
            dispersion: string.dispersion_for(sounding),
            bow_cells: beta * nut,
            bow_velocity: p.speed,
            site_force,
            pluck_cells: hand.pluck_ratio * nut,
            ..StringDrive::default()
        };

        match hand.pluck_phase {
            1 => {
                let pull = (PULL_S * rate) as u32;
                let t = f64::from(hand.pluck_at) / f64::from(pull.max(1));
                let rise = 0.5 - 0.5 * (std::f64::consts::PI * t).cos();
                drive.pluck_force = [hand.pluck_peak[0] * rise, hand.pluck_peak[1] * rise];
                drive.pluck_damping = PLUCK_HOLD * string.impedance();
                hand.pluck_at += passed;
                if hand.pluck_at >= pull {
                    hand.pluck_phase = 2;
                    hand.pluck_at = 0;
                }
            }
            2 => {
                let slip = ((LET_GO_S * rate) as u32).max(1);
                hand.pluck_at += passed;
                let left = (1.0 - f64::from(hand.pluck_at) / f64::from(slip)).max(0.0);
                drive.pluck_force = [hand.pluck_peak[0] * left, hand.pluck_peak[1] * left];
                if hand.pluck_at >= slip {
                    hand.pluck_phase = 0;
                    drive.pluck_force = [0.0; 2];
                }
            }
            _ => {
                if hand.tap_left > 0 {
                    // A landing finger knocks the string just short of itself.
                    let t = 1.0 - f64::from(hand.tap_left) / f64::from(hand.tap_len.max(1));
                    let bump = 0.5 - 0.5 * (std::f64::consts::TAU * t).cos();
                    drive.pluck_cells = (drive.stop_cells - 3.0).max(1.0);
                    drive.pluck_force = [0.0, -hand.tap_peak * bump];
                    hand.tap_left = hand.tap_left.saturating_sub(passed);
                }
            }
        }
        if hand.snap_left > 0 {
            hand.snap_left = hand.snap_left.saturating_sub(passed);
            drive.fingerboard_gap_m = self.bowing.fingerboard_gap_m;
        }
        drive
    }

    // ---- Layer 2 -------------------------------------------------------

    fn random(&mut self) -> f64 {
        let mut stream = SeedStream(self.performer.rng);
        let x = stream.bipolar();
        self.performer.rng = stream.0;
        x
    }

    fn random_drift(&mut self) -> f64 {
        let mut stream = SeedStream(self.performer.drift_rng);
        let x = stream.bipolar();
        self.performer.drift_rng = stream.0;
        x
    }

    fn new_stroke_factors(&mut self) {
        let h = self.performer.humanize;
        let spread = [0.09, 0.12, 0.3, 0.06];
        for (k, amount) in spread.into_iter().enumerate() {
            let r = self.random();
            self.performer.per_stroke[k] = 1.0 + amount * h * r;
        }
    }

    fn pull_ticks(&self) -> u32 {
        (PULL_S * f64::from(self.config.sample_rate)) as u32
    }

    fn snap_ticks(&self) -> u32 {
        (SNAP_S * f64::from(self.config.sample_rate)) as u32
    }

    /// Bow speed and contact point (over the sounding length) the intent
    /// asks for.
    fn bow_goal(&self) -> (f64, f64) {
        let p = &self.performer;
        let b = &self.bowing;
        let speed = b.speed.0 * (b.speed.1 / b.speed.0).powf(p.dynamic) * p.per_stroke[0];
        let ordinary = b.beta.0 * (b.beta.1 / b.beta.0).powf(p.dynamic);
        let beta = if p.contact <= 0.5 {
            let t = p.contact / 0.5;
            b.beta_tasto * (ordinary / b.beta_tasto).powf(t)
        } else {
            let t = (p.contact - 0.5) / 0.5;
            ordinary * (b.beta_ponticello / ordinary).powf(t)
        };
        (speed, beta * p.per_stroke[3])
    }

    /// Bow force the intent asks for at `speed` and `beta`.
    fn force_goal(&self, speed: f64, beta: f64) -> f64 {
        self.force_for(self.playability(), speed, beta, self.force_depth())
    }

    fn force_depth(&self) -> f64 {
        let p = &self.performer;
        let (lo, hi) = FORCE_DEPTH;
        let (soft, medium, loud) = self.bowing.depth;
        let dyn_clamped = p.dynamic.clamp(0.0, 1.0);
        let mid = if dyn_clamped <= 0.6 {
            soft + (medium - soft) * (dyn_clamped / 0.6)
        } else {
            medium + (loud - medium) * ((dyn_clamped - 0.6) / 0.4)
        };
        if p.color <= 0.5 {
            lo + (mid - lo) * 2.0 * p.color
        } else {
            mid + (hi - mid) * (2.0 * p.color - 1.0)
        }
    }

    fn force_for(&self, map: PlayabilityMap, speed: f64, beta: f64, depth: f64) -> f64 {
        (map.force(beta, speed, depth) * self.performer.per_stroke[1])
            .min(0.98 * map.max_force(beta, speed))
    }

    fn effective_start_share(&self) -> f64 {
        let base = self.bowing.start(self.performer.technique);
        let p = &self.performer;
        if p.technique == Technique::Legato.index() && p.dynamic > 0.45 {
            if self.config.family == StringFamily::Cello && p.note_string == 0 {
                return base.min(0.38);
            }
            if self.config.family == StringFamily::Contrabass && p.note_hz < 68.0 {
                let blend = ((68.0 - p.note_hz) / (68.0 - 41.0)).clamp(0.0, 1.0);
                return base - (base - 0.34) * blend;
            }
        }
        base
    }

    /// Plans the start of the stroke now beginning. The string stays stuck
    /// to the hair until the hair has pulled it far enough aside for it to
    /// break away, and the note has not begun until then: the arm sets off
    /// with the small speed that brings that moment when the technique
    /// wants it, and then gathers speed over the technique's rise time.
    fn set_attack(&mut self) {
        let (speed, beta) = self.bow_goal();
        let (rise, swell) = match self.performer.technique {
            2 => (ATTACK_RISE_S.2, 1.0 + MARCATO_SWELL),
            1 => (ATTACK_RISE_S.1, 1.0 + DETACHE_SWELL),
            _ => (ATTACK_RISE_S.0, 1.0),
        };
        let playability = self.playability();
        let start_share = self.effective_start_share();
        let force_ceil = 0.84 * playability.max_force(beta, speed * swell.min(1.5));
        let force = (self.force_goal(speed, beta) * start_share).min(force_ceil);
        let p = &self.performer;
        let spec = self.strings[p.note_string as usize].spec();
        let sounding = p.note_ratio.clamp(0.05, 1.0) * spec.length_m;
        let wavelength = sounding * self.hands[p.note_string as usize].mode_share;
        let at = (beta * wavelength).min(0.5 * sounding);
        // How far aside the hair holds the string before it lets go.
        let stiffness = spec.tension_n * sounding / (at * (sounding - at));
        let hold_m = self.calibration.mu_static * force / stiffness;
        // On high stopped positions (ratio < 0.45), shorter periods release faster.
        // Marcato starts with a brisker initial bow speed so the stroke enters the
        // Schelleng wedge with healthy headroom and builds its accent swell cleanly.
        // The shorter period of the upper strings calls for an earlier
        // first slip. The heavier low strings need more time to load.
        let catch_time = match self.config.family {
            StringFamily::Violin | StringFamily::Viola => 0.0015,
            StringFamily::Cello | StringFamily::Contrabass => 0.003,
        };
        let wait_s = catch_time * (p.note_ratio / 0.45).clamp(0.25, 1.0);
        let marcato_speed = if self.config.family == StringFamily::Cello {
            1.5
        } else {
            1.25
        };
        let p = &mut self.performer;
        let base_catch = (hold_m / wait_s * p.per_stroke[2]).min(start_share * speed);
        p.catch_speed = if p.technique == Technique::Marcato.index() {
            base_catch.max((marcato_speed * speed * p.per_stroke[2]).min(1.50 * speed))
        } else {
            base_catch
        };
        p.attack_accel = (speed * swell / rise * p.per_stroke[2]).clamp(0.5, ATTACK_LIMIT);
    }

    fn plain_pose(
        &self,
        midi: f64,
        string: Option<usize>,
        stopped: bool,
        stay: Option<usize>,
    ) -> Option<ResolvedPose> {
        let constraint = string.map_or(StringConstraint::Auto, |s| {
            StringConstraint::Required(u8::try_from(s).unwrap_or(u8::MAX))
        });
        self.resolve_pose(
            midi,
            |_, _| 0.0,
            0.0,
            1.0,
            constraint,
            false,
            stopped,
            0,
            None,
            stay,
        )
    }

    /// Selects a string on the nominal pitch (not on a detuned section seat),
    /// then computes the calibrated stop for this seat exactly once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve_pose(
        &self,
        midi: f64,
        tuning: impl FnOnce(usize, bool) -> f64,
        touch: f64,
        partial: f64,
        constraint: StringConstraint,
        natural: bool,
        prefer_stopped: bool,
        occupied: u8,
        beside: Option<usize>,
        stay: Option<usize>,
    ) -> Option<ResolvedPose> {
        if touch > 0.0 && !natural && constraint == StringConstraint::Open {
            return None;
        }
        let hz = midi_hz(midi);
        let can_play = |i: usize| {
            if occupied & (1 << i) != 0 || beside.is_some_and(|s| s.abs_diff(i) != 1) {
                return false;
            }
            let open = self.strings[i].spec().f0_hz;
            let cents = 1200.0 * (hz / open).log2();
            if natural || constraint == StringConstraint::Open {
                let tolerance = if natural { 45.0 } else { 0.01 };
                return cents.abs() <= tolerance;
            }
            cents >= -0.01
                && (constraint != StringConstraint::Stopped || cents > 0.01)
                && (touch == 0.0 || cents > 0.01)
        };
        let count = self.strings.len();
        let playable = |i: usize| i < count && can_play(i);
        let s = match constraint {
            StringConstraint::Required(s) => playable(usize::from(s)).then_some(usize::from(s))?,
            StringConstraint::Prefer(s) if playable(usize::from(s)) => usize::from(s),
            _ => {
                let first = stay
                    .filter(|&i| playable(i))
                    .or_else(|| (0..count).rev().find(|&i| can_play(i)))?;
                if prefer_stopped
                    && touch == 0.0
                    && constraint != StringConstraint::Open
                    && string_is_open(hz, self.strings[first].spec().f0_hz)
                {
                    (0..first).rev().find(|&i| can_play(i)).unwrap_or(first)
                } else {
                    first
                }
            }
        };
        let open = self.strings[s].spec().f0_hz;
        let on_open = string_is_open(hz, open);
        let tuned = midi_hz(midi + tuning(s, on_open));
        let open_note = natural || constraint == StringConstraint::Open;
        if !open_note && (!tuned.is_finite() || tuned < open * 0.999_999) {
            return None;
        }
        if touch > 0.0 {
            let fundamental = if natural { open } else { tuned };
            return self.harmonic_pose(s, fundamental, partial, touch, natural);
        }
        let (hz, ratio) = if open_note || tuned <= open * 1.000_001 {
            (open, 1.0)
        } else {
            let ratio = self.stop_ratio_for(s, tuned);
            (tuned, ratio)
        };
        Some(ResolvedPose {
            string: s as u32,
            hz,
            ratio,
            mode_share: 1.0,
            ..ResolvedPose::default()
        })
    }

    /// A plain stop compromises across the periods of many partials. With a
    /// harmonic finger, it is this mode's exact phase that matters. A natural
    /// harmonic leaves the nut fixed, and follows the open string's own mode.
    fn harmonic_pose(
        &self,
        s: usize,
        fundamental: f64,
        partial: f64,
        share: f64,
        natural: bool,
    ) -> Option<ResolvedPose> {
        let string = &self.strings[s];
        let nut = string.nut_cells();
        let tau = std::f64::consts::TAU;
        let mut theta = tau * partial * fundamental / self.loop_rate;
        let cells = if natural {
            // One half-wave per mode fits between the nut and bridge.
            // Keeping the search inside its band prevents a nearby body
            // resonance from jumping the finger to a neighboring mode.
            let radius = 0.25 * tau / nut;
            let (low, high) = (theta - radius, theta + radius);
            for _ in 0..16 {
                let phase = self.round_trip(s, nut, theta).arg();
                if phase.abs() < 1e-7 {
                    break;
                }
                theta = (theta + phase / (2.0 * nut)).clamp(low, high);
            }
            nut
        } else {
            let (low, high) = string.stop_range();
            let high = high - 1e-6;
            let mut cells = (nut * string.spec().f0_hz / fundamental).clamp(low, high);
            for _ in 0..16 {
                let phase = self.round_trip(s, cells, theta).arg();
                if phase.abs() < 1e-7 {
                    break;
                }
                cells = (cells + phase / (2.0 * theta)).clamp(low, high);
            }
            cells
        };
        let ratio = cells / nut;
        if self.round_trip(s, cells, theta).arg().abs() > 1e-3 {
            return None;
        }
        let reflection = self.bridge.reflection(s, ratio, theta);
        let node = string.touch_node(cells, theta, reflection, share);
        Some(ResolvedPose {
            string: s as u32,
            hz: theta * self.loop_rate / tau,
            ratio,
            touch: node / cells,
            node_share: share,
            node_mute_grams: self.performer.mute_grams,
            mode_share: partial.recip(),
        })
    }

    pub(crate) fn can_share_contact(&self, first: ResolvedPose, second: ResolvedPose) -> bool {
        let a = self.strings[first.string()].spec().length_m * first.ratio * first.mode_share;
        let b = self.strings[second.string()].spec().length_m * second.ratio * second.mode_share;
        0.01 * a.max(b) <= 0.5 * a.min(b)
    }

    fn bow_length_ratio(&self, string: usize, target: f64) -> f64 {
        let hand = &self.hands[string];
        if hand.mode_share == 1.0 {
            return target;
        }
        // Follow the moving stop without jumping the contact to the glide
        // endpoint. The stop and touch themselves keep the whole string.
        let ratio = if hand.glide_left != 0 || hand.tune_left != 0 {
            self.drives[string].stop_cells / self.strings[string].nut_cells()
        } else {
            target
        };
        ratio * hand.mode_share
    }

    /// Length ratio at which string `s` under a firm finger has its first
    /// partial at `hz`, the bridge, the finger pad and the string's
    /// stiffness all counted.
    pub fn stop_ratio_for(&self, s: usize, hz: f64) -> f64 {
        let string = &self.strings[s];
        let theta = std::f64::consts::TAU * hz / self.loop_rate;
        let nut = string.nut_cells();
        let (low, _) = string.stop_range();
        let mut cells = (nut * string.spec().f0_hz / hz).max(low);
        for _ in 0..16 {
            let error = bowed_phase(string, &self.bridge, s, cells, cells < nut, theta);
            cells = (cells + error / (2.0 * theta)).clamp(low, nut);
        }
        cells / nut
    }

    fn round_trip(&self, s: usize, cells: f64, theta: f64) -> Complex64 {
        let string = &self.strings[s];
        let alpha = (cells / string.nut_cells()).min(1.0);
        let stopped = alpha < 1.0;
        let reflection = self.bridge.reflection(s, alpha, theta);
        string.loop_gain(cells, if stopped { 1.0 } else { 0.0 }, theta, reflection)
    }

    fn pose_loss(&self, pose: ResolvedPose) -> f64 {
        let s = pose.string();
        let theta = std::f64::consts::TAU * pose.hz / self.loop_rate;
        let gain = self.round_trip(s, pose.ratio * self.strings[s].nut_cells(), theta);
        (1.0 - gain.norm()).clamp(1e-4, 0.5)
    }

    /// Takes note of the string and pitch now to be bowed.
    fn aim(&mut self, pose: ResolvedPose) {
        let s = pose.string();
        let impedance = self.strings[s].impedance();
        let loss = self.pose_loss(pose);
        let p = &mut self.performer;
        p.note_string = s as u32;
        p.note_hz = pose.hz;
        p.note_ratio = pose.ratio;
        p.impedance = impedance;
        p.loss = loss;
    }

    /// One tick of the bow arm.
    fn perform(&mut self) {
        let rate = f64::from(self.config.sample_rate);
        let dt = self.interval as f64 / rate;
        // The player's slow wander: speed, force, vibrato rate, intonation, vibrato depth.
        let h = self.performer.humanize;
        if h > 0.0 {
            let c = std::f64::consts::TAU * DRIFT_HZ * dt;
            for k in 0..3 {
                let r = self.random();
                let d = &mut self.performer.drift[k];
                *d += -c * *d + (2.0 * c).sqrt() * r;
            }
            for (k, drift_hz) in [(3usize, DRIFT_INTONATION_HZ), (4usize, DRIFT_VIB_DEPTH_HZ)] {
                let c = std::f64::consts::TAU * drift_hz * dt;
                let r = self.random_drift();
                let d = &mut self.performer.drift[k];
                *d += -c * *d + (2.0 * c).sqrt() * r;
            }
        }
        if self.performer.stroke == STROKE
            && self.performer.turning == TURN_STOPPING
            && self.performer.speed.abs() <= self.performer.turn_accel * dt
        {
            // If dynamic grew dramatically since the stroke began (e.g. a pp -> ff
            // messa di voce crescendo into a tied rebow), refresh stale pianissimo
            // catch_speed and attack_accel so the hair never drags stuck under ff weight.
            let (live_speed, _) = self.bow_goal();
            if live_speed / ATTACK_RISE_S.0 > 1.5 * self.performer.attack_accel {
                self.set_attack();
            }
        }
        // An arm at rest aims for nothing.
        if self.performer.stroke == IDLE && self.performer.other_string == u32::MAX {
            let p = &mut self.performer;
            p.primary_share = 1.0;
            p.age += 1;
            p.force = LIFT_FORCE;
            p.speed = 0.0;
            return;
        }
        let (speed_goal, mut beta_goal) = self.bow_goal();
        // True portamento shifts (> 15 ms, not 3 ms fingered slurs): lighten bow
        // weight smoothly in a sine bell and widen contact point slightly so the
        // sliding finger never knocks the bow out of Helmholtz lock.
        let p = &self.performer;
        let active_s = p.note_string as usize;
        let other = self.hands.get(p.other_string as usize);
        let port_hand = self.hands[active_s];
        let shift = |hand: &Hand| {
            if hand.glide_left > 0 && hand.glide_len > (0.015 * rate) as u32 {
                let progress = 1.0 - f64::from(hand.glide_left) / f64::from(hand.glide_len);
                (std::f64::consts::PI * progress).sin()
            } else {
                0.0
            }
        };
        let portamento_bell = shift(&port_hand).max(other.map_or(0.0, shift));
        if portamento_bell > 0.0 {
            beta_goal *= 1.0 + 0.08 * portamento_bell;
        }
        let playability = self.playability();
        let primary_length = self.bow_length_ratio(active_s, p.note_ratio);
        let (relative_beta, shared) = if let Some(hand) = other {
            let second = self.strings[p.other_string as usize].spec();
            let l1 = self.strings[active_s].spec().length_m * primary_length;
            let l2 = second.length_m
                * self.bow_length_ratio(p.other_string as usize, hand.target_ratio());
            // One physical sounding point. A geometric mean makes the
            // departure from the requested relative contact symmetric in
            // log distance. Both wedges must be playable at that point.
            let min = 0.01 * l1.max(l2);
            let max = 0.5 * l1.min(l2);
            let distance = (beta_goal * (l1 * l2).sqrt()).max(min).min(max);
            let map = PlayabilityMap {
                impedance: self.strings[p.other_string as usize].impedance(),
                fundamental_hz: hand.pitch_hz,
                round_trip_loss: hand.round_trip_loss,
                ..playability
            };
            (distance / l1, Some((map, distance / l2)))
        } else {
            (beta_goal, None)
        };
        let depth = self.force_depth();
        let primary_force = self.force_for(playability, speed_goal, relative_beta, depth);
        let secondary_force = shared.map_or(0.0, |(map, beta)| {
            self.force_for(map, speed_goal, beta, depth)
        });
        let force_goal = primary_force + secondary_force;
        let primary_share = if shared.is_some() {
            primary_force / force_goal
        } else {
            1.0
        };
        let force_ceiling = |speed: f64| {
            let primary = playability.max_force(relative_beta, speed) / primary_share;
            shared.map_or(primary, |(map, beta)| {
                primary.min(map.max_force(beta, speed) / (1.0 - primary_share))
            })
        };
        let start_share = self.effective_start_share();
        // Fastest the bow may gather speed per newton it bears, for the
        // string to keep letting go once a period.
        let follow =
            playability.attack_acceleration(relative_beta, 1.0, ATTACK_PERIODS) * primary_share;
        let follow = shared.map_or(follow, |(map, beta)| {
            follow.min(map.attack_acceleration(beta, 1.0, ATTACK_PERIODS) * (1.0 - primary_share))
        });
        let hair_m = self.stick_params.hair_length_m;
        let p = &mut self.performer;
        p.primary_share = primary_share;
        let age = p.age as f64 * dt;
        p.age += 1;
        match p.stroke {
            STROKE => {
                // Accents: marcato bites and lets go, detache swells a little.
                let (swell, press) = if p.turning == TURN_STOPPING {
                    (1.0, 1.0)
                } else {
                    match p.technique {
                        2 => (
                            1.0 + MARCATO_SWELL * (-age / MARCATO_SWELL_S).exp(),
                            1.0 + MARCATO_PRESS * (-age / MARCATO_PRESS_S).exp(),
                        ),
                        1 => (
                            1.0 + DETACHE_SWELL * (-age / DETACHE_S).exp(),
                            1.0 + DETACHE_PRESS * (-age / DETACHE_S).exp(),
                        ),
                        _ => (1.0, 1.0),
                    }
                };
                let wander = 1.0 + 0.015 * h * p.drift[0];
                let mut want = p.direction * speed_goal * swell * wander;
                let mut accel = if p.arrived == 1 {
                    FOLLOW_ACCEL
                } else {
                    p.attack_accel
                        .min((follow * p.force * p.per_stroke[2]).max(ATTACK_FLOOR))
                };
                if p.turning == TURN_STOPPING {
                    // Slow to a stop, then set off the other way.
                    want = 0.0;
                    accel = p.turn_accel;
                    if p.speed.abs() <= accel * dt {
                        p.turning = TURN_LEAVING;
                        p.direction = -p.direction;
                        p.speed = p.direction * p.catch_speed;
                        p.arrived = 0;
                        p.age = 0;
                    }
                }
                let step = (want - p.speed).clamp(-accel * dt, accel * dt);
                p.speed += step;
                if p.turning != TURN_STOPPING && (want - p.speed).abs() < 1e-9 {
                    p.arrived = 1;
                    p.turning = 0;
                }
                // The force a string bears grows with the speed of the bow:
                // a bow that is only setting off rides lightly. A bow that
                // turns on a sounding string keeps most of its weight on it
                // while it stops, and all of it as it sets off again: the
                // hair has to take hold of a string that is still swinging
                // the old way round.
                let stop_share = TURN_SHARE_SOFT
                    + (TURN_SHARE_LOUD - TURN_SHARE_SOFT)
                        * ((p.dynamic - 0.60) / 0.15).clamp(0.0, 1.0);
                let share = (p.speed.abs() / speed_goal).max(match p.turning {
                    TURN_STOPPING => stop_share,
                    TURN_LEAVING => 1.0,
                    _ => start_share,
                });
                let port_force_scale = 1.0 - 0.28 * portamento_bell;
                let mut force =
                    force_goal * share * press * port_force_scale * (1.0 + 0.03 * h * p.drift[1]);
                // Lead-compensated Schelleng ceiling during accents, heavy color,
                // or bow deceleration so force drops synchronously with bow speed
                // rather than choking, while preserving calibrated legato dynamics.
                let decelerating = want.abs() < p.speed.abs();
                let decel_pred = if decelerating {
                    (p.speed + (want - p.speed).clamp(-accel * FORCE_TAU_S, accel * FORCE_TAU_S))
                        .abs()
                } else {
                    (p.speed + step).abs()
                };
                if press > 1.001 || swell > 1.01 {
                    let speed_pred = decel_pred.max(0.22 * speed_goal);
                    let force_ceil = 0.86 * force_ceiling(speed_pred);
                    force = force.min(force_ceil);
                } else if p.color > 0.72 {
                    let eff_speed = p.speed.abs().max(0.28 * speed_goal);
                    let force_ceil = 0.96 * force_ceiling(eff_speed);
                    force = force.min(force_ceil);
                }
                if p.turning == TURN_LEAVING
                    && let Some((scale, soft_floor)) = self.bowing.turn_leave_cap
                {
                    let loud = ((p.dynamic - 0.60) / 0.15).clamp(0.0, 1.0);
                    let floor = soft_floor + (0.30 - soft_floor) * loud;
                    let ceiling = scale * force_ceiling(p.speed.abs().max(floor * speed_goal));
                    force = force.min(ceiling);
                }
                // Coax heavy sub-68 Hz wound strings (Cello C2, Contrabass A1/E1/D1/C1)
                // gently into Helmholtz lock without disturbing Contrabass D2 (73.4 Hz).
                let low_blend = ((68.0 - p.note_hz) / (68.0 - 41.0)).clamp(0.0, 1.0);
                let force_tau_s = FORCE_TAU_S + (LOW_FORCE_TAU_S - FORCE_TAU_S) * low_blend;
                if shared.is_some() {
                    force = force.min(force_ceiling(p.speed.abs().max(p.catch_speed)));
                }
                p.force += (force - p.force) * (dt / force_tau_s).min(1.0);
                p.beta += (relative_beta * primary_length - p.beta) * (dt / BETA_TAU_S).min(1.0);
                let cross = dt / CROSSING_S;
                p.string_angle += (p.angle_goal - p.string_angle).clamp(-cross, cross);
                p.grip = 1.0;
            }
            LIFTING => {
                p.force += (LIFT_FORCE - p.force) * (dt / LIFT_TAU_S).min(1.0);
                // Keep horizontal bow motion smooth while hair is still lifting off
                // the string (no braking scrape or sympathetic damping), then decelerate
                // cleanly once airborne.
                let speed_tau = if p.normal > 0.0 { 0.20 } else { 0.08 };
                p.speed -= p.speed * (dt / speed_tau).min(1.0);
                if p.normal == 0.0 && age > 0.1 {
                    p.stroke = IDLE;
                    p.speed = 0.0;
                }
            }
            THROWN => {
                if p.wood == 0 {
                    let speed_boost = 1.10 + 0.10 * p.dynamic;
                    let want = p.direction * speed_goal * speed_boost;
                    p.speed += (want - p.speed).clamp(-FOLLOW_ACCEL * dt, FOLLOW_ACCEL * dt);
                }
                // The hand lets the stick fall and catches it on the way up.
                if p.normal > 0.0 {
                    p.touched = 1;
                } else if p.touched == 1 {
                    p.stroke = LIFTING;
                    p.age = 0;
                    p.grip = 0.6;
                }
            }
            _ => {
                p.force = LIFT_FORCE;
                p.speed = 0.0;
            }
        }
        p.bow_point = (p.bow_point + p.speed * dt / hair_m).clamp(0.04, 0.96);
    }
}

fn string_is_open(hz: f64, open: f64) -> bool {
    (hz / open - 1.0).abs() < 1e-6
}

/// A bow turn inside a note: the time the bow takes to stop, and the share
/// of its force it keeps on the string while it does. The string follows a
/// slowing bow only over several of its periods, so a low note is turned
/// more slowly: over `TURN_PERIODS` periods, between `TURN_S.0` and
/// `TURN_S.1`. Picked from the time the string takes to settle into its
/// motion the other way round after loud turns on the four families, and
/// from the dip the turn leaves in the sound.
const TURN_S_SOFT: (f64, f64) = (0.022, 0.060);
const TURN_S_LOUD: (f64, f64) = (0.025, 0.065);
const TURN_PERIODS: f64 = 6.0;
const TURN_SHARE_SOFT: f64 = 0.48;
const TURN_SHARE_LOUD: f64 = 0.60;

fn turn_time(note_hz: f64, dynamic: f64) -> f64 {
    let loud = ((dynamic - 0.60) / 0.15).clamp(0.0, 1.0);
    let lo = TURN_S_SOFT.0 + (TURN_S_LOUD.0 - TURN_S_SOFT.0) * loud;
    let hi = TURN_S_SOFT.1 + (TURN_S_LOUD.1 - TURN_S_SOFT.1) * loud;
    (TURN_PERIODS / note_hz).clamp(lo, hi)
}
/// `Performer::turning`: the bow is slowing to a stop; it has turned and is
/// gathering speed the other way.
const TURN_STOPPING: u32 = 1;
const TURN_LEAVING: u32 = 2;
const SLUR_S: f64 = 0.003;
const PRESSURE_LAND_S: f64 = 0.0005;
const PRESSURE_LIFT_S: f64 = 0.003;
const MUTE_TAU_S: f64 = 0.005;
const TAKE_NOTCH_S: f64 = 0.004;
const TAP_S: f64 = 0.0015;
const PULL_S: f64 = 0.012;
const LET_GO_S: f64 = 0.0004;
const SNAP_S: f64 = 0.5;
const PLUCK_HOLD: f64 = 6.0;
/// [`Hand::own`] of the string the bow is on.
const OWN_BOW: u32 = u32::MAX;
/// Time a plucked string is the pluck's, s: long enough for the note to
/// have rung out.
const PLUCK_RING_S: f64 = 6.0;
/// Time a string the player has let go takes to come down to listening, s.
const LET_GO_NOTCH_S: f64 = 0.5;
const VIBRATO_DELAY_S: f64 = 0.065;
const VIBRATO_SWELL_S: f64 = 0.26;
const DRIFT_HZ: f64 = 1.0;
const DRIFT_INTONATION_HZ: f64 = 0.35;
const DRIFT_VIB_DEPTH_HZ: f64 = 0.45;
const FOLLOW_ACCEL: f64 = 20.0;
const ATTACK_LIMIT: f64 = 60.0;
const FORCE_TAU_S: f64 = 0.008;
const LOW_FORCE_TAU_S: f64 = 0.022;
const BETA_TAU_S: f64 = 0.03;
const LIFT_TAU_S: f64 = 0.010;
const CROSSING_S: f64 = 0.035;
/// Where in the force wedge the airy and the pressed colours sit; the
/// ordinary one sits where the dynamic puts it ([`Bowing::depth`]), and the
/// colours between lie on the two straight lines through the three.
const FORCE_DEPTH: (f64, f64) = (0.06, 0.88);
/// Time the bow of a legato, a detache and a marcato stroke takes to reach
/// its speed where the string lets it, s.
const ATTACK_RISE_S: (f64, f64, f64) = (0.045, 0.035, 0.025);
/// Periods from the first slip to regular slipping that the fastest clean
/// attack takes: what sets how fast the bow may gather speed under a force.
/// Picked from the share of notes that let go once a period inside 150 ms,
/// over three octaves of each family from pianissimo to fortissimo.
const ATTACK_PERIODS: f64 = 7.0;
/// Slowest the bow ever gathers speed, m/s^2.
const ATTACK_FLOOR: f64 = 0.3;
/// Marcato: decoupled speed swell (sustained acoustic accent peak) and shorter
/// pressure bite (clean Schelleng headroom without choking), s.
const MARCATO_SWELL: f64 = 1.72;
const MARCATO_SWELL_S: f64 = 0.135;
const MARCATO_PRESS: f64 = 0.38;
const MARCATO_PRESS_S: f64 = 0.045;
const DETACHE_SWELL: f64 = 0.25;
const DETACHE_PRESS: f64 = 0.1;
const DETACHE_S: f64 = 0.05;
const REFLEX_TAU_S: f64 = 0.03;
const REFLEX_SLEW_PER_S: f64 = 4.0;
const REFLEX_DEPTH: f64 = 0.7;

impl State for PlayerInstrument {
    const SIZE: usize = 0;

    fn bytes(&self) -> usize {
        8 + 8
            + self.rosin.bytes()
            + self.strings.bytes()
            + self.bridge.bytes()
            + self.decimator.bytes()
            + self.corpus.bytes()
            + Performer::SIZE
            + self.hands.bytes()
            + self.drives.bytes()
            + self.targets.bytes()
            + self.rates.bytes()
            + self.diagnostics.bytes()
    }

    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_u64(self.identity())?;
        w.write_f64(self.performer.open_detune_cents)?;
        self.rosin.encode(w)?;
        self.strings.encode(w)?;
        self.bridge.encode(w)?;
        self.decimator.encode(w)?;
        self.corpus.encode(w)?;
        self.performer.encode(w)?;
        self.hands.encode(w)?;
        self.drives.encode(w)?;
        self.targets.encode(w)?;
        self.rates.encode(w)?;
        self.diagnostics.encode(w)?;
        Ok(())
    }

    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        if r.read_u64()? != self.identity() {
            return Err(SnapshotError::CorruptPayload);
        }
        let open_detune = r.read_f64()?;
        self.set_open_detune_cents(open_detune);
        self.rosin.decode(r)?;
        self.strings.decode(r)?;
        self.bridge.decode(r)?;
        self.decimator.decode(r)?;
        self.corpus.decode(r)?;
        self.performer.decode(r)?;
        self.hands.decode(r)?;
        self.drives.decode(r)?;
        self.targets.decode(r)?;
        self.rates.decode(r)?;
        for ((at, drive), rate) in self.pace.iter_mut().zip(&self.drives).zip(&self.rates) {
            *at = pace(drive, rate);
        }
        self.diagnostics.decode(r)?;
        self.bridge.restore(1e-3 * self.performer.mute_grams);
        Ok(())
    }
}

impl SnapshotBlob for PlayerInstrument {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.bytes()
    }

    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        let mut w = SnapshotWriter::new(dst);
        w.write_header(SNAPSHOT_MAGIC, super::CALIBRATION_VERSION, sample_rate)?;
        self.encode(&mut w)?;
        Ok(w.position())
    }

    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        let mut r = SnapshotReader::new(src);
        r.read_header(SNAPSHOT_MAGIC, super::CALIBRATION_VERSION, sample_rate)?;
        if src.len() != self.snapshot_byte_len() {
            return Err(SnapshotError::CorruptPayload);
        }
        self.decode(&mut r)
    }
}

impl PlayerInstrument {
    /// What a snapshot must have been taken from to be restored here.
    fn identity(&self) -> u64 {
        let c = &self.config;
        let mut stream = SeedStream::new(
            c.instrument_seed ^ c.player_seed.rotate_left(17),
            u64::from(c.sample_rate)
                ^ (u64::from(c.tier.index()) << 32)
                ^ (u64::from(c.friction.index()) << 36)
                ^ ((self.strings.len() as u64) << 40)
                ^ ((self.calibration.in_loop.len() as u64) << 44)
                ^ ((c.family as u64) << 52),
        );
        stream.next_u64()
    }
}

/// A section: up to sixteen players, each with an instrument and hands of
/// their own, summed. A player of a section is the same player alone: with
/// the others silent the section's output is that player's, bit for bit.
#[derive(Clone, Debug)]
pub struct StringInstrumentBank {
    players: Vec<PlayerInstrument>,
    playing: Vec<bool>,
    scratch: [Vec<f32>; 2],
}

const BANK_BLOCK: usize = 256;

impl StringInstrumentBank {
    /// The configuration of player `index` of the section `base` describes.
    /// Player 0 keeps the base's seeds.
    pub fn player_config(base: PlayerConfig, index: usize) -> PlayerConfig {
        if index == 0 {
            return base;
        }
        PlayerConfig {
            instrument_seed: SeedStream::new(base.instrument_seed, 100 + index as u64).next_u64()
                | 1,
            player_seed: SeedStream::new(base.player_seed, 200 + index as u64).next_u64() | 1,
            ..base
        }
    }

    /// A section of `players` (1 to 16) around `base`.
    pub fn new(base: PlayerConfig, players: usize) -> Self {
        let players = players.clamp(1, 16);
        Self {
            players: (0..players)
                .map(|k| PlayerInstrument::new(Self::player_config(base, k)))
                .collect(),
            playing: vec![true; players],
            scratch: [vec![0.0; BANK_BLOCK], vec![0.0; BANK_BLOCK]],
        }
    }

    pub fn len(&self) -> usize {
        self.players.len()
    }

    pub fn is_empty(&self) -> bool {
        self.players.is_empty()
    }

    pub fn player(&mut self, index: usize) -> &mut PlayerInstrument {
        &mut self.players[index]
    }

    pub fn players(&mut self) -> &mut [PlayerInstrument] {
        &mut self.players
    }

    pub fn players_slice(&self) -> &[PlayerInstrument] {
        &self.players
    }

    pub fn reset(&mut self) {
        for player in &mut self.players {
            player.reset();
        }
        self.playing.fill(true);
    }

    /// Seats (`true`) or sends out a player. A player who is out is not
    /// rendered and keeps their state.
    pub fn set_playing(&mut self, index: usize, playing: bool) {
        self.playing[index] = playing;
    }

    pub fn diagnostics(&self) -> Diagnostics {
        let mut total = Diagnostics::default();
        for player in &self.players {
            let d = player.diagnostics();
            total.residual_violations += d.residual_violations;
            total.fallback_activations += d.fallback_activations;
            total.non_finite_resets += d.non_finite_resets;
        }
        total
    }

    /// Renders the sum of the seated players.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let [scratch_l, scratch_r] = &mut self.scratch;
        for (left, right) in left
            .chunks_mut(BANK_BLOCK)
            .zip(right.chunks_mut(BANK_BLOCK))
        {
            let mut first = true;
            for (player, _) in self
                .players
                .iter_mut()
                .zip(&self.playing)
                .filter(|(_, on)| **on)
            {
                if first {
                    player.process(left, right);
                    first = false;
                } else {
                    let n = left.len();
                    player.process(&mut scratch_l[..n], &mut scratch_r[..n]);
                    for (out, x) in left.iter_mut().zip(&scratch_l[..n]) {
                        *out += x;
                    }
                    for (out, x) in right.iter_mut().zip(&scratch_r[..n]) {
                        *out += x;
                    }
                }
            }
            if first {
                left.fill(0.0);
                right.fill(0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stochastic_rosin_air_activates_on_bowing_and_stays_silent_on_pizz() {
        let mut cfg = PlayerConfig::new(StringFamily::Cello, QualityTier::Standard, 48_000);
        cfg.instrument_seed = 4;
        cfg.player_seed = 11;
        // Bowed note with rosin = 1.0 vs rosin = 0.0 must differ via stochastic air + roughness.
        let mut p_on = PlayerInstrument::new(cfg);
        p_on.set_roughness(1.0);
        p_on.bow_note(48.0, None);
        let mut l_on = vec![0.0f32; 12_000];
        let mut r_on = vec![0.0f32; 12_000];
        p_on.process(&mut l_on, &mut r_on);

        let mut p_off = PlayerInstrument::new(cfg);
        p_off.set_roughness(0.0);
        p_off.bow_note(48.0, None);
        let mut l_off = vec![0.0f32; 12_000];
        let mut r_off = vec![0.0f32; 12_000];
        p_off.process(&mut l_off, &mut r_off);

        let diff_rms = (l_on
            .iter()
            .zip(&l_off)
            .map(|(a, b)| f64::from(a - b).powi(2))
            .sum::<f64>()
            / l_on.len() as f64)
            .sqrt();
        assert!(
            diff_rms > 1e-4,
            "expected measurable rosin air difference, got {diff_rms}"
        );

        // Pizzicato with bow lifted must be bit-identical regardless of rosin setting.
        let mut z_on = PlayerInstrument::new(cfg);
        z_on.set_roughness(1.0);
        z_on.pluck_note(43.0, None, false);
        let mut zl_on = vec![0.0f32; 8_000];
        let mut zr_on = vec![0.0f32; 8_000];
        z_on.process(&mut zl_on, &mut zr_on);

        let mut z_off = PlayerInstrument::new(cfg);
        z_off.set_roughness(0.0);
        z_off.pluck_note(43.0, None, false);
        let mut zl_off = vec![0.0f32; 8_000];
        let mut zr_off = vec![0.0f32; 8_000];
        z_off.process(&mut zl_off, &mut zr_off);

        assert_eq!(zl_on, zl_off);
        assert_eq!(zr_on, zr_off);
    }

    fn run(p: &mut PlayerInstrument, frames: usize, block: usize) -> Vec<f32> {
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        for (l, r) in left.chunks_mut(block).zip(right.chunks_mut(block)) {
            p.process(l, r);
        }
        left.extend(right);
        left
    }

    /// Renders `frames` frames with a player who never sleeps and whose
    /// strings are never put to rest.
    fn run_uncut(p: &mut PlayerInstrument, frames: usize) -> Vec<[f32; 2]> {
        let mut out = Vec::with_capacity(frames);
        while out.len() < frames {
            p.performer.asleep = 0;
            let phase = (p.performer.ticks % p.interval as u64) as usize;
            if phase == 0 {
                p.control();
            }
            let n = (p.interval - phase).min(frames - out.len());
            let (mut l, mut r) = ([0.0f32; SPAN], [0.0f32; SPAN]);
            p.render(&mut l[..n], &mut r[..n]);
            out.extend(l[..n].iter().zip(&r[..n]).map(|(l, r)| [*l, *r]));
        }
        out
    }

    #[test]
    fn every_family_falls_asleep_whatever_the_blocks() {
        std::thread::scope(|scope| {
            for family in StringFamily::ALL {
                scope.spawn(move || {
                    let config = PlayerConfig::new(family, QualityTier::Monitor, 48_000);
                    let mut p = PlayerInstrument::new(config);
                    assert_eq!(p.performer.asleep, 1, "asleep before the first note");
                    let open = 69.0 + 12.0 * (p.strings[1].spec().f0_hz / 440.0).log2();
                    p.pluck_note(open, Some(1), true);
                    let mut cut_up = p.clone();
                    let block = REST_CHECK_TICKS as usize;
                    let mut whole = run(&mut p, block, block);
                    assert_eq!(p.performer.asleep, 0);
                    while p.performer.asleep == 0 {
                        whole.extend(run(&mut p, block, block));
                        assert!(whole.len() < 240 * 48_000, "{family:?} never slept");
                    }
                    whole.extend(run(&mut p, block, block));
                    assert!(whole[whole.len() - 2 * block..].iter().all(|x| *x == 0.0));
                    // Other blocks end the same sound at the same sample.
                    let chunks = || whole.chunks(2 * block);
                    let left = chunks().flat_map(|chunk| &chunk[..block]);
                    let right = chunks().flat_map(|chunk| &chunk[block..]);
                    let whole: Vec<f32> = left.chain(right).copied().collect();
                    assert!(
                        run(&mut cut_up, whole.len() / 2, 1_021) == whole,
                        "{family:?}"
                    );
                });
            }
        });
    }

    #[test]
    fn a_sleeping_player_plays_on_like_one_never_put_to_rest() {
        type Act = (&'static str, usize, bool, fn(&mut PlayerInstrument));
        let acts: [Act; 13] = [
            ("nothing yet", 5_000, true, |_| {}),
            ("a bow just landed", 3, false, |p| {
                p.bow_note(69.0, Some(2));
            }),
            ("its stroke", 14_000, false, |_| {}),
            ("its ringing", 28 * 48_000, true, |p| p.lift_bow()),
            ("a finger, a mute, vibrato", 9_000, true, |p| {
                p.set_mute_grams(2.0);
                p.damp_string(2, true);
                p.set_intent(MusicalIntent {
                    vibrato_depth: 20.0,
                    ..MusicalIntent::default()
                });
                p.retune_active_over(74.5, 4_000);
                let command = StringLeftHandCommand {
                    stop_ratio: 0.8,
                    finger_pressure: 1.0,
                    ..StringLeftHandCommand::default()
                };
                p.set_left_hand(1, command);
            }),
            ("the bow over the string", 1_000, true, |p| {
                p.set_raw_bow(Some(RawBowCommand {
                    speed_m_s: 0.2,
                    bow_point: 1.0,
                    ..RawBowCommand::default()
                }));
            }),
            ("the bow given back", 1_000, true, |p| p.set_raw_bow(None)),
            ("a rebow of nothing", 1_000, true, |p| p.rebow()),
            ("a stroke under that finger", 9_000, false, |p| {
                p.bow_note(66.0, Some(1));
            }),
            ("a slur", 9_000, false, |p| p.slur_to(67.0, None)),
            ("a pluck", 9_000, false, |p| p.pluck_note(71.0, None, false)),
            ("a thrown bow", 9_000, false, |p| {
                p.set_intent(MusicalIntent {
                    technique: Technique::Spiccato,
                    ..MusicalIntent::default()
                });
                p.bow_note(69.0, None);
            }),
            ("the bow on the string", 3_000, false, |p| {
                p.set_raw_bow(Some(RawBowCommand {
                    speed_m_s: 0.2,
                    force_n: 0.5,
                    bow_point: 1.0,
                    ..RawBowCommand::default()
                }));
            }),
        ];
        let compare = |tier: QualityTier| {
            let mut config = PlayerConfig::new(StringFamily::Violin, tier, 48_000);
            config.player_seed = 7;
            let mut sleeper = PlayerInstrument::new(config);
            // Filters of the bow's noise forget at rest, so there is none.
            sleeper.set_roughness(0.0);
            let mut spare = sleeper.clone();
            let mut uncut = sleeper.clone();
            let mut state = vec![0; sleeper.snapshot_byte_len()];
            for (what, frames, asleep, act) in acts {
                act(&mut sleeper);
                act(&mut uncut);
                // Every stretch goes on from a snapshot of the last one, in
                // a player who was doing something else.
                let (mut slept, mut left) = (Vec::new(), frames);
                while left > 0 {
                    let n = left.min(1_021);
                    let out = run(&mut sleeper, n, 37);
                    slept.extend(out[..n].iter().zip(&out[n..]).map(|(l, r)| [*l, *r]));
                    left -= n;
                    sleeper.write_snapshot(48_000, &mut state).unwrap();
                    std::mem::swap(&mut sleeper, &mut spare);
                    sleeper.read_snapshot(48_000, &state).unwrap();
                }
                assert_eq!(sleeper.performer.asleep == 1, asleep, "{tier:?} {what}");
                // Only what rings on under the limit may be missing.
                for (i, (a, b)) in slept.iter().zip(run_uncut(&mut uncut, frames)).enumerate() {
                    let off = (a[0] - b[0]).abs().max((a[1] - b[1]).abs());
                    assert!(off < 1e-28, "{tier:?} {what} {i}: {off:e}");
                }
            }
        };
        std::thread::scope(|scope| {
            for tier in [QualityTier::Monitor, QualityTier::Standard] {
                scope.spawn(move || compare(tier));
            }
        });
    }

    #[test]
    fn a_finger_that_moved_in_sleep_is_in_place_when_the_bow_lands() {
        let config = PlayerConfig::new(StringFamily::Violin, QualityTier::Monitor, 48_000);
        let mut sleeper = PlayerInstrument::new(config);
        let mut uncut = sleeper.clone();
        for p in [&mut sleeper, &mut uncut] {
            let command = StringLeftHandCommand {
                stop_ratio: 0.1,
                finger_pressure: 1.0,
                ..StringLeftHandCommand::default()
            };
            p.set_left_hand(3, command);
        }
        run(&mut sleeper, 5_003, 5_003);
        assert_eq!(sleeper.performer.asleep, 1);
        run_uncut(&mut uncut, 5_003);
        for p in [&mut sleeper, &mut uncut] {
            p.rest_raw_bow(RawBowCommand {
                speed_m_s: 0.2,
                force_n: 1.0,
                beta: 0.01,
                bow_point: 0.5,
                string_angle: 3.0,
                ..RawBowCommand::default()
            });
        }
        let out = run(&mut sleeper, 2_000, 2_000);
        assert_eq!(sleeper.performer.asleep, 0);
        for (i, x) in run_uncut(&mut uncut, 2_000).into_iter().enumerate() {
            assert!([out[i], out[2_000 + i]] == x, "sample {i}");
        }
    }
}
