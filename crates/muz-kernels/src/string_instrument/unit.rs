//! One unit a host drives: a section of one to sixteen players of one
//! family, set by a block of parameters, by ramped lanes and by typed
//! events.
//!
//! The unit owns nothing the players do not: it seats them, spreads them
//! across the stereo field, lets each come in a little off the others, and
//! turns a stroke's name into the calls of [`PlayerInstrument`] that play
//! it. Everything it does at render time works in place: events wait in
//! fixed queues and lanes are plain numbers.

use muz_rt::{SnapshotBlob, SnapshotError, SnapshotReader, SnapshotWriter};
pub use muz_types::StringHarmonic as Harmonic;
use muz_types::{StringConstraint, StringMuteState};

use super::calibration::SeedStream;
use super::friction::HairMode;
use super::player_instrument::{
    MAX_STRINGS, MusicalIntent, PlayerConfig, PlayerInstrument, RawBowCommand, ResolvedPose,
    StringInstrumentBank, StringLeftHandCommand, Technique,
};
use super::{Diagnostics, QualityTier, StringFamily};
use crate::state::State;

/// Most players a unit seats.
pub const MAX_PLAYERS: usize = 16;
/// Events one player can have waiting.
const QUEUE: usize = 32;
/// Frames between two looks at the lanes.
const GRID: usize = 64;

/// The parameters of a unit. `family`, `body_variant`, `tier`, `players`
/// and `seed` say which unit it is and are read when it is built; the rest
/// may change while it plays.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StringParamValues {
    /// 0 violin, 1 viola, 2 cello, 3 contrabass.
    pub family: u8,
    /// Which instrument of the family, 0 to 7; 0 is the nominal one.
    pub body_variant: u8,
    /// 0 Monitor, 1 Standard, 2 Hq.
    pub tier: u8,
    /// 1 to 16.
    pub players: u8,
    /// Whose hands: the players' own irregularities and where they sit.
    pub seed: u64,
    /// Mass of the mute that [`Mute::On`] clips on the bridge, up to 15 g;
    /// 0 is an ordinary mute.
    pub mute_grams: f32,
    /// Graininess of the rosined hair: 1 as calibrated, 0 perfectly even.
    pub rosin: f32,
    /// How much each player corrects bow force by feel, 0 to 1.
    pub reflex_assist: f32,
    /// How far across the stereo field the players sit, 0 to 1.
    pub ensemble_spread: f32,
    /// How far apart the players tune, cents.
    pub ensemble_detune: f32,
    /// How far apart the players come in, ms.
    pub ensemble_timing_ms: f32,
    pub gain_db: f32,
}

impl Default for StringParamValues {
    fn default() -> Self {
        Self {
            family: 0,
            body_variant: 0,
            tier: 1,
            players: 1,
            seed: 0,
            mute_grams: 0.0,
            rosin: 1.0,
            reflex_assist: 0.0,
            ensemble_spread: 0.5,
            ensemble_detune: 6.0,
            ensemble_timing_ms: 12.0,
            gain_db: 0.0,
        }
    }
}

impl StringParamValues {
    pub fn family(&self) -> StringFamily {
        StringFamily::ALL[usize::from(self.family).min(3)]
    }

    pub fn tier(&self) -> QualityTier {
        QualityTier::ALL[usize::from(self.tier).min(2)]
    }

    fn players(&self) -> usize {
        usize::from(self.players).clamp(1, MAX_PLAYERS)
    }

    /// Whether `other` describes the same unit: one that need not be built
    /// again to take `other`'s values.
    pub fn same_unit(&self, other: &Self) -> bool {
        self.family.min(3) == other.family.min(3)
            && self.body_variant.min(7) == other.body_variant.min(7)
            && self.tier.min(2) == other.tier.min(2)
            && self.players() == other.players()
            && self.seed == other.seed
    }
}

/// How a note is bowed or plucked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stroke {
    /// From the string, no accent; onto a sounding note it is slurred.
    Legato,
    /// A stroke to a note, with a small swell at its start.
    Detache,
    /// Bitten and released; the bow stays on the string.
    Martele,
    /// Bitten: pressed, released fast, then relaxed.
    Marcato,
    /// A short detache stroke that the bow leaves at once.
    Staccato,
    /// Thrown from the air and left to bounce off.
    Spiccato,
    /// The stick's own bounce at speed: one light throw a note.
    Sautille,
    /// One throw that bounces this many notes.
    Ricochet(u8),
    /// Several notes leant on in one bow.
    Loure,
    /// The note repeated in strokes at the unit's tremolo rate.
    TremoloMeasured,
    /// The note repeated as fast as the arm goes, never quite evenly.
    TremoloUnmeasured,
    /// Thrown with the wood of the stick.
    ColLegnoBattuto,
    /// Drawn with the wood of the stick.
    ColLegnoTratto,
    Pizzicato,
    /// Pulled up and let slap the fingerboard.
    SnapPizzicato,
    /// Plucked by the stopping hand: lighter.
    LeftHandPizzicato,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BowDir {
    Down,
    Up,
}

impl Stroke {
    pub(crate) fn is_plucked(self) -> bool {
        matches!(
            self,
            Self::Pizzicato | Self::SnapPizzicato | Self::LeftHandPizzicato
        )
    }

    pub(crate) fn shares_bow(self) -> bool {
        matches!(
            self,
            Self::Legato
                | Self::Detache
                | Self::Martele
                | Self::Marcato
                | Self::Loure
                | Self::TremoloMeasured
                | Self::TremoloUnmeasured
        )
    }

    fn technique(self, previous: Technique) -> Technique {
        match self {
            Self::Legato => Technique::Legato,
            Self::Detache
            | Self::Staccato
            | Self::Loure
            | Self::TremoloMeasured
            | Self::TremoloUnmeasured => Technique::Detache,
            Self::Martele | Self::Marcato => Technique::Marcato,
            Self::Spiccato | Self::Sautille | Self::Ricochet(_) => Technique::Spiccato,
            Self::ColLegnoBattuto => Technique::ColLegno,
            _ => previous,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mute {
    Off,
    On,
    Inherit,
}

/// What a host tells a unit to do, now.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StringEvent {
    NoteOn {
        midi: f64,
        stroke: Stroke,
    },
    /// Continues onto another pitch in the same bow stroke, sliding over
    /// `glide_frames` output frames (`0` = crisp fingered slur).
    SlurTo {
        midi: f64,
        glide_frames: u32,
    },
    /// Bends the sounding note to `midi`, the finger sliding there over
    /// `glide_frames` output frames at an even rate in cents (`0` = at once).
    Retune {
        midi: f64,
        glide_frames: u32,
    },
    /// Reverses the bow on the currently sounding note.
    Rebow,
    /// Sends the bow this way: a bow sounding a note the other way turns on
    /// the string, one already going this way keeps its course.
    TurnTo(BowDir),
    /// A finger of the stopping hand plucks `midi` on `string` (`None`
    /// leaves the string to the player) while the bow goes on with whatever
    /// it is doing. `dynamic` scales the player's dynamic lane for the pluck.
    LeftHandPluck {
        midi: f64,
        string: Option<u8>,
        dynamic: f64,
    },
    /// The bow leaves the string, or stops repeating; a plucked note rings.
    NoteOff,
    /// Direction of the next stroke that starts from rest.
    BowDir(BowDir),
    Harmonic(Harmonic),
    /// The string the next notes are played on, counted from the lowest;
    /// `None` leaves it to the players.
    StringConstraint(Option<u8>),
    Mute(Mute),
    /// Damps (`true`) or releases (`false`) a ringing string without bowing.
    DampString {
        string: u8,
        damp: bool,
    },
}

/// The lanes each player has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerLane {
    /// The six lanes of a bow held by the host ([`StringInstrumentUnit::hold_bow`]):
    /// speed along the bow, m/s, positive a down-bow.
    BowSpeed,
    /// Force toward the string, N.
    BowForce,
    /// Distance from the bridge over the open string's length.
    BowDistance,
    /// 0 with the hair flat on the string, 1 on its edge.
    BowTilt,
    /// Where along the hair the string is: 0 at the frog, 1 at the tip.
    BowPoint,
    /// Which string the bow leans on, counted from the lowest.
    BowAngle,
    /// 0 pianissimo to 1 fortissimo.
    Dynamic,
    /// 0 airy to 1 pressed.
    Color,
    /// 0 over the fingerboard, 0.5 ordinary, 1 at the bridge.
    Contact,
}

/// The lanes each string of each player has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringLane {
    /// The three lanes of a string fingered by the host
    /// ([`StringInstrumentUnit::hold_string`]): sounding length over the
    /// open length.
    StopRatio,
    /// 0 no finger, 1 a firm stop.
    FingerPressure,
    /// Where a second finger only touches, as a length ratio; 0 for none.
    TouchRatio,
    /// Peak vibrato of the notes bowed on this string, cents.
    VibratoDepth,
    /// Hz.
    VibratoRate,
    /// How far from pitch the notes begun on this string are played, cents.
    Tuning,
}

const PLAYER_LANES: usize = 9;
const STRING_LANES: usize = 6;

state! {
    pub(crate) struct ToneVibrato {
        // NaN leaves the physical string lane in charge.
        depth: f32,
        rate: f32,
        scale: f32,
    }
}
opaque_debug!(ToneVibrato);

const INHERIT_VIBRATO: ToneVibrato = ToneVibrato {
    depth: f32::NAN,
    rate: f32::NAN,
    scale: 1.0,
};

impl PlayerLane {
    fn index(self) -> usize {
        self as usize
    }
}

impl StringLane {
    fn index(self) -> usize {
        self as usize
    }
}

/// The string lanes of a player nobody has told anything.
fn resting_strings() -> [[Ramp; STRING_LANES]; MAX_STRINGS] {
    let default = MusicalIntent::default();
    let mut lanes = [Ramp::default(); STRING_LANES];
    lanes[StringLane::StopRatio.index()] = Ramp::at(1.0);
    lanes[StringLane::VibratoDepth.index()] = Ramp::at(f64::from(default.vibrato_depth));
    lanes[StringLane::VibratoRate.index()] = Ramp::at(f64::from(default.vibrato_rate));
    [lanes; MAX_STRINGS]
}

