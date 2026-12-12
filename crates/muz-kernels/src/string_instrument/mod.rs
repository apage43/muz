//! A bowed string instrument built from its mechanics: strings that carry
//! both transverse polarizations and torsion, a bow whose friction is solved
//! at every sample, a bridge that couples every string to the modes of the
//! body, and a body that radiates in stereo.
//!
//! * [`calibration`]: the physical tables of the four families and their
//!   provenance.
//! * [`waveguide`]: one string, and the decimator that brings the string
//!   loop's rate down to the output rate.
//! * [`friction`]: the friction laws, the bow hair and the bouncing stick.
//! * [`bridge`]: the bridge, where the strings meet the body.
//! * [`corpus`]: the radiation of the body.
//! * [`playability`]: where on the force/position/acceleration maps a note
//!   speaks.
//! * [`player_instrument`]: a player holding the instrument, from raw
//!   mechanical commands up to musical intent, and a section of players.
//! * [`unit`]: a section behind one block of parameters, ramped lanes and
//!   typed events, as a host drives it.
//!
//! Every element is passive and keeps an exact discrete energy, so the
//! instrument has no limiter anywhere: a solver that cannot meet its
//! tolerance says so in [`Diagnostics`] instead.

/// `Debug` for a state block: its name, not its numbers.
macro_rules! opaque_debug {
    ($($name:ty),+) => {
        $(impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(stringify!($name))
            }
        })+
    };
}

// The engine, section and player all use this calibration. A changed
// response invalidates the reset snapshot used to identify cached stems
// even if the serialized delay lines are still empty at reset.
const CALIBRATION_VERSION: u16 = 5;

pub mod bridge;
pub mod calibration;
pub mod corpus;
pub mod friction;
pub mod kernel;
pub mod playability;
pub mod player_instrument;
pub mod unit;
pub mod waveguide;

pub use bridge::CoupledBridge;
pub use calibration::{
    BridgeModeSpec, InstrumentCalibration, Provenance, QualityTier, StringFamily, StringSpec,
};
pub use corpus::DirectionalCorpus;
pub use friction::{BowStickDynamics, BowStickParams, FrictionLawKind, FrictionParams, HairMode};
pub use kernel::StringInstrumentKernel;
pub use playability::PlayabilityMap;
pub use player_instrument::{
    MusicalIntent, PlayerConfig, PlayerInstrument, PluckCommand, RawBowCommand,
    StringInstrumentBank, StringLeftHandCommand, Technique, Telemetry,
};
pub use unit::{
    BowDir, Harmonic, Mute, PlayerLane, Shading, StringEvent, StringInstrumentUnit, StringLane,
    StringParamValues, Stroke,
};
pub use waveguide::{PhysicalString, PolyphaseDecimator};

/// Counts of everything a solver had to give up on. A healthy instrument
/// leaves all three at zero for as long as it plays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Diagnostics {
    /// A contact solve ended with a residual over its tolerance.
    pub residual_violations: u64,
    /// A contact fell back to its unconditionally passive form.
    pub fallback_activations: u64,
    /// The state went non-finite and was cleared.
    pub non_finite_resets: u64,
}

payload!(
    Diagnostics,
    residual_violations,
    fallback_activations,
    non_finite_resets
);