/// A number on its way to another in a straight line.
#[derive(Clone, Copy, Debug, Default)]
struct Ramp {
    value: f64,
    goal: f64,
    step: f64,
    left: u32,
}

impl Ramp {
    fn at(value: f64) -> Self {
        Self {
            value,
            goal: value,
            step: 0.0,
            left: 0,
        }
    }

    fn set(&mut self, goal: f64, frames: u32) {
        self.goal = goal;
        self.left = frames;
        if frames == 0 {
            self.value = goal;
            self.step = 0.0;
        } else {
            self.step = (goal - self.value) / f64::from(frames);
        }
    }

    /// The value `ahead` frames from now. It is counted back from the goal,
    /// so that it does not depend on the steps the ramp was advanced in.
    fn ahead(&self, ahead: u32) -> f64 {
        if self.left > ahead {
            self.goal - self.step * f64::from(self.left - ahead)
        } else {
            self.goal
        }
    }

    fn advance(&mut self, frames: u32) {
        self.value = self.ahead(frames);
        self.left = self.left.saturating_sub(frames);
    }
}

/// Something a player is to do at a frame.
#[derive(Clone, Copy, Debug)]
enum Act {
    Event(StringEvent),
    /// Another stroke of a tremolo.
    Turn,
    /// Another bounce of a ricochet; this many more to come after it.
    Bounce(u8),
    /// The bow leaves a short note.
    Leave,
    /// Staggered section free-bowing reversal on long sustained notes.
    FreeRebow,
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    at: u64,
    /// Which note the act belongs to: acts of a note that has ended are
    /// dropped.
    note: u32,
    act: Act,
}

/// What the note a player is on makes of that player's lanes. The lanes
/// keep what the host sent them to; a note shades them for as long as it
/// lasts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shading {
    /// Scales the dynamic lane: how hard this note was struck.
    pub dynamic: f64,
    /// Stands in for the color and the contact lane.
    pub color: Option<f64>,
    pub contact: Option<f64>,
    /// Stands in for the vibrato depth lane of every string, cents.
    pub vibrato_depth: Option<f64>,
    /// Scales the vibrato depth: 0 plays the note without.
    pub vibrato: f64,
}

impl Default for Shading {
    fn default() -> Self {
        Self {
            dynamic: 1.0,
            color: None,
            contact: None,
            vibrato_depth: None,
            vibrato: 1.0,
        }
    }
}

/// One player's place in the unit.
#[derive(Clone, Copy, Debug)]
struct Seat {
    lanes: [Ramp; PLAYER_LANES],
    strings: [[Ramp; STRING_LANES]; MAX_STRINGS],
    shading: Shading,
    /// Ramped dynamic shading so slurs and tied bow reversals never step-jump.
    shading_dynamic: Ramp,
    /// The host holds this player's bow.
    held: bool,
    queue: [Option<Pending>; QUEUE],
    technique: Technique,
    stroke: Stroke,
    note_gain: [f32; 2],
    dynamic_override: f32,
    tone_vibrato: [ToneVibrato; MAX_STRINGS],
    owned_bow: bool,
    active_harmonic: Harmonic,
    /// Counts the notes begun, so that what a note scheduled can tell
    /// whether it is still that note.
    note: u32,
    bowing: bool,
    harmonic: Harmonic,
    constraint: Option<u8>,
    /// 0 inherit `params.mute_grams`, 1 force off, 2 force on.
    mute_mode: u8,
    physical_mute: f32,
    tone_mute: f32,
    tone_mute_mode: u32,
    /// How far off the others this player comes in, as a share of the
    /// unit's timing spread, and tunes, as a share of its detune.
    late: f64,
    /// Per-onset jittered delay share (section seats `players > 1, seat > 0`).
    onset_late: f64,
    sharp: f64,
    /// Place across the stereo field, -1 left to 1 right.
    place: f64,
    /// Whether the active note leaves bow direction automatic (allowing
    /// staggered free-bowing on long section sustains).
    auto_bow_dir: bool,
    rng: u64,
}

/// Time a staccato note keeps the bow, s.
const STACCATO_S: f64 = 0.09;
/// Time from a ricochet's throw to its first bounce, s, and how much
/// sooner each bounce follows the last.
const RICOCHET_S: f64 = 0.11;
const RICOCHET_QUICKEN: f64 = 0.85;
/// Strokes a second of an unmeasured tremolo, and how unevenly they come.
const TREMOLO_HZ: f64 = 14.0;
const TREMOLO_UNEVEN: f64 = 0.25;
/// Staggered free-bowing interval range on long section sustains, s.
const FREE_REBOW_RANGE_S: (f64, f64) = (1.8, 3.2);
/// Default bridge mute mass per family (`violin`, `viola`, `cello`, `contrabass`), g.
const ORDINARY_MUTE_G: [f64; 4] = [1.8, 3.2, 10.0, 15.0];
/// How much softer the stopping hand plucks.
const LEFT_HAND_PLUCK: f32 = 0.6;
/// Force of a soft and of a loud stroke with the wood, as shares of the
/// force the open string's tension would take to hold it 1 mm aside at a
/// tenth of its length, and its speed, m/s.
const WOOD_FORCE: (f64, f64) = (0.4, 1.6);
const WOOD_SPEED: (f64, f64) = (0.08, 0.35);
const WOOD_BETA: f64 = 0.11;
/// Time the output gain takes to reach a new setting, s.
const GAIN_S: f64 = 0.02;

/// A section of players behind one set of parameters, lanes and events.
pub struct StringInstrumentUnit {
    params: StringParamValues,
    sample_rate: u32,
    bank: StringInstrumentBank,
    seats: [Seat; MAX_PLAYERS],
    /// The host fingers this string.
    fingered: [bool; MAX_STRINGS],
    tremolo_hz: f64,
    gain: Ramp,
    now: u64,
    scratch: [[f32; GRID]; 2],
}

impl std::fmt::Debug for StringInstrumentUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StringInstrumentUnit")
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

fn db_gain(db: f32) -> f64 {
    10f64.powf(f64::from(db) / 20.0)
}

impl StringInstrumentUnit {
    pub fn new(params: StringParamValues, sample_rate: u32) -> Self {
        let base = PlayerConfig {
            instrument_seed: u64::from(params.body_variant.min(7)),
            player_seed: params.seed,
            low_extension: params.family() == StringFamily::Contrabass,
            ..PlayerConfig::new(params.family(), params.tier(), sample_rate)
        };
        let players = params.players();
        let bank = StringInstrumentBank::new(base, players);
        let default = MusicalIntent::default();
        let mut lanes = [Ramp::default(); PLAYER_LANES];
        lanes[PlayerLane::BowDistance.index()] = Ramp::at(WOOD_BETA);
        lanes[PlayerLane::BowPoint.index()] = Ramp::at(0.5);
        lanes[PlayerLane::Dynamic.index()] = Ramp::at(f64::from(default.dynamic));
        lanes[PlayerLane::Color.index()] = Ramp::at(f64::from(default.color));
        lanes[PlayerLane::Contact.index()] = Ramp::at(f64::from(default.contact));
        let mut places = SeedStream::new(params.seed, 11);
        let seats = std::array::from_fn(|k| {
            // The first player sits in the middle, on the beat and in tune;
            // the others fan out to either side by turns.
            let side = if k % 2 == 1 { 1.0 } else { -1.0 };
            let rank = k.div_ceil(2) as f64 / (players / 2).max(1) as f64;
            let (late, sharp) = if k == 0 {
                (0.0, 0.0)
            } else {
                (places.unit(), places.bipolar())
            };
            Seat {
                lanes,
                strings: resting_strings(),
                shading: Shading::default(),
                shading_dynamic: Ramp::at(1.0),
                held: false,
                queue: [None; QUEUE],
                technique: Technique::Legato,
                stroke: Stroke::Legato,
                note_gain: [1.0; 2],
                dynamic_override: f32::NAN,
                tone_vibrato: [INHERIT_VIBRATO; MAX_STRINGS],
                owned_bow: false,
                active_harmonic: Harmonic::None,
                note: 0,
                bowing: false,
                harmonic: Harmonic::None,
                physical_mute: f32::NAN,
                tone_mute: f32::NAN,
                tone_mute_mode: 0,
                constraint: None,
                mute_mode: 0,
                late,
                onset_late: late,
                sharp,
                place: if k == 0 { 0.0 } else { side * rank },
                auto_bow_dir: true,
                rng: SeedStream::new(params.seed, 12 + k as u64).0,
            }
        });
        let mut unit = Self {
            params,
            sample_rate,
            bank,
            seats,
            fingered: [false; MAX_STRINGS],
            tremolo_hz: 12.0,
            gain: Ramp::at(db_gain(params.gain_db)),
            now: 0,
            scratch: [[0.0; GRID]; 2],
        };
        unit.settle();
        unit
    }

    pub fn params(&self) -> &StringParamValues {
        &self.params
    }

    /// Resets every player, lane, and pending queue in place with zero heap allocation.
    pub fn reset(&mut self) {
        self.bank.reset();
        let players = self.bank.len();
        let default = MusicalIntent::default();
        let mut lanes = [Ramp::default(); PLAYER_LANES];
        lanes[PlayerLane::BowDistance.index()] = Ramp::at(WOOD_BETA);
        lanes[PlayerLane::BowPoint.index()] = Ramp::at(0.5);
        lanes[PlayerLane::Dynamic.index()] = Ramp::at(f64::from(default.dynamic));
        lanes[PlayerLane::Color.index()] = Ramp::at(f64::from(default.color));
        lanes[PlayerLane::Contact.index()] = Ramp::at(f64::from(default.contact));
        let mut places = SeedStream::new(self.params.seed, 11);
        for (k, seat) in self.seats.iter_mut().enumerate() {
            let side = if k % 2 == 1 { 1.0 } else { -1.0 };
            let rank = k.div_ceil(2) as f64 / (players / 2).max(1) as f64;
            let (late, sharp) = if k == 0 {
                (0.0, 0.0)
            } else {
                (places.unit(), places.bipolar())
            };
            *seat = Seat {
                lanes,
                strings: resting_strings(),
                shading: Shading::default(),
                shading_dynamic: Ramp::at(1.0),
                held: false,
                queue: [None; QUEUE],
                technique: Technique::Legato,
                stroke: Stroke::Legato,
                note_gain: [1.0; 2],
                dynamic_override: f32::NAN,
                tone_vibrato: [INHERIT_VIBRATO; MAX_STRINGS],
                owned_bow: false,
                active_harmonic: Harmonic::None,
                note: 0,
                bowing: false,
                harmonic: Harmonic::None,
                constraint: None,
                physical_mute: f32::NAN,
                tone_mute: f32::NAN,
                tone_mute_mode: 0,
                mute_mode: 0,
                late,
                onset_late: late,
                sharp,
                place: if k == 0 { 0.0 } else { side * rank },
                auto_bow_dir: true,
                rng: SeedStream::new(self.params.seed, 12 + k as u64).0,
            };
        }
        self.fingered = [false; MAX_STRINGS];
        self.tremolo_hz = 12.0;
        self.gain = Ramp::at(db_gain(self.params.gain_db));
        self.now = 0;
        self.scratch = [[0.0; GRID]; 2];
        self.settle();
    }

    /// Mixes an onset seed into one player's RNG for deterministic per-onset variation.
    pub fn reseed_player(&mut self, player: usize, seed: u64) {
        if player < self.bank.len() {
            self.bank.player(player).mix_onset_seed(seed);
            self.seats[player].rng = SeedStream::new(self.seats[player].rng ^ seed, 9).0;
        }
    }

    /// Retunes one player's currently sounding string in place.
    pub fn retune_player(&mut self, player: usize, midi: f64) {
        if player < self.bank.len() {
            self.retune_bow(player, midi, 0);
        }
    }

    fn retune_bow(&mut self, player: usize, midi: f64, frames: u32) {
        let harmonic = self.seats[player].active_harmonic;
        let constraint =
            StringConstraint::Required(self.bank.players_slice()[player].bowed_pose().string as u8);
        if let Some(pose) = self.resolve(player, midi, 0.0, constraint, harmonic, 0, None, None) {
            self.bank.player(player).retune_pose(pose, frames);
        }
    }

    pub(crate) fn seat_delay_for(&self, seat: usize, onset_frame: u64) -> u64 {
        let spread =
            1e-3 * f64::from(self.params.ensemble_timing_ms.max(0.0)) * f64::from(self.sample_rate);
        let late = if self.bank.len() > 1 && seat > 0 {
            let mut s = SeedStream::new(
                self.params.seed ^ onset_frame.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                41 + seat as u64,
            );
            (self.seats[seat].late * (1.0 + 0.25 * s.bipolar())).clamp(0.0, 1.25)
        } else {
            self.seats[seat].late
        };
        (late * spread) as u64
    }

    pub(crate) fn player_lane_value(&self, player: usize, lane: PlayerLane) -> f64 {
        self.seats[player].lanes[lane.index()].value
    }

    pub(crate) fn is_pluck_ringing(&self, player: usize) -> bool {
        self.seats[player].stroke.is_plucked()
            && self.bank.players_slice()[player].has_ringing_pluck()
    }

    pub(crate) fn set_auto_bow(&mut self, player: usize, auto: bool) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            seat.auto_bow_dir = auto;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn resolve(
        &self,
        player: usize,
        midi: f64,
        tuning: f64,
        constraint: StringConstraint,
        harmonic: Harmonic,
        occupied: u8,
        beside: Option<usize>,
        stay: Option<usize>,
    ) -> Option<ResolvedPose> {
        let seat = &self.seats[player];
        let partial = f64::from(harmonic.partial());
        let natural = matches!(harmonic, Harmonic::Natural(_));
        let node = match harmonic {
            Harmonic::None => 0.0,
            Harmonic::Natural(_) => 1.0 / partial,
            Harmonic::Artificial(6) => 5.0 / 7.0,
            Harmonic::Artificial(_) => (partial - 1.0) / partial,
        };
        let vibrato = seat.intent(stay.unwrap_or(0)).vibrato_depth > 0.0;
        self.bank.players_slice()[player].resolve_pose(
            midi - 12.0 * partial.log2(),
            |s, open| {
                let detune = if open {
                    0.0
                } else {
                    f64::from(self.params.ensemble_detune) * seat.sharp
                };
                let cents = seat.strings[s][StringLane::Tuning.index()].value + detune;
                tuning + 0.01 * cents
            },
            node,
            partial,
            constraint,
            natural,
            vibrato,
            occupied,
            beside,
            stay,
        )
    }

    pub(crate) fn can_share_contact(
        &self,
        player: usize,
        a: ResolvedPose,
        b: ResolvedPose,
    ) -> bool {
        self.bank.players_slice()[player].can_share_contact(a, b)
    }

    pub(crate) fn set_tone_vibrato(&mut self, player: usize, string: usize, value: ToneVibrato) {
        let seat = &mut self.seats[player];
        seat.tone_vibrato[string] = value;
        let (depth, rate) = seat.vibrato(string);
        self.bank
            .player(player)
            .set_string_vibrato(string, depth, rate);
    }

    pub(crate) fn set_note_gain(&mut self, player: usize, gain: [f32; 2]) {
        self.seats[player].note_gain = gain;
    }

    pub(crate) fn set_note_mute(
        &mut self,
        player: usize,
        mute: StringMuteState,
        grams: Option<f32>,
    ) {
        let family = self.params.family();
        let seat = &mut self.seats[player];
        let mode = match mute {
            StringMuteState::Inherit => 0,
            StringMuteState::Off => 1,
            StringMuteState::On => 2,
        };
        let grams = grams.unwrap_or(f32::NAN);
        if seat.tone_mute.to_bits() != grams.to_bits() || seat.tone_mute_mode != mode {
            seat.tone_mute = grams;
            seat.tone_mute_mode = mode;
            self.bank
                .player(player)
                .set_mute_grams(seat.mute_mass(self.params.mute_grams, family));
        }
    }

    pub(crate) fn set_physical_mute(&mut self, player: usize, grams: f32) {
        let family = self.params.family();
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            seat.physical_mute = grams;
            self.bank
                .player(player)
                .set_mute_grams(seat.mute_mass(self.params.mute_grams, family));
        }
    }

    pub(crate) fn shade_native(
        &mut self,
        player: usize,
        shading: Shading,
        dynamic: f32,
        frames: Option<u32>,
    ) {
        self.seats[player].dynamic_override = dynamic;
        match frames {
            Some(frames) => self.shade_over(player, shading, frames),
            None => self.shade_continue(player, shading),
        }
    }

    pub(crate) fn natively_bowed_string(&self, player: usize) -> Option<usize> {
        self.seats[player]
            .bowing
            .then(|| self.bank.players_slice()[player].bowed_pose().string())
    }

    pub(crate) fn native_on(
        &mut self,
        player: usize,
        pose: ResolvedPose,
        stroke: Stroke,
        dynamic: f64,
    ) {
        if stroke == Stroke::LeftHandPizzicato {
            let lane = self.seats[player].lanes[PlayerLane::Dynamic.index()].value;
            self.bank.player(player).pluck_pose(
                pose,
                false,
                f64::from(LEFT_HAND_PLUCK) * (dynamic * lane).clamp(0.0, 1.0),
            );
        } else if !stroke.is_plucked() && self.seats[player].bowing {
            self.bank.player(player).join_pose(pose);
        } else {
            self.begin_pose(player, pose, stroke, true, false);
        }
    }

    pub(crate) fn native_glide(
        &mut self,
        player: usize,
        from: usize,
        pose: ResolvedPose,
        stroke: Stroke,
        glide_frames: u32,
        restart: bool,
    ) {
        if from != pose.string() {
            self.seats[player].tone_vibrato[from] = INHERIT_VIBRATO;
            self.bank.player(player).clear_touch(from);
        }
        if restart && !self.bank.players_slice()[player].bow_is_shared() {
            self.begin_pose(player, pose, stroke, true, false);
        } else {
            let primary = self.bank.players_slice()[player].bowed_pose().string() == from;
            if primary {
                self.reschedule_native(player, stroke);
                self.seats[player].bowing = true;
            }
            let instrument = self.bank.player(player);
            if primary {
                instrument.set_intent(self.seats[player].intent(pose.string()));
            }
            instrument.slide_pose(from, pose, glide_frames);
        }
    }

    /// Returns whether the other held string acquired the one bow arm.
    pub(crate) fn native_off(&mut self, player: usize, string: usize, stroke: Stroke) -> bool {
        self.seats[player].tone_vibrato[string] = INHERIT_VIBRATO;
        if stroke.is_plucked() {
            self.bank.player(player).clear_touch(string);
            return false;
        }
        let seat = &mut self.seats[player];
        let instrument = self.bank.player(player);
        let shared = instrument.bow_is_shared();
        let primary = instrument.bowed_pose().string() == string;
        if primary {
            seat.advance_note();
        }
        if !shared {
            seat.bowing = false;
            if seat.stroke == Stroke::ColLegnoTratto {
                instrument.set_raw_bow(None);
            }
        }
        instrument.leave_pose(string);
        shared && primary
    }

    pub(crate) fn reschedule_native(&mut self, player: usize, stroke: Stroke) {
        let players = self.bank.len();
        let seat = &mut self.seats[player];
        seat.advance_note();
        seat.stroke = stroke;
        seat.technique = stroke.technique(seat.technique);
        seat.schedule(self.now, f64::from(self.sample_rate), None, players);
    }

    /// Sends a player lane on every seated player to `value` over `ramp_frames`.
    pub fn set_all_player_lanes(&mut self, lane: PlayerLane, value: f64, ramp_frames: u32) {
        let idx = lane.index();
        for seat in &mut self.seats[..self.bank.len()] {
            seat.lanes[idx].set(value, ramp_frames);
        }
    }

    /// Sends a string lane on every string of every player to `value` over
    /// `ramp_frames`.
    pub fn set_all_string_lanes(&mut self, lane: StringLane, value: f64, ramp_frames: u32) {
        for player in 0..self.bank.len() {
            self.set_player_string_lanes(player, lane, value, ramp_frames);
        }
    }

    /// Sends a string lane on every string of `player` to `value` over
    /// `ramp_frames`.
    pub fn set_player_string_lanes(
        &mut self,
        player: usize,
        lane: StringLane,
        value: f64,
        ramp_frames: u32,
    ) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            for lanes in &mut seat.strings {
                lanes[lane.index()].set(value, ramp_frames);
            }
        }
    }

    /// Sends a lane of `string` of `player` to `value` over `ramp_frames`.
    pub fn set_player_string_lane(
        &mut self,
        player: usize,
        string: usize,
        lane: StringLane,
        value: f64,
        ramp_frames: u32,
    ) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player)
            && let Some(lanes) = seat.strings.get_mut(string)
        {
            lanes[lane.index()].set(value, ramp_frames);
        }
    }

    /// What the note `player` is on makes of the player's lanes, from now
    /// until it is told otherwise.
    pub fn shade(&mut self, player: usize, shading: Shading) {
        self.shade_over(player, shading, 0);
    }

    /// Shades `player`'s lanes, ramping `shading.dynamic` linearly over
    /// `dynamic_ramp_frames` frames (`0` snaps immediately on fresh attacks).
    pub fn shade_over(&mut self, player: usize, shading: Shading, dynamic_ramp_frames: u32) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            seat.shading = shading;
            seat.shading_dynamic
                .set(shading.dynamic, dynamic_ramp_frames);
        }
    }

    /// Updates `player`'s shading from continuous lane ramps without snapping
    /// an in-flight dynamic transition ramp.
    pub fn shade_continue(&mut self, player: usize, shading: Shading) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            seat.shading = shading;
            let left = seat.shading_dynamic.left;
            seat.shading_dynamic.set(shading.dynamic, left);
        }
    }

    pub fn players(&self) -> usize {
        self.bank.len()
    }

    pub fn diagnostics(&self) -> Diagnostics {
        self.bank.diagnostics()
    }

    /// The player in seat `index`, for meters and for tests.
    pub fn player(&mut self, index: usize) -> &mut PlayerInstrument {
        self.bank.player(index)
    }

    /// Takes the values of `params` that may change while the unit plays.
    /// Returns whether that was all of them: `false` asks for a new unit
    /// ([`StringParamValues::same_unit`]).
    pub fn set_params(&mut self, params: StringParamValues) -> bool {
        let same = self.params.same_unit(&params);
        let kept = self.params;
        self.params = StringParamValues {
            family: kept.family,
            body_variant: kept.body_variant,
            tier: kept.tier,
            players: kept.players,
            seed: kept.seed,
            ..params
        };
        let gain = db_gain(params.gain_db);
        if gain != self.gain.goal {
            let frames = (GAIN_S * f64::from(self.sample_rate)) as u32;
            self.gain.set(gain, frames);
        }
        self.settle();
        same
    }

    /// Strokes a second of a measured tremolo.
    pub fn set_tremolo_rate(&mut self, hz: f64) {
        self.tremolo_hz = hz.clamp(1.0, 30.0);
    }

    fn settle(&mut self) {
        let rosin = f64::from(self.params.rosin.max(0.0));
        let reflex = self.params.reflex_assist;
        let family = self.params.family();
        let players = self.bank.len();
        let detune = f64::from(self.params.ensemble_detune.max(0.0));
        let section_intonation =
            (players > 1 && detune > 0.0).then(|| (2.0 + 0.25 * detune).clamp(2.0, 3.5));
        for (player, seat) in self.bank.players().iter_mut().zip(&self.seats) {
            player.set_mute_grams(seat.mute_mass(self.params.mute_grams, family));
            player.set_roughness(rosin);
            player.set_humanize(if rosin == 0.0 { 0.0 } else { 1.0 });
            player.set_reflex_assist(reflex);
            player.set_open_detune_cents(0.20 * detune * seat.sharp);
            if let Some(cents) = section_intonation {
                player.set_intonation_drift_cents(cents);
            }
        }
    }

    /// Sends a player lane of `player` to `value` over `ramp_frames`.
    pub fn set_player_lane(
        &mut self,
        player: usize,
        lane: PlayerLane,
        value: f64,
        ramp_frames: u32,
    ) {
        if let Some(seat) = self.seats[..self.bank.len()].get_mut(player) {
            seat.lanes[lane.index()].set(value, ramp_frames);
        }
    }

    /// Sends a lane of `string` of every player to `value` over
    /// `ramp_frames`.
    pub fn set_string_lane(
        &mut self,
        string: usize,
        lane: StringLane,
        value: f64,
        ramp_frames: u32,
    ) {
        for player in 0..self.bank.len() {
            self.set_player_string_lane(player, string, lane, value, ramp_frames);
        }
    }

    /// Gives `player`'s bow to the host's six bow lanes (`true`) or back to
    /// the player.
    pub fn hold_bow(&mut self, player: usize, held: bool) {
        let players = self.bank.len();
        if let Some(seat) = self.seats[..players].get_mut(player) {
            if seat.held && !held {
                self.bank.player(player).set_raw_bow(None);
            }
            seat.held = held;
            seat.bowing = false;
        }
    }

    /// Gives the fingering of `string` to the host's three hand lanes
    /// (`true`) or back to the players.
    pub fn hold_string(&mut self, string: usize, held: bool) {
        if let Some(flag) = self.fingered.get_mut(string) {
            *flag = held;
        }
    }

    /// Tells every player to do `event`, each when their turn comes.
    pub fn dispatch(&mut self, event: StringEvent) {
        for player in 0..self.bank.len() {
            self.dispatch_to(player, event);
        }
    }

    /// Tells one player to do `event`. A player whose queue is full misses
    /// it.
    pub fn dispatch_to(&mut self, player: usize, event: StringEvent) {
        let players = self.bank.len();
        if player >= players {
            return;
        }
        let spread =
            1e-3 * f64::from(self.params.ensemble_timing_ms.max(0.0)) * f64::from(self.sample_rate);
        let seat = &mut self.seats[player];
        if players > 1 && player > 0 && matches!(event, StringEvent::NoteOn { .. }) {
            let mut s = SeedStream(seat.rng);
            seat.onset_late = (seat.late * (1.0 + 0.25 * s.bipolar())).clamp(0.0, 1.25);
            seat.rng = s.0;
        }
        let at = self.now + (seat.onset_late * spread) as u64;
        seat.push(Pending {
            at,
            note: seat.note,
            act: Act::Event(event),
        });
    }

    /// Renders the players, mixed.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let frames = left.len().min(right.len());
        let players = self.bank.len();
        let mut done = 0;
        while done < frames {
            if self.now.is_multiple_of(GRID as u64) {
                self.look();
            }
            // Up to the next look at the lanes, or to the next thing a
            // player has to do.
            let mut n = (frames - done).min(GRID - (self.now % GRID as u64) as usize);
            for player in 0..players {
                while let Some(pending) = self.seats[player].take_due(self.now) {
                    self.act(player, pending);
                }
                if let Some(next) = self.seats[player].next_at() {
                    n = n.min((next - self.now) as usize);
                }
            }
            let (out_l, out_r) = (&mut left[done..done + n], &mut right[done..done + n]);
            out_l.fill(0.0);
            out_r.fill(0.0);
            let spread = f64::from(self.params.ensemble_spread.clamp(0.0, 1.0));
            let [scratch_l, scratch_r] = &mut self.scratch;
            for (player, seat) in self.bank.players().iter_mut().zip(&self.seats) {
                player.process(&mut scratch_l[..n], &mut scratch_r[..n]);
                let turn = std::f64::consts::FRAC_PI_4 * seat.place * spread;
                if turn == 0.0 && seat.note_gain == [1.0; 2] {
                    for (out, x) in out_l.iter_mut().zip(&scratch_l[..n]) {
                        *out += x;
                    }
                    for (out, x) in out_r.iter_mut().zip(&scratch_r[..n]) {
                        *out += x;
                    }
                } else {
                    let (sin, cos) = (std::f64::consts::FRAC_PI_4 + turn).sin_cos();
                    let pan_l = std::f64::consts::SQRT_2 * cos * f64::from(seat.note_gain[0]);
                    let pan_r = std::f64::consts::SQRT_2 * sin * f64::from(seat.note_gain[1]);
                    for (out, x) in out_l.iter_mut().zip(&scratch_l[..n]) {
                        *out += (pan_l * f64::from(*x)) as f32;
                    }
                    for (out, x) in out_r.iter_mut().zip(&scratch_r[..n]) {
                        *out += (pan_r * f64::from(*x)) as f32;
                    }
                }
            }
            // The gain moves at every sample, wherever the spans fall.
            if self.gain.left > 0 || self.gain.value != 1.0 {
                for (i, (l, r)) in out_l.iter_mut().zip(out_r.iter_mut()).enumerate() {
                    let gain = self.gain.ahead(i as u32);
                    *l = (gain * f64::from(*l)) as f32;
                    *r = (gain * f64::from(*r)) as f32;
                }
            }
            for seat in &mut self.seats[..players] {
                for lane in &mut seat.lanes {
                    lane.advance(n as u32);
                }
                for lane in seat.strings.iter_mut().flatten() {
                    lane.advance(n as u32);
                }
                seat.shading_dynamic.advance(n as u32);
            }
            self.gain.advance(n as u32);
            self.now += n as u64;
            done += n;
        }
    }

    /// Hands the lanes' present values to the players.
    fn look(&mut self) {
        let strings = self.bank.player(0).string_count();
        for player in 0..self.bank.len() {
            let seat = &self.seats[player];
            let lane = |l: PlayerLane| seat.lanes[l.index()].value;
            let instrument = self.bank.player(player);
            for s in 0..strings {
                if self.fingered[s] {
                    let at = |l: StringLane| seat.strings[s][l.index()].value;
                    instrument.set_left_hand(
                        s,
                        StringLeftHandCommand {
                            stop_ratio: at(StringLane::StopRatio).clamp(0.05, 1.0),
                            finger_pressure: at(StringLane::FingerPressure).clamp(0.0, 1.0),
                            touch_ratio: at(StringLane::TouchRatio).clamp(0.0, 1.0),
                            pluck: None,
                        },
                    );
                }
            }
            if seat.held {
                instrument.set_raw_bow(Some(RawBowCommand {
                    speed_m_s: lane(PlayerLane::BowSpeed),
                    force_n: lane(PlayerLane::BowForce),
                    beta: lane(PlayerLane::BowDistance).clamp(0.01, 0.5),
                    tilt: lane(PlayerLane::BowTilt).clamp(0.0, 1.0),
                    bow_point: lane(PlayerLane::BowPoint).clamp(0.0, 1.0),
                    string_angle: lane(PlayerLane::BowAngle).clamp(0.0, (strings - 1) as f64),
                    hair_mode: if seat.stroke == Stroke::ColLegnoTratto {
                        HairMode::ColLegno
                    } else {
                        HairMode::Hair
                    },
                    ..RawBowCommand::default()
                }));
                continue;
            }
            let bowed = instrument.bowed_pose().string();
            instrument.set_intent(seat.intent(bowed));
            if seat.owned_bow {
                for s in 0..strings {
                    let (depth, rate) = seat.vibrato(s);
                    instrument.set_string_vibrato(s, depth, rate);
                }
            }
        }
    }

    fn act(&mut self, player: usize, pending: Pending) {
        let rate = f64::from(self.sample_rate);
        let now = self.now;
        match pending.act {
            Act::Event(StringEvent::NoteOn { midi, stroke }) => self.begin(player, midi, stroke),
            Act::Event(StringEvent::SlurTo { midi, glide_frames }) => {
                let seat = &self.seats[player];
                let from = self.bank.players_slice()[player].bowed_pose().string();
                let constraint = seat
                    .constraint
                    .map_or(StringConstraint::Auto, StringConstraint::Required);
                let harmonic = seat.harmonic;
                if let Some(pose) =
                    self.resolve(player, midi, 0.0, constraint, harmonic, 0, None, Some(from))
                {
                    let seat = &mut self.seats[player];
                    seat.bowing = true;
                    seat.active_harmonic = harmonic;
                    let instrument = self.bank.player(player);
                    instrument.set_intent(seat.intent(pose.string()));
                    instrument.slide_pose(from, pose, glide_frames);
                    let (depth, rate) = seat.vibrato(pose.string());
                    instrument.set_string_vibrato(pose.string(), depth, rate);
                }
            }
            Act::Event(StringEvent::Retune { midi, glide_frames }) => {
                self.retune_bow(player, midi, glide_frames)
            }
            Act::Event(StringEvent::Rebow) => {
                self.bank.player(player).rebow();
            }
            Act::Event(StringEvent::TurnTo(direction)) => {
                self.seats[player].auto_bow_dir = false;
                self.bank
                    .player(player)
                    .turn_bow_to(direction == BowDir::Down);
            }
            Act::Event(StringEvent::LeftHandPluck {
                midi,
                string,
                dynamic,
            }) => {
                self.left_hand_pluck(player, midi, string, dynamic);
            }
            Act::Event(StringEvent::NoteOff) => {
                let seat = &mut self.seats[player];
                seat.advance_note();
                seat.bowing = false;
                let instrument = self.bank.player(player);
                if seat.stroke == Stroke::ColLegnoTratto {
                    instrument.set_raw_bow(None);
                }
                instrument.leave_pose(instrument.bowed_pose().string());
            }
            Act::Event(StringEvent::BowDir(direction)) => {
                self.bank
                    .player(player)
                    .set_next_bow(direction == BowDir::Down);
            }
            Act::Event(StringEvent::Harmonic(harmonic)) => self.seats[player].harmonic = harmonic,
            Act::Event(StringEvent::StringConstraint(string)) => {
                self.seats[player].constraint = string
            }
            Act::Event(StringEvent::Mute(mute)) => {
                self.seats[player].mute_mode = match mute {
                    Mute::Inherit => 0,
                    Mute::Off => 1,
                    Mute::On => 2,
                };
                self.settle();
            }
            Act::Event(StringEvent::DampString { string, damp }) => {
                self.bank
                    .player(player)
                    .damp_string(usize::from(string), damp);
            }
            // What a note left waiting is dropped once the note is over.
            _ if pending.note != self.seats[player].note => {}
            Act::Turn => {
                let even = (rate / self.tremolo_hz) as u64;
                let seat = &mut self.seats[player];
                let wait = if seat.stroke == Stroke::TremoloUnmeasured {
                    let mut stream = SeedStream(seat.rng);
                    let uneven = 1.0 + TREMOLO_UNEVEN * stream.bipolar();
                    seat.rng = stream.0;
                    (uneven * rate / TREMOLO_HZ) as u64
                } else {
                    even
                };
                seat.push(Pending {
                    at: now + wait.max(1),
                    note: seat.note,
                    act: Act::Turn,
                });
                self.bank.player(player).rebow();
            }
            Act::Bounce(more) => {
                let seat = &mut self.seats[player];
                if more > 0 {
                    let wait =
                        RICOCHET_S * RICOCHET_QUICKEN.powi(i32::from(seat.bounces_done(more)));
                    seat.push(Pending {
                        at: now + (wait * rate) as u64,
                        note: seat.note,
                        act: Act::Bounce(more - 1),
                    });
                }
                let instrument = self.bank.player(player);
                instrument.bow_pose(instrument.bowed_pose());
            }
            Act::Leave => {
                self.seats[player].bowing = false;
                let instrument = self.bank.player(player);
                instrument.leave_pose(instrument.bowed_pose().string());
            }
            Act::FreeRebow => {
                let players = self.bank.len();
                let seat = &mut self.seats[player];
                if players >= 4
                    && seat.bowing
                    && seat.stroke == Stroke::Legato
                    && seat.auto_bow_dir
                    && !seat.held
                {
                    let mut stream = SeedStream(seat.rng);
                    let wait = FREE_REBOW_RANGE_S.0
                        + (FREE_REBOW_RANGE_S.1 - FREE_REBOW_RANGE_S.0) * stream.unit();
                    seat.rng = stream.0;
                    seat.push(Pending {
                        at: now + ((wait * rate) as u64).max(1),
                        note: seat.note,
                        act: Act::FreeRebow,
                    });
                    self.bank.player(player).rebow();
                }
            }
        }
    }

    /// A finger of the stopping hand plucks a note. Nothing the bow is
    /// doing changes: not its stroke, not what it has still to do, not the
    /// note it is on.
    fn left_hand_pluck(&mut self, player: usize, midi: f64, string: Option<u8>, dynamic: f64) {
        let seat = &self.seats[player];
        let occupied = if seat.bowing {
            1 << self.bank.players_slice()[player].bowed_pose().string
        } else {
            0
        };
        let constraint = string.map_or(StringConstraint::Auto, StringConstraint::Required);
        let lane = seat.lanes[PlayerLane::Dynamic.index()].value;
        if let Some(pose) = self.resolve(
            player,
            midi,
            0.0,
            constraint,
            Harmonic::None,
            occupied,
            None,
            None,
        ) {
            self.bank.player(player).pluck_pose(
                pose,
                false,
                f64::from(LEFT_HAND_PLUCK) * (lane * dynamic).clamp(0.0, 1.0),
            );
        }
    }

    /// Begins a note the way its stroke is played.
    fn begin(&mut self, player: usize, midi: f64, stroke: Stroke) {
        if stroke == Stroke::LeftHandPizzicato {
            let seat = &self.seats[player];
            return self.left_hand_pluck(player, midi, seat.constraint, seat.shading_dynamic.value);
        }
        let seat = &self.seats[player];
        let constraint = seat
            .constraint
            .map_or(StringConstraint::Auto, StringConstraint::Required);
        let harmonic = seat.harmonic;
        if let Some(pose) = self.resolve(player, midi, 0.0, constraint, harmonic, 0, None, None) {
            self.seats[player].active_harmonic = harmonic;
            self.begin_pose(player, pose, stroke, false, true);
        }
    }

    fn begin_pose(
        &mut self,
        player: usize,
        pose: ResolvedPose,
        stroke: Stroke,
        owned: bool,
        slur: bool,
    ) {
        let rate = f64::from(self.sample_rate);
        let now = self.now;
        let players = self.bank.len();
        let measured_hz = (!owned).then_some(self.tremolo_hz);
        let seat = &mut self.seats[player];
        let instrument = self.bank.player(player);
        let was_bowing = seat.bowing;
        if seat.stroke == Stroke::ColLegnoTratto && was_bowing {
            instrument.set_raw_bow(None);
        }
        seat.advance_note();
        seat.stroke = stroke;
        seat.technique = stroke.technique(seat.technique);
        seat.owned_bow = owned;
        let s = pose.string();
        // The technique has to be the player's before the stroke begins.
        let intent = seat.intent(s);
        let dynamic = f64::from(intent.dynamic).clamp(0.0, 1.0);
        instrument.set_intent(intent);
        if stroke.is_plucked() {
            if was_bowing {
                instrument.leave_pose(instrument.bowed_pose().string());
            }
            seat.bowing = false;
            instrument.pluck_pose(pose, stroke == Stroke::SnapPizzicato, dynamic);
            return;
        }
        seat.bowing = true;
        match stroke {
            Stroke::ColLegnoTratto => {
                instrument.stop_wood_pose(pose);
                let spec = instrument.calibration().strings[s];
                let newton = 1e-3 * spec.tension_n / (0.1 * 0.9 * spec.length_m);
                instrument.rest_raw_bow(RawBowCommand {
                    speed_m_s: WOOD_SPEED.0 + (WOOD_SPEED.1 - WOOD_SPEED.0) * dynamic,
                    force_n: newton * (WOOD_FORCE.0 + (WOOD_FORCE.1 - WOOD_FORCE.0) * dynamic),
                    beta: WOOD_BETA,
                    string_angle: s as f64,
                    hair_mode: HairMode::ColLegno,
                    ..RawBowCommand::default()
                });
            }
            Stroke::Legato | Stroke::Loure if was_bowing && slur => {
                instrument.slide_pose(instrument.bowed_pose().string(), pose, 0);
            }
            _ => instrument.bow_pose(pose),
        }
        let (depth, vibrato_rate) = seat.vibrato(s);
        instrument.set_string_vibrato(s, depth, vibrato_rate);
        seat.schedule(now, rate, measured_hz, players);
    }
}

impl Seat {
    /// What the player is to make of a note on `string`: the lanes, as the
    /// note the player is on shades them.
    fn intent(&self, string: usize) -> MusicalIntent {
        let lane = |l: PlayerLane| self.lanes[l.index()].value;
        let (vibrato_depth, vibrato_rate) = self.vibrato(string);
        let shade = &self.shading;
        MusicalIntent {
            dynamic: ((if self.dynamic_override.is_nan() {
                lane(PlayerLane::Dynamic)
            } else {
                f64::from(self.dynamic_override)
            }) * self.shading_dynamic.value) as f32,
            color: shade.color.unwrap_or(lane(PlayerLane::Color)) as f32,
            contact: shade.contact.unwrap_or(lane(PlayerLane::Contact)) as f32,
            technique: self.technique,
            vibrato_depth,
            vibrato_rate,
        }
    }

    fn mute_mass(&self, base: f32, family: StringFamily) -> f64 {
        let asked = if !self.tone_mute.is_nan() {
            self.tone_mute
        } else if !self.physical_mute.is_nan() {
            self.physical_mute
        } else {
            base.clamp(0.0, 15.0)
        };
        let mode = if self.tone_mute_mode != 0 {
            self.tone_mute_mode
        } else {
            u32::from(self.mute_mode)
        };
        let family_idx = match family {
            StringFamily::Violin => 0,
            StringFamily::Viola => 1,
            StringFamily::Cello => 2,
            StringFamily::Contrabass => 3,
        };
        match mode {
            1 => 0.0,
            2 if asked == 0.0 => ORDINARY_MUTE_G[family_idx],
            _ => f64::from(asked),
        }
    }

    fn vibrato(&self, string: usize) -> (f32, f32) {
        let at = |l: StringLane| self.strings[string][l.index()].value as f32;
        if self.owned_bow {
            let v = self.tone_vibrato[string];
            (
                (if v.depth.is_nan() {
                    at(StringLane::VibratoDepth)
                } else {
                    v.depth
                }) * v.scale,
                if v.rate.is_nan() {
                    at(StringLane::VibratoRate)
                } else {
                    v.rate
                },
            )
        } else {
            (
                (self
                    .shading
                    .vibrato_depth
                    .unwrap_or(f64::from(at(StringLane::VibratoDepth)))
                    * self.shading.vibrato) as f32,
                at(StringLane::VibratoRate),
            )
        }
    }

    fn advance_note(&mut self) {
        self.note = self.note.wrapping_add(1);
        // Scheduled bow actions are leases on the old stroke, not host commands.
        let mut keep = 0;
        for i in 0..QUEUE {
            let pending = self.queue[i].take();
            if pending.is_some_and(|p| matches!(p.act, Act::Event(_))) {
                self.queue[keep] = pending;
                keep += 1;
            }
        }
    }

    fn schedule(&mut self, now: u64, rate: f64, measured_hz: Option<f64>, players: usize) {
        let (delay, act) = match self.stroke {
            Stroke::Staccato => (STACCATO_S, Act::Leave),
            Stroke::Ricochet(bounces) if bounces > 1 => {
                (RICOCHET_S, Act::Bounce(bounces.min(12) - 2))
            }
            Stroke::TremoloMeasured => {
                let Some(hz) = measured_hz else { return };
                (1.0 / hz, Act::Turn)
            }
            Stroke::TremoloUnmeasured => (1.0 / TREMOLO_HZ, Act::Turn),
            Stroke::Legato if players >= 4 && self.auto_bow_dir => {
                let mut stream = SeedStream(self.rng);
                let delay = FREE_REBOW_RANGE_S.0
                    + (FREE_REBOW_RANGE_S.1 - FREE_REBOW_RANGE_S.0) * stream.unit();
                self.rng = stream.0;
                (delay, Act::FreeRebow)
            }
            _ => return,
        };
        let at = now + ((delay * rate) as u64).max(1);
        self.push(Pending {
            at,
            note: self.note,
            act,
        });
    }

    fn push(&mut self, pending: Pending) {
        if let Some(slot) = self.queue.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(pending);
        }
    }

    /// The earliest act due by `now`; acts due together come out in the
    /// order they went in.
    fn take_due(&mut self, now: u64) -> Option<Pending> {
        let mut first: Option<usize> = None;
        for (i, slot) in self.queue.iter().enumerate() {
            if let Some(p) = slot
                && p.at <= now
                && first.is_none_or(|f| p.at < self.queue[f].map_or(u64::MAX, |q| q.at))
            {
                first = Some(i);
            }
        }
        let taken = self.queue[first?].take();
        // Close the gap, so that the queue stays in the order of arrival.
        let from = first?;
        self.queue[from..].rotate_left(1);
        taken
    }

    fn next_at(&self) -> Option<u64> {
        self.queue.iter().flatten().map(|p| p.at).min()
    }

    /// How many bounces of the ricochet now sounding came before the one
    /// with `more` to follow it.
    fn bounces_done(&self, more: u8) -> u8 {
        match self.stroke {
            Stroke::Ricochet(bounces) => bounces.min(12).saturating_sub(more + 1),
            _ => 0,
        }
    }
}

const UNIT_SNAPSHOT_MAGIC: u32 = 0x5355_4E54;
const UNIT_SNAPSHOT_VERSION: u16 = 4;

fn encode_stroke(s: Stroke) -> u32 {
    match s {
        Stroke::Legato => 0,
        Stroke::Detache => 1,
        Stroke::Martele => 2,
        Stroke::Marcato => 3,
        Stroke::Staccato => 4,
        Stroke::Spiccato => 5,
        Stroke::Sautille => 6,
        Stroke::Ricochet(n) => 0x100 | u32::from(n),
        Stroke::Loure => 7,
        Stroke::TremoloMeasured => 8,
        Stroke::TremoloUnmeasured => 9,
        Stroke::ColLegnoBattuto => 10,
        Stroke::ColLegnoTratto => 11,
        Stroke::Pizzicato => 12,
        Stroke::SnapPizzicato => 13,
        Stroke::LeftHandPizzicato => 14,
    }
}

fn decode_stroke(v: u32) -> Result<Stroke, SnapshotError> {
    if (v & 0xFF00) == 0x100 {
        return Ok(Stroke::Ricochet((v & 0xFF) as u8));
    }
    Ok(match v {
        0 => Stroke::Legato,
        1 => Stroke::Detache,
        2 => Stroke::Martele,
        3 => Stroke::Marcato,
        4 => Stroke::Staccato,
        5 => Stroke::Spiccato,
        6 => Stroke::Sautille,
        7 => Stroke::Loure,
        8 => Stroke::TremoloMeasured,
        9 => Stroke::TremoloUnmeasured,
        10 => Stroke::ColLegnoBattuto,
        11 => Stroke::ColLegnoTratto,
        12 => Stroke::Pizzicato,
        13 => Stroke::SnapPizzicato,
        14 => Stroke::LeftHandPizzicato,
        _ => return Err(SnapshotError::CorruptPayload),
    })
}

fn encode_harmonic(h: Harmonic) -> u32 {
    match h {
        Harmonic::None => 0,
        Harmonic::Natural(n) => 0x100 | u32::from(n),
        Harmonic::Artificial(n) => 0x200 | u32::from(n),
    }
}

fn decode_harmonic(v: u32) -> Result<Harmonic, SnapshotError> {
    match v {
        0 => Ok(Harmonic::None),
        0x100..=0x1ff => Ok(Harmonic::Natural(v as u8)),
        0x200..=0x2ff => Ok(Harmonic::Artificial(v as u8)),
        _ => Err(SnapshotError::CorruptPayload),
    }
}

fn encode_technique(t: Technique) -> u32 {
    match t {
        Technique::Legato => 0,
        Technique::Detache => 1,
        Technique::Marcato => 2,
        Technique::Spiccato => 3,
        Technique::ColLegno => 4,
    }
}

fn decode_technique(v: u32) -> Result<Technique, SnapshotError> {
    Ok(match v {
        0 => Technique::Legato,
        1 => Technique::Detache,
        2 => Technique::Marcato,
        3 => Technique::Spiccato,
        4 => Technique::ColLegno,
        _ => return Err(SnapshotError::CorruptPayload),
    })
}

impl State for Ramp {
    const SIZE: usize = 8 + 8 + 8 + 4;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_f64(self.value)?;
        w.write_f64(self.goal)?;
        w.write_f64(self.step)?;
        w.write_u32(self.left)
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.value = r.read_f64()?;
        self.goal = r.read_f64()?;
        self.step = r.read_f64()?;
        self.left = r.read_u32()?;
        Ok(())
    }
}

/// Fixed-size encoding of `Option<Pending>`:
/// tag (u32) + at (u64) + note (u32) + arg0 (u32) + arg1 (f64) + arg2 (f64)
/// = 36 bytes.
impl State for Option<Pending> {
    const SIZE: usize = 4 + 8 + 4 + 4 + 8 + 8;
    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        match *self {
            None => {
                w.write_u32(0)?;
                w.write_u64(0)?;
                w.write_u32(0)?;
                w.write_u32(0)?;
                w.write_f64(0.0)?;
                w.write_f64(0.0)
            }
            Some(p) => {
                let (tag, arg0, arg1, arg2) = match p.act {
                    Act::Event(StringEvent::NoteOn { midi, stroke }) => {
                        (1, encode_stroke(stroke), midi, 0.0)
                    }
                    Act::Event(StringEvent::SlurTo { midi, glide_frames }) => {
                        (2, glide_frames, midi, 0.0)
                    }
                    Act::Event(StringEvent::Rebow) => (3, 0, 0.0, 0.0),
                    Act::Event(StringEvent::NoteOff) => (4, 0, 0.0, 0.0),
                    Act::Event(StringEvent::BowDir(d)) => {
                        (5, u32::from(d == BowDir::Down), 0.0, 0.0)
                    }
                    Act::Event(StringEvent::Harmonic(h)) => (6, encode_harmonic(h), 0.0, 0.0),
                    Act::Event(StringEvent::StringConstraint(s)) => {
                        (7, s.map_or(u32::MAX, u32::from), 0.0, 0.0)
                    }
                    Act::Event(StringEvent::Mute(m)) => {
                        let code = match m {
                            Mute::Inherit => 0,
                            Mute::Off => 1,
                            Mute::On => 2,
                        };
                        (8, code, 0.0, 0.0)
                    }
                    Act::Event(StringEvent::DampString { string, damp }) => {
                        (9, (u32::from(string) << 1) | u32::from(damp), 0.0, 0.0)
                    }
                    Act::Turn => (10, 0, 0.0, 0.0),
                    Act::Bounce(more) => (11, u32::from(more), 0.0, 0.0),
                    Act::Leave => (12, 0, 0.0, 0.0),
                    Act::Event(StringEvent::Retune { midi, glide_frames }) => {
                        (13, glide_frames, midi, 0.0)
                    }
                    Act::Event(StringEvent::TurnTo(d)) => {
                        (14, u32::from(d == BowDir::Down), 0.0, 0.0)
                    }
                    Act::Event(StringEvent::LeftHandPluck {
                        midi,
                        string,
                        dynamic,
                    }) => (15, string.map_or(u32::MAX, u32::from), midi, dynamic),
                    Act::FreeRebow => (16, 0, 0.0, 0.0),
                };
                w.write_u32(tag)?;
                w.write_u64(p.at)?;
                w.write_u32(p.note)?;
                w.write_u32(arg0)?;
                w.write_f64(arg1)?;
                w.write_f64(arg2)
            }
        }
    }
    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        let tag = r.read_u32()?;
        let at = r.read_u64()?;
        let note = r.read_u32()?;
        let arg0 = r.read_u32()?;
        let arg1 = r.read_f64()?;
        let arg2 = r.read_f64()?;
        *self = match tag {
            0 => None,
            1 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::NoteOn {
                    midi: arg1,
                    stroke: decode_stroke(arg0)?,
                }),
            }),
            2 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::SlurTo {
                    midi: arg1,
                    glide_frames: arg0,
                }),
            }),
            3 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::Rebow),
            }),
            4 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::NoteOff),
            }),
            5 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::BowDir(if arg0 != 0 {
                    BowDir::Down
                } else {
                    BowDir::Up
                })),
            }),
            6 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::Harmonic(decode_harmonic(arg0)?)),
            }),
            7 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::StringConstraint(if arg0 == u32::MAX {
                    None
                } else {
                    Some(arg0 as u8)
                })),
            }),
            8 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::Mute(match arg0 {
                    0 => Mute::Inherit,
                    1 => Mute::Off,
                    2 => Mute::On,
                    _ => return Err(SnapshotError::CorruptPayload),
                })),
            }),
            9 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::DampString {
                    string: (arg0 >> 1) as u8,
                    damp: (arg0 & 1) != 0,
                }),
            }),
            10 => Some(Pending {
                at,
                note,
                act: Act::Turn,
            }),
            11 => Some(Pending {
                at,
                note,
                act: Act::Bounce(arg0 as u8),
            }),
            12 => Some(Pending {
                at,
                note,
                act: Act::Leave,
            }),
            13 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::Retune {
                    midi: arg1,
                    glide_frames: arg0,
                }),
            }),
            14 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::TurnTo(if arg0 != 0 {
                    BowDir::Down
                } else {
                    BowDir::Up
                })),
            }),
            15 => Some(Pending {
                at,
                note,
                act: Act::Event(StringEvent::LeftHandPluck {
                    midi: arg1,
                    string: if arg0 == u32::MAX {
                        None
                    } else {
                        Some(arg0 as u8)
                    },
                    dynamic: arg2,
                }),
            }),
            16 => Some(Pending {
                at,
                note,
                act: Act::FreeRebow,
            }),
            _ => return Err(SnapshotError::CorruptPayload),
        };
        Ok(())
    }
}

/// A value that may be missing, as the number it is or as a quiet nothing.
fn encode_option(value: Option<f64>) -> f64 {
    value.unwrap_or(f64::NAN)
}

fn decode_option(value: f64) -> Option<f64> {
    (!value.is_nan()).then_some(value)
}

impl State for Seat {
    const SIZE: usize = PLAYER_LANES * Ramp::SIZE
        + MAX_STRINGS * STRING_LANES * Ramp::SIZE
        + 8 * 5
        + Ramp::SIZE
        + QUEUE * <Option<Pending> as State>::SIZE
        + 4 * 7
        + 8 * 5
        + 32
        + MAX_STRINGS * ToneVibrato::SIZE;

    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        self.lanes.encode(w)?;
        self.strings.encode(w)?;
        w.write_f64(self.shading.dynamic)?;
        w.write_f64(encode_option(self.shading.color))?;
        w.write_f64(encode_option(self.shading.contact))?;
        w.write_f64(encode_option(self.shading.vibrato_depth))?;
        w.write_f64(self.shading.vibrato)?;
        self.shading_dynamic.encode(w)?;
        self.queue.encode(w)?;
        w.write_u32(u32::from(self.held))?;
        w.write_u32(encode_technique(self.technique))?;
        w.write_u32(encode_stroke(self.stroke))?;
        w.write_u32(self.note)?;
        w.write_u32(u32::from(self.bowing))?;
        w.write_u32(encode_harmonic(self.harmonic))?;
        let packed = (u32::from(self.auto_bow_dir) << 16)
            | (self.constraint.map_or(0xFFu32, u32::from) << 8)
            | u32::from(self.mute_mode);
        w.write_u32(packed)?;
        self.note_gain.encode(w)?;
        w.write_f32(self.dynamic_override)?;
        self.tone_vibrato.encode(w)?;
        w.write_u32(u32::from(self.owned_bow))?;
        w.write_u32(encode_harmonic(self.active_harmonic))?;
        w.write_f32(self.physical_mute)?;
        w.write_f32(self.tone_mute)?;
        w.write_u32(self.tone_mute_mode)?;
        w.write_f64(self.late)?;
        w.write_f64(self.onset_late)?;
        w.write_f64(self.sharp)?;
        w.write_f64(self.place)?;
        w.write_u64(self.rng)
    }

    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.lanes.decode(r)?;
        self.strings.decode(r)?;
        self.shading = Shading {
            dynamic: r.read_f64()?,
            color: decode_option(r.read_f64()?),
            contact: decode_option(r.read_f64()?),
            vibrato_depth: decode_option(r.read_f64()?),
            vibrato: r.read_f64()?,
        };
        self.shading_dynamic.decode(r)?;
        self.queue.decode(r)?;
        self.held = r.read_u32()? != 0;
        self.technique = decode_technique(r.read_u32()?)?;
        self.stroke = decode_stroke(r.read_u32()?)?;
        self.note = r.read_u32()?;
        self.bowing = r.read_u32()? != 0;
        self.harmonic = decode_harmonic(r.read_u32()?)?;
        let packed = r.read_u32()?;
        self.auto_bow_dir = ((packed >> 16) & 1) != 0;
        let c = (packed >> 8) & 0xFF;
        self.constraint = if c == 0xFF { None } else { Some(c as u8) };
        self.mute_mode = (packed & 0xFF) as u8;
        self.note_gain.decode(r)?;
        self.dynamic_override = r.read_f32()?;
        self.tone_vibrato.decode(r)?;
        self.owned_bow = r.read_u32()? != 0;
        self.active_harmonic = decode_harmonic(r.read_u32()?)?;
        self.physical_mute = r.read_f32()?;
        self.tone_mute = r.read_f32()?;
        self.tone_mute_mode = r.read_u32()?;
        self.late = r.read_f64()?;
        self.onset_late = r.read_f64()?;
        self.sharp = r.read_f64()?;
        self.place = r.read_f64()?;
        self.rng = r.read_u64()?;
        Ok(())
    }
}

impl State for StringInstrumentUnit {
    const SIZE: usize = 0;

    fn bytes(&self) -> usize {
        let players = self.bank.len();
        let bank_bytes: usize = self.bank.players_slice().iter().map(State::bytes).sum();
        // 7 dynamic f32 params + bank + players * Seat + fingered (u32 bitmask)
        // + tremolo_hz (f64) + gain (Ramp) + now (u64)
        7 * 4 + bank_bytes + players * Seat::SIZE + 4 + 8 + Ramp::SIZE + 8
    }

    fn encode(&self, w: &mut SnapshotWriter<'_>) -> Result<(), SnapshotError> {
        w.write_f32(self.params.mute_grams)?;
        w.write_f32(self.params.rosin)?;
        w.write_f32(self.params.reflex_assist)?;
        w.write_f32(self.params.ensemble_spread)?;
        w.write_f32(self.params.ensemble_detune)?;
        w.write_f32(self.params.ensemble_timing_ms)?;
        w.write_f32(self.params.gain_db)?;
        for player in self.bank.players_slice() {
            player.encode(w)?;
        }
        for seat in &self.seats[..self.bank.len()] {
            seat.encode(w)?;
        }
        let mut mask = 0u32;
        for (i, &f) in self.fingered.iter().enumerate() {
            if f {
                mask |= 1u32 << i;
            }
        }
        w.write_u32(mask)?;
        w.write_f64(self.tremolo_hz)?;
        self.gain.encode(w)?;
        w.write_u64(self.now)
    }

    fn decode(&mut self, r: &mut SnapshotReader<'_>) -> Result<(), SnapshotError> {
        self.params.mute_grams = r.read_f32()?;
        self.params.rosin = r.read_f32()?;
        self.params.reflex_assist = r.read_f32()?;
        self.params.ensemble_spread = r.read_f32()?;
        self.params.ensemble_detune = r.read_f32()?;
        self.params.ensemble_timing_ms = r.read_f32()?;
        self.params.gain_db = r.read_f32()?;
        let players = self.bank.len();
        for player in self.bank.players() {
            player.decode(r)?;
        }
        for seat in &mut self.seats[..players] {
            seat.decode(r)?;
        }
        let mask = r.read_u32()?;
        for (i, f) in self.fingered.iter_mut().enumerate() {
            *f = (mask & (1u32 << i)) != 0;
        }
        self.tremolo_hz = r.read_f64()?;
        self.gain.decode(r)?;
        self.now = r.read_u64()?;
        Ok(())
    }
}

impl SnapshotBlob for StringInstrumentUnit {
    fn snapshot_byte_len(&self) -> usize {
        10 + self.bytes()
    }

    fn write_snapshot(&self, sample_rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        if sample_rate != self.sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.sample_rate,
                found: sample_rate,
            });
        }
        let mut w = SnapshotWriter::new(dst);
        w.write_header(UNIT_SNAPSHOT_MAGIC, UNIT_SNAPSHOT_VERSION, sample_rate)?;
        self.encode(&mut w)?;
        Ok(w.position())
    }

    fn read_snapshot(&mut self, sample_rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        if sample_rate != self.sample_rate {
            return Err(SnapshotError::SampleRateMismatch {
                expected: self.sample_rate,
                found: sample_rate,
            });
        }
        let mut r = SnapshotReader::new(src);
        r.read_header(UNIT_SNAPSHOT_MAGIC, UNIT_SNAPSHOT_VERSION, sample_rate)?;
        if src.len() != self.snapshot_byte_len() {
            return Err(SnapshotError::CorruptPayload);
        }
        self.decode(&mut r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;

    fn render(unit: &mut StringInstrumentUnit, seconds: f64, block: usize) -> (Vec<f32>, Vec<f32>) {
        let frames = (seconds * f64::from(SR)) as usize;
        let (mut left, mut right) = (vec![0.0f32; frames], vec![0.0f32; frames]);
        for (l, r) in left.chunks_mut(block).zip(right.chunks_mut(block)) {
            unit.process(l, r);
        }
        (left, right)
    }

    fn level(signal: &[f32]) -> f64 {
        let power = signal
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum::<f64>()
            / signal.len() as f64;
        10.0 * power.max(1e-30).log10()
    }

    fn monitor(family: u8, players: u8) -> StringParamValues {
        StringParamValues {
            family,
            tier: 0,
            players,
            ..StringParamValues::default()
        }
    }

    #[test]
    fn a_unit_of_one_is_that_player_bit_for_bit() {
        let params = StringParamValues {
            body_variant: 3,
            seed: 7,
            ..monitor(2, 1)
        };
        let mut unit = StringInstrumentUnit::new(params, SR);
        unit.dispatch(StringEvent::NoteOn {
            midi: 50.0,
            stroke: Stroke::Legato,
        });
        let (left, right) = render(&mut unit, 0.4, 100);

        let mut player = PlayerInstrument::new(PlayerConfig {
            instrument_seed: 3,
            player_seed: 7,
            ..PlayerConfig::new(StringFamily::Cello, QualityTier::Monitor, SR)
        });
        player.set_roughness(1.0);
        player.set_intent(MusicalIntent::default());
        player.bow_note(50.0, None);
        let (mut l, mut r) = (vec![0.0f32; left.len()], vec![0.0f32; left.len()]);
        // The unit hands the lanes over every `GRID` frames.
        for (l, r) in l.chunks_mut(GRID).zip(r.chunks_mut(GRID)) {
            player.set_intent(MusicalIntent::default());
            player.process(l, r);
        }
        assert!(level(&left[9_600..]) > -60.0, "{}", level(&left));
        assert!(left.iter().zip(&l).all(|(a, b)| a.to_bits() == b.to_bits()));
        assert!(
            right
                .iter()
                .zip(&r)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }

    #[test]
    fn the_block_size_does_not_change_what_a_section_plays() {
        let play = |block: usize| {
            let mut unit = StringInstrumentUnit::new(monitor(0, 3), SR);
            unit.dispatch(StringEvent::NoteOn {
                midi: 69.0,
                stroke: Stroke::TremoloUnmeasured,
            });
            unit.set_player_lane(1, PlayerLane::Dynamic, 0.9, 4_800);
            let mut out = render(&mut unit, 0.3, block);
            unit.dispatch(StringEvent::NoteOff);
            out.0.extend(render(&mut unit, 0.1, block).0);
            assert_eq!(unit.diagnostics(), Diagnostics::default());
            out.0
        };
        let (even, odd) = (play(64), play(37));
        assert!(level(&even) > -60.0);
        assert!(
            even.iter()
                .zip(&odd)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }

    #[test]
    fn every_stroke_sounds_on_every_family() {
        let strokes = [
            Stroke::Legato,
            Stroke::Detache,
            Stroke::Martele,
            Stroke::Marcato,
            Stroke::Staccato,
            Stroke::Spiccato,
            Stroke::Sautille,
            Stroke::Ricochet(4),
            Stroke::Loure,
            Stroke::TremoloMeasured,
            Stroke::TremoloUnmeasured,
            Stroke::ColLegnoBattuto,
            Stroke::ColLegnoTratto,
            Stroke::Pizzicato,
            Stroke::SnapPizzicato,
            Stroke::LeftHandPizzicato,
        ];
        for family in 0..4u8 {
            let midi = [69.0, 62.0, 50.0, 38.0][usize::from(family)];
            for stroke in strokes {
                let mut unit = StringInstrumentUnit::new(monitor(family, 1), SR);
                unit.dispatch(StringEvent::NoteOn { midi, stroke });
                let (left, _) = render(&mut unit, 0.6, 128);
                unit.dispatch(StringEvent::NoteOff);
                let (tail, _) = render(&mut unit, 0.2, 128);
                assert!(
                    left.iter().chain(&tail).all(|x| x.is_finite()),
                    "{family} {stroke:?}"
                );
                assert!(
                    level(&left) > -75.0,
                    "{family} {stroke:?}: {} dB",
                    level(&left)
                );
                assert_eq!(
                    unit.diagnostics(),
                    Diagnostics::default(),
                    "{family} {stroke:?}"
                );
            }
        }
    }

    #[test]
    fn a_ricochet_bounces_as_often_as_it_is_asked_to() {
        let mut unit = StringInstrumentUnit::new(monitor(0, 1), SR);
        unit.dispatch(StringEvent::NoteOn {
            midi: 69.0,
            stroke: Stroke::Ricochet(3),
        });
        let mut touches = 0;
        let mut down = false;
        let (mut l, mut r) = ([0.0f32; 16], [0.0f32; 16]);
        for _ in 0..(0.6 * f64::from(SR)) as usize / 16 {
            unit.process(&mut l, &mut r);
            let pressing = unit.player(0).telemetry().bow_normal_force_n > 0.0;
            touches += usize::from(pressing && !down);
            down = pressing;
        }
        assert_eq!(touches, 3);
    }

    #[test]
    fn players_spread_come_in_apart_and_a_mute_dulls_them() {
        let section = |spread: f32, timing: f32, only: Option<usize>| {
            let mut unit = StringInstrumentUnit::new(
                StringParamValues {
                    ensemble_spread: spread,
                    ensemble_timing_ms: timing,
                    ..monitor(2, 4)
                },
                SR,
            );
            let note = StringEvent::NoteOn {
                midi: 50.0,
                stroke: Stroke::Detache,
            };
            match only {
                Some(player) => unit.dispatch_to(player, note),
                None => unit.dispatch(note),
            }
            render(&mut unit, 0.5, 128)
        };
        // The last of four players sits furthest right: all the way over
        // when the section is spread its widest.
        let (wide_l, wide_r) = section(1.0, 0.0, Some(3));
        let (narrow_l, narrow_r) = section(0.0, 0.0, Some(3));
        assert!(
            level(&wide_r) > level(&wide_l) + 20.0,
            "{} {}",
            level(&wide_r),
            level(&wide_l)
        );
        assert!((level(&narrow_r) - level(&narrow_l)).abs() < 6.0);
        // With the players a tenth of a second apart, the last is not in
        // yet when the first already sounds.
        let (together, _) = section(0.0, 0.0, None);
        let (late, _) = section(0.0, 100.0, None);
        let early = |signal: &[f32]| level(&signal[960..2_400]);
        assert!(
            early(&late) < early(&together) - 2.0,
            "{} {}",
            early(&late),
            early(&together)
        );

        let bright = |mute: Mute| {
            let mut unit = StringInstrumentUnit::new(monitor(0, 1), SR);
            unit.dispatch(StringEvent::Mute(mute));
            unit.dispatch(StringEvent::NoteOn {
                midi: 69.0,
                stroke: Stroke::Legato,
            });
            let (left, _) = render(&mut unit, 0.6, 128);
            // Level of the changes from one sample to the next: the treble.
            let edges: Vec<f32> = left[14_400..].windows(2).map(|w| w[1] - w[0]).collect();
            level(&edges) - level(&left[14_400..])
        };
        assert!(bright(Mute::On) < bright(Mute::Off) - 1.0);
    }

    #[test]
    fn a_natural_harmonic_sounds_the_note_asked_for() {
        let mut unit = StringInstrumentUnit::new(monitor(2, 1), SR);
        unit.dispatch(StringEvent::Harmonic(Harmonic::Natural(2)));
        unit.dispatch(StringEvent::StringConstraint(Some(2)));
        unit.dispatch(StringEvent::NoteOn {
            midi: 62.0,
            stroke: Stroke::Legato,
        });
        let (left, _) = render(&mut unit, 1.0, 128);
        // The octave of the open D: the period of 293.7 Hz repeats, and
        // half of the open string's period does too.
        let steady = &left[24_000..];
        let repeat = |lag: usize| {
            let (mut same, mut power) = (0.0, 0.0);
            for i in 0..steady.len() - lag {
                same += f64::from(steady[i]) * f64::from(steady[i + lag]);
                power += f64::from(steady[i]) * f64::from(steady[i]);
            }
            same / power
        };
        let octave = (f64::from(SR) / 293.665).round() as usize;
        assert!(repeat(octave) > 0.8, "{}", repeat(octave));
        assert_eq!(unit.diagnostics(), Diagnostics::default());
    }
}
