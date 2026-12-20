//! The one built-in device catalogue.
//!
//! Every crate that needs to know which native devices exist, what their
//! parameters are called, which `ParamIdx` each parameter has, or what its
//! default is reads [`BUILTIN_DEVICES`]: the compiler and type checker
//! (`muz-sema`, `muz-score`), kernel instantiation (`muz-kernels`), device
//! state and `DAWProject` export (`muz-interchange`), `Muz2.clap`, `mz devices`
//! and `mz desk`. There is no other list.
//!
//! The [`param`] module holds one sub-module per device, named after its
//! `type_id` with `.` replaced by `_`, containing a `usize` index constant per
//! parameter (the parameter id upper-cased) plus `TYPE_ID` and `COUNT`. Kernels
//! read their parameter slots through these constants, so a reordered or
//! renamed parameter is a compile error rather than a silent slot mismatch.

use crate::{DeviceCategory, DeviceSpec, ParamIdx, ParamScale, ParamSpec};
use crate::{ParamDomain, ParamLabels, ParamUnit};
use alloc::vec::Vec;

/// One parameter of a built-in device. Its `ParamIdx` is its position in
/// [`BuiltinDevice::params`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BuiltinParam {
    pub domain: ParamDomain,
    pub id: &'static str,
    pub default_value: f32,
    pub scale: ParamScale,
    pub automatable: bool,
}

/// One built-in device type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BuiltinDevice {
    pub type_id: &'static str,
    pub category: DeviceCategory,
    pub sidechain_in_channels: u8,
    pub params: &'static [BuiltinParam],
}

impl BuiltinDevice {
    /// Instruments and vocal synths take no audio input; effects take stereo.
    pub const fn audio_in_channels(&self) -> u8 {
        match self.category {
            DeviceCategory::Instrument | DeviceCategory::VocalSynth => 0,
            _ => 2,
        }
    }

    /// The parameter with this id and its index.
    pub fn param(&self, id: &str) -> Option<(ParamIdx, &'static BuiltinParam)> {
        self.params
            .iter()
            .enumerate()
            .find(|(_, p)| p.id == id)
            .map(|(i, p)| (ParamIdx(i as u16), p))
    }

    /// Default values in `ParamIdx` order.
    pub fn defaults(&self) -> Vec<f32> {
        self.params.iter().map(|p| p.default_value).collect()
    }

    /// The `DeviceSpec` schema for this device.
    pub fn spec(&self) -> DeviceSpec {
        DeviceSpec {
            type_id: self.type_id.into(),
            category: self.category,
            audio_in_channels: self.audio_in_channels(),
            audio_out_channels: 2,
            sidechain_in_channels: self.sidechain_in_channels,
            params: self
                .params
                .iter()
                .enumerate()
                .map(|(i, p)| ParamSpec {
                    domain: p.domain,
                    index: ParamIdx(i as u16),
                    id: p.id.into(),
                    label: p.id.into(),
                    scale: p.scale,
                    default_value: p.default_value,
                    automatable: p.automatable,
                    per_voice: false,
                })
                .collect(),
            supports_exact_checkpoint: true,
        }
    }
}

/// The built-in device with this canonical `type_id`.
pub fn builtin_device(type_id: &str) -> Option<&'static BuiltinDevice> {
    BUILTIN_DEVICES.iter().find(|d| d.type_id == type_id)
}

/// True if `type_id` names a built-in (native) device.
pub fn is_builtin_device(type_id: &str) -> bool {
    builtin_device(type_id).is_some()
}

/// The `DeviceSpec` for one built-in device.
pub fn builtin_device_spec(type_id: &str) -> Option<DeviceSpec> {
    builtin_device(type_id).map(BuiltinDevice::spec)
}

/// `DeviceSpec` schemas for every built-in device, in catalogue order.
pub fn builtin_device_specs() -> Vec<DeviceSpec> {
    BUILTIN_DEVICES.iter().map(BuiltinDevice::spec).collect()
}

/// Canonical `type_id`s of every built-in device, in catalogue order.
pub fn builtin_device_type_ids() -> impl Iterator<Item = &'static str> {
    BUILTIN_DEVICES.iter().map(|d| d.type_id)
}

/// The largest parameter count of any built-in device. Fixed-size parameter
/// storage in kernels is sized from this, so adding a parameter to the
/// catalogue can never be silently dropped by a kernel.
pub const MAX_BUILTIN_PARAMS: usize = {
    let mut max = 0;
    let mut i = 0;
    while i < BUILTIN_DEVICES.len() {
        if BUILTIN_DEVICES[i].params.len() > max {
            max = BUILTIN_DEVICES[i].params.len();
        }
        i += 1;
    }
    max
};

/// `module` equals `type_id` with every `.` replaced by `_`.
const fn module_matches(module: &str, type_id: &str) -> bool {
    let (m, t) = (module.as_bytes(), type_id.as_bytes());
    if m.len() != t.len() {
        return false;
    }
    let mut i = 0;
    while i < m.len() {
        let want = if t[i] == b'.' { b'_' } else { t[i] };
        if m[i] != want {
            return false;
        }
        i += 1;
    }
    true
}

/// `name` equals `id` upper-cased.
const fn constant_matches(name: &str, id: &str) -> bool {
    let (n, p) = (name.as_bytes(), id.as_bytes());
    if n.len() != p.len() {
        return false;
    }
    let mut i = 0;
    while i < n.len() {
        if n[i] != p[i].to_ascii_uppercase() {
            return false;
        }
        i += 1;
    }
    true
}

const fn linear(min: f32, max: f32) -> ParamScale {
    ParamScale::Linear { min, max }
}
const fn stepped(steps: u16) -> ParamScale {
    ParamScale::Stepped { steps }
}
const fn decibel(min_db: f32, max_db: f32) -> ParamScale {
    ParamScale::Decibel { min_db, max_db }
}
const DB: ParamScale = decibel(-96., 24.);
const HZ: ParamScale = ParamScale::LogHz {
    min_hz: 20.,
    max_hz: 20000.,
};
const MIX: ParamScale = linear(0., 1.);
const PAN: ParamScale = linear(-1., 1.);
const TOGGLE: ParamScale = ParamScale::Boolean;

macro_rules! catalogue {
    ($(
        $module:ident = $type_id:literal, $category:ident, sidechain $sidechain:literal {
            $( $name:ident = $id:literal : $default:expr, $scale:expr, $domain:expr $(, $fixed:ident)? ; )+
        }
    )+) => {
        /// Every built-in device, in canonical order.
        pub const BUILTIN_DEVICES: &[BuiltinDevice] = &[$(
            BuiltinDevice {
                type_id: $type_id,
                category: DeviceCategory::$category,
                sidechain_in_channels: $sidechain,
                params: &[$(
                    BuiltinParam {
                        id: $id,
                        default_value: $default,
                        scale: $scale,
                        domain:$domain,
                        automatable: catalogue!(@automatable $($fixed)?),
                    },
                )+],
            },
        )+];

        /// Parameter index constants, one module per built-in device.
        pub mod param {
            $(
                #[doc = concat!("Parameter indices of `", $type_id, "`.")]
                pub mod $module {
                    pub const TYPE_ID: &str = $type_id;
                    const _: () = assert!(
                        super::super::module_matches(stringify!($module), $type_id),
                        "catalogue module must be the type_id with `.` replaced by `_`"
                    );
                    $(
                        const _: () = assert!(
                            super::super::constant_matches(stringify!($name), $id),
                            "catalogue index constant must be the upper-cased parameter id"
                        );
                    )+
                    #[allow(non_camel_case_types, clippy::upper_case_acronyms, dead_code)]
                    #[repr(usize)]
                    enum Slot { $($name),+ }
                    $(
                        #[doc = concat!("`", $id, "`")]
                        pub const $name: usize = Slot::$name as usize;
                    )+
                    /// Number of parameters.
                    pub const COUNT: usize = <[&str]>::len(&[$($id),+]);
                    /// Parameter ids in index order.
                    pub const IDS: &[&str] = &[$($id),+];
                }
            )+
        }
    };
    (@automatable) => { true };
    (@automatable fixed) => { false };
}

use ParamLabels::*;
use ParamUnit::*;
const fn native(unit: ParamUnit) -> ParamDomain {
    ParamDomain::native(unit)
}
const fn named(labels: ParamLabels) -> ParamDomain {
    ParamDomain::named(labels)
}
const PERCENT: ParamDomain = ParamDomain::percent();
const TEMPO_TIME: ParamDomain = ParamDomain::synced();

catalogue! {
    synth_studio = "synth.studio", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB, native(Db);
        CUTOFF_HZ = "cutoff_hz": 3200., HZ, native(Hz);
        RESONANCE = "resonance": 0.707, linear(0.1, 30.), native(Scalar);
        WAVEFORM = "waveform": 0., stepped(5), named(Waveform);
        ATTACK_S = "attack_s": 0.006, linear(0., 10.), native(Seconds);
        DECAY_S = "decay_s": 0.12, linear(0., 10.), native(Seconds);
        SUSTAIN = "sustain": 0.65, linear(0., 1.), native(Scalar);
        RELEASE_S = "release_s": 0.18, linear(0., 20.), native(Seconds);
        DRIVE = "drive": 1., linear(0., 32.), native(Scalar);
        FILTER_MODE = "filter_mode": 0., stepped(3), named(Filter);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.), native(Hz);
        VIBRATO_SEMITONES = "vibrato_semitones": 0.06, linear(0., 2.), native(Semitones);
    }
    synth_drums = "synth.drums", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -6., DB, native(Db);
    }
    sampler_clean_strat = "sampler.clean_strat", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB, native(Db);
        CUTOFF_HZ = "cutoff_hz": 3200., HZ, native(Hz);
        RESONANCE = "resonance": 0.707, linear(0.1, 30.), native(Scalar);
        WAVEFORM = "waveform": 3., stepped(5), named(Waveform);
        ATTACK_S = "attack_s": 0.001, linear(0., 10.), native(Seconds);
        DECAY_S = "decay_s": 0.32, linear(0., 10.), native(Seconds);
        SUSTAIN = "sustain": 0.03, linear(0., 1.), native(Scalar);
        RELEASE_S = "release_s": 0.18, linear(0., 20.), native(Seconds);
        DRIVE = "drive": 1., linear(0., 32.), native(Scalar);
        FILTER_MODE = "filter_mode": 0., stepped(3), named(Filter);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.), native(Hz);
        VIBRATO_SEMITONES = "vibrato_semitones": 0., linear(0., 2.), native(Semitones);
    }
    vocal_synth = "vocal.synth", VocalSynth, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB, native(Db);
        CUTOFF_HZ = "cutoff_hz": 750., HZ, native(Hz);
        RESONANCE = "resonance": 4., linear(0.1, 30.), native(Scalar);
        WAVEFORM = "waveform": 4., stepped(5), named(Waveform);
        ATTACK_S = "attack_s": 0.006, linear(0., 10.), native(Seconds);
        DECAY_S = "decay_s": 0.12, linear(0., 10.), native(Seconds);
        SUSTAIN = "sustain": 0.65, linear(0., 1.), native(Scalar);
        RELEASE_S = "release_s": 0.18, linear(0., 20.), native(Seconds);
        DRIVE = "drive": 1., linear(0., 32.), native(Scalar);
        FILTER_MODE = "filter_mode": 2., stepped(3), named(Filter);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.), native(Hz);
        VIBRATO_SEMITONES = "vibrato_semitones": 0.06, linear(0., 2.), native(Semitones);
    }
    fx_gain = "fx.gain", InsertFx, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        INVERT = "invert": 0., TOGGLE, native(Scalar);
        GAIN_LINEAR = "gain_linear": 1., MIX, PERCENT;
    }
    fx_hp = "fx.hp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ, native(Hz);
        Q = "q": 0.707, linear(0.1, 30.), native(Scalar);
    }
    fx_lp = "fx.lp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ, native(Hz);
        Q = "q": 0.707, linear(0.1, 30.), native(Scalar);
    }
    fx_bp = "fx.bp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ, native(Hz);
        Q = "q": 0.707, linear(0.1, 30.), native(Scalar);
    }
    fx_comp = "fx.comp", InsertFx, sidechain 2 {
        THRESHOLD_DB = "threshold_db": -18., DB, native(Db);
        RATIO = "ratio": 4., linear(1., 40.), native(Scalar);
        ATTACK_MS = "attack_ms": 5., linear(0.01, 500.), native(Millis);
        RELEASE_MS = "release_ms": 80., linear(0.01, 5000.), native(Millis);
        MAKEUP_DB = "makeup_db": 0., DB, native(Db);
        UPWARD = "upward": 0., TOGGLE, native(Scalar);
        UPWARD_THRESHOLD_DB = "upward_threshold_db": -36., DB, native(Db);
        UPWARD_RATIO = "upward_ratio": 4., linear(1., 20.), native(Scalar);
        KNEE_DB = "knee_db": 0., linear(0., 24.), native(Db);
        MIX = "mix": 1., MIX, PERCENT;
        MAX_UP_DB = "max_up_db": 18., linear(0., 36.), native(Db);
    }
    fx_amp_crunch = "fx.amp_crunch", InsertFx, sidechain 0 {
        DRIVE = "drive": 3., linear(0., 32.), native(Scalar);
        TONE_HZ = "tone_hz": 4500., HZ, native(Hz);
        OUTPUT_DB = "output_db": -6., DB, native(Db);
    }
    bus_stereo = "bus.stereo", BusFx, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        PAN = "pan": 0., PAN, native(Scalar);
    }
    sampler_sfz = "sampler.sfz", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        PAN = "pan": 0., PAN, native(Scalar);
        // Override every region's `ampeg_release` / `ampeg_attack` when the
        // program is loaded; a negative value keeps the program's own.
        RELEASE_S = "release_s": -1., linear(-1., 20.), native(Seconds), fixed;
        ATTACK_MS = "attack_ms": -1., linear(-1., 10000.), native(Millis), fixed;
    }
    sampler_dir = "sampler.dir", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    synth_waveguide = "synth.waveguide", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB, native(Db);
        FEEDBACK = "feedback": 0.995, MIX, PERCENT;
        DAMPING = "damping": 0.18, MIX, PERCENT;
        EXCITATION = "excitation": 0., stepped(3), named(Excitation);
    }
    synth_string_instrument = "synth.string_instrument", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        // 0 violin, 1 viola, 2 cello, 3 contrabass.
        FAMILY = "family": 0., stepped(4), named(Family);
        BODY_VARIANT = "body_variant": 0., stepped(8), native(Scalar);
        // 0 monitor, 1 standard, 2 hq.
        TIER = "tier": 1., stepped(3), named(Tier);
        PLAYERS = "players": 1., linear(1., 16.), native(Scalar);
        SEED = "seed": 0., linear(0., 10000.), native(Scalar);
        DYNAMIC = "dynamic": 0.62, MIX, PERCENT;
        COLOR = "color": 0.5, MIX, PERCENT;
        CONTACT = "contact": 0.5, MIX, PERCENT;
        ROSIN = "rosin": 1.0, linear(0., 2.), native(Scalar);
        VIBRATO_DEPTH = "vibrato_depth": 22., linear(0., 60.), native(Cents);
        VIBRATO_RATE = "vibrato_rate": 5.4, linear(2., 9.), native(Hz);
        MUTE_GRAMS = "mute_grams": 0., linear(0., 15.), native(Scalar);
        REFLEX_ASSIST = "reflex_assist": 0., MIX, PERCENT;
        ENSEMBLE_SPREAD = "ensemble_spread": 0.5, MIX, PERCENT;
        ENSEMBLE_DETUNE = "ensemble_detune": 6., linear(0., 30.), native(Cents);
        ENSEMBLE_TIMING_MS = "ensemble_timing_ms": 12., linear(0., 50.), native(Millis);
        GLIDE_MS = "glide_ms": 0., linear(0., 500.), native(Millis);
    }
    synth_woodwind = "synth.woodwind", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        PROFILE = "profile": 0., stepped(5), named(WoodwindProfile), fixed;
        BREATH = "breath": 1., MIX, PERCENT;
        EMBOUCHURE = "embouchure": 0.5, MIX, PERCENT;
        TONGUE = "tongue": 0.5, MIX, PERCENT;
        AIR = "air": 0.14, MIX, PERCENT;
        VIBRATO_DEPTH = "vibrato_depth": 10., linear(0., 60.), native(Cents);
        VIBRATO_RATE = "vibrato_rate": 5.2, linear(2., 9.), native(Hz);
        SEED = "seed": 0., linear(0., 10000.), native(Scalar), fixed;
        KEYS = "keys": 0.15, MIX, PERCENT;
        CUTOFF = "cutoff": 20000., HZ, native(Hz);
        // Zero uses the selected profile's own resonance.
        FORMANT = "formant": 0., linear(0., 20000.), native(Hz);
        WARMTH = "warmth": 0.5, MIX, PERCENT;
    }
    fx_convolution = "fx.convolution", InsertFx, sidechain 0 {
        MIX = "mix": 1., MIX, PERCENT;
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    fx_reverb = "fx.reverb", InsertFx, sidechain 0 {
        FEEDBACK = "feedback": 0.82, MIX, PERCENT;
        DAMPING = "damping": 0.35, MIX, PERCENT;
        MIX = "mix": 0.18, MIX, PERCENT;
        SIZE = "size": 1., linear(0.25, 2.5), native(Scalar);
        PRE_DELAY_MS = "pre_delay_ms": 0., linear(0., 500.), native(Millis);
        EARLY = "early": 0., MIX, PERCENT;
        EARLY_MS = "early_ms": 40., linear(1., 100.), native(Millis);
    }
    fx_stage = "fx.stage", InsertFx, sidechain 0 {
        STAGE_X = "stage_x": 0., PAN, native(Scalar);
        STAGE_Y = "stage_y": 0.30, MIX, PERCENT;
        ROOM_SIZE = "room_size": 1., linear(0.5, 2.), native(Scalar);
        SPOT_MIX = "spot_mix": 0.42, MIX, PERCENT;
        TREE_MIX = "tree_mix": 0.62, MIX, PERCENT;
        OUTRIGGER_MIX = "outrigger_mix": 0.38, MIX, PERCENT;
        EARLY_MIX = "early_mix": 0.36, MIX, PERCENT;
        HALL_MIX = "hall_mix": 0., MIX, PERCENT;
        RT60_S = "rt60_s": 2.2, linear(0.4, 6.), native(Seconds);
        DAMPING = "damping": 0.45, MIX, PERCENT;
        WIDTH = "width": 1., linear(0., 1.5), native(Scalar);
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    fx_delay = "fx.delay", InsertFx, sidechain 0 {
        TIME_S = "time_s": 0.25, linear(0., 2.), TEMPO_TIME;
        FEEDBACK = "feedback": 0.35, PAN, native(Scalar);
        MIX = "mix": 0.3, MIX, PERCENT;
        PING_PONG = "ping_pong": 0., MIX, PERCENT;
        DAMPING = "damping": 0., MIX, PERCENT;
    }
    fx_eq = "fx.eq", InsertFx, sidechain 0 {
        FREQUENCY_HZ = "frequency_hz": 1000., HZ, native(Hz);
        Q = "q": 0.707, linear(0.1, 32.), native(Scalar);
        GAIN_DB = "gain_db": 0., DB, native(Db);
        MODE = "mode": 0., stepped(4), named(Eq);
    }
    fx_rack = "fx.rack", InsertFx, sidechain 0 {
        MIX = "mix": 1., MIX, PERCENT;
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    synth_kit = "synth.kit", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        PAN = "pan": 0., PAN, native(Scalar);
    }
    sampler_zones = "sampler.zones", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB, native(Db);
        PAN = "pan": 0., PAN, native(Scalar);
        RELEASE_S = "release_s": 0.035, linear(0., 20.), native(Seconds);
        VELOCITY_TRACK = "velocity_track": 1., linear(0., 2.), native(Scalar);
        ATTACK_MS = "attack_ms": 2., linear(0., 10000.), native(Millis);
    }
    fx_limiter = "fx.limiter", InsertFx, sidechain 0 {
        CEILING_DB = "ceiling_db": -1., DB, native(Db);
        RELEASE_MS = "release_ms": 60., linear(1., 2000.), native(Millis);
        LOOKAHEAD_MS = "lookahead_ms": 2., linear(0., 20.), native(Millis);
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    fx_chorus = "fx.chorus", InsertFx, sidechain 0 {
        RATE_HZ = "rate_hz": 0.4, linear(0.01, 20.), native(Hz);
        DEPTH_MS = "depth_ms": 5., linear(0., 40.), native(Millis);
        DELAY_MS = "delay_ms": 18., linear(0., 60.), native(Millis);
        FEEDBACK = "feedback": 0., linear(-0.95, 0.95), native(Scalar);
        VOICES = "voices": 1., stepped(8), native(Scalar);
        SPREAD = "spread": 0.5, MIX, PERCENT;
        MIX = "mix": 0.3, MIX, PERCENT;
    }
    fx_allpass = "fx.allpass", InsertFx, sidechain 0 {
        FREQUENCY_HZ = "frequency_hz": 800., HZ, native(Hz);
        STAGES = "stages": 4., linear(1., 32.), native(Scalar);
        FEEDBACK = "feedback": 0.5, linear(-0.98, 0.98), native(Scalar);
        MIX = "mix": 0.5, MIX, PERCENT;
        PINCH = "pinch": 0., linear(-4., 4.), native(Scalar);
    }
    fx_pitch_shift = "fx.pitch_shift", InsertFx, sidechain 0 {
        SEMITONES = "semitones": 0., linear(-24., 24.), native(Semitones);
        CENTS = "cents": 0., linear(-100., 100.), native(Cents);
        WINDOW_MS = "window_ms": 40., linear(5., 200.), native(Millis);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_sympathetic = "fx.sympathetic", InsertFx, sidechain 0 {
        DECAY_S = "decay_s": 1.5, linear(0.05, 12.), native(Seconds);
        DAMPING = "damping": 0.35, MIX, PERCENT;
        MIX = "mix": 0.25, MIX, PERCENT;
        GAIN_DB = "gain_db": 0., DB, native(Db);
    }
    fx_granular = "fx.granular", InsertFx, sidechain 0 {
        GRAIN_MS = "grain_ms": 80., linear(5., 500.), native(Millis);
        DENSITY = "density": 12., linear(1., 64.), native(Scalar);
        PITCH_ST = "pitch_st": 0., linear(-24., 24.), native(Semitones);
        SPRAY = "spray": 0.25, MIX, PERCENT;
        FREEZE = "freeze": 0., TOGGLE, native(Scalar);
        MIX = "mix": 0.5, MIX, PERCENT;
    }
    fx_stereo = "fx.stereo", InsertFx, sidechain 0 {
        WIDTH = "width": 1., linear(0., 2.), native(Scalar);
        HAAS_MS = "haas_ms": 0., linear(0., 30.), native(Millis);
        MONO_BELOW_HZ = "mono_below_hz": 0., linear(0., 500.), native(Hz);
        PAN = "pan": 0., PAN, native(Scalar);
    }
    fx_drive = "fx.drive", InsertFx, sidechain 0 {
        DRIVE = "drive": 3., linear(0., 36.), native(Scalar);
        MODE = "mode": 0., stepped(4), named(Drive);
        TONE_HZ = "tone_hz": 6000., HZ, native(Hz);
        ASYMMETRY = "asymmetry": 0., PAN, native(Scalar);
        MIX = "mix": 1., MIX, PERCENT;
        OUTPUT_DB = "output_db": 0., DB, native(Db);
        OVERSAMPLE = "oversample": 2., linear(1., 4.), native(Scalar), fixed;
    }
    fx_tape = "fx.tape", InsertFx, sidechain 0 {
        DRIVE = "drive": 0.35, MIX, PERCENT;
        WOW_HZ = "wow_hz": 0.6, linear(0., 4.), native(Hz);
        WOW_DEPTH = "wow_depth": 0.15, MIX, PERCENT;
        FLUTTER_HZ = "flutter_hz": 6., linear(0., 20.), native(Hz);
        FLUTTER_DEPTH = "flutter_depth": 0.08, MIX, PERCENT;
        HISS_DB = "hiss_db": -60., DB, native(Db);
        TONE_HZ = "tone_hz": 12000., HZ, native(Hz);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_spring = "fx.spring", InsertFx, sidechain 0 {
        DECAY = "decay": 0.65, MIX, PERCENT;
        BOING = "boing": 0.3, MIX, PERCENT;
        DAMPING = "damping": 0.4, MIX, PERCENT;
        MIX = "mix": 0.25, MIX, PERCENT;
    }
    fx_rotary = "fx.rotary", InsertFx, sidechain 0 {
        SPEED_HZ = "speed_hz": 6., linear(0.1, 15.), native(Hz);
        HORN_DEPTH = "horn_depth": 0.7, MIX, PERCENT;
        DRUM_DEPTH = "drum_depth": 0.5, MIX, PERCENT;
        DRIVE = "drive": 0.2, MIX, PERCENT;
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_envelope_filter = "fx.envelope_filter", InsertFx, sidechain 0 {
        BASE_HZ = "base_hz": 300., HZ, native(Hz);
        RANGE_HZ = "range_hz": 2400., linear(0., 16000.), native(Hz);
        Q = "q": 2.5, linear(0.2, 20.), native(Scalar);
        ATTACK_MS = "attack_ms": 8., linear(0.5, 250.), native(Millis);
        RELEASE_MS = "release_ms": 120., linear(5., 2000.), native(Millis);
        SENSITIVITY = "sensitivity": 0.7, linear(0., 4.), native(Scalar);
        MODE = "mode": 0., stepped(3), named(Filter);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_bitcrusher = "fx.bitcrusher", InsertFx, sidechain 0 {
        BITS = "bits": 12., linear(1., 24.), native(Scalar);
        DOWNSAMPLE = "downsample": 1., linear(1., 64.), native(Scalar);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_dynamic_eq = "fx.dynamic_eq", InsertFx, sidechain 2 {
        FREQUENCY_HZ = "frequency_hz": 1000., HZ, native(Hz);
        Q = "q": 1.5, linear(0.1, 24.), native(Scalar);
        THRESHOLD_DB = "threshold_db": -18., DB, native(Db);
        RATIO = "ratio": 3., linear(1., 20.), native(Scalar);
        MAX_CUT_DB = "max_cut_db": -6., linear(-24., 24.), native(Db);
        ATTACK_MS = "attack_ms": 10., linear(0.5, 250.), native(Millis);
        RELEASE_MS = "release_ms": 100., linear(5., 2000.), native(Millis);
        MODE = "mode": 0., stepped(3), named(DynamicEq);
        DETECT_MODE = "detect_mode": 0., stepped(2), named(Detector);
    }
    fx_transient = "fx.transient", InsertFx, sidechain 0 {
        ATTACK = "attack": 0., decibel(-36., 36.), native(Db);
        SUSTAIN = "sustain": 0., decibel(-36., 36.), native(Db);
        FAST_MS = "fast_ms": 4., linear(0.5, 50.), native(Millis);
        SLOW_MS = "slow_ms": 120., linear(10., 300.), native(Millis);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_morph_filter = "fx.morph_filter", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ, native(Hz);
        Q = "q": 1.2, linear(0.2, 20.), native(Scalar);
        MORPH = "morph": 0., MIX, PERCENT;
        DRIVE = "drive": 0., linear(0., 32.), native(Db);
        MIX = "mix": 1., MIX, PERCENT;
        PRESET = "preset": 6., stepped(7), named(Morph);
        STEREO_OFFSET = "stereo_offset": 0., linear(-0.5, 0.5), native(Scalar);
    }
    fx_freq_shift = "fx.freq_shift", InsertFx, sidechain 0 {
        SHIFT_HZ = "shift_hz": 0., linear(-2000., 2000.), native(Hz);
        STEREO_OFFSET_HZ = "stereo_offset_hz": 0., linear(-500., 500.), native(Hz);
        FEEDBACK = "feedback": 0., linear(-0.95, 0.95), native(Scalar);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_stutter = "fx.stutter", InsertFx, sidechain 0 {
        ACTIVE = "active": 0., TOGGLE, native(Scalar);
        SLICE_S = "slice_s": 0.125, linear(0.01, 2.), TEMPO_TIME;
        RATE = "rate": 1., linear(-2., 4.), native(Scalar);
        REVERSE = "reverse": 0., TOGGLE, native(Scalar);
        TAPE_STOP = "tape_stop": 0., MIX, PERCENT;
        FEEDBACK = "feedback": 0., linear(0., 0.95), native(Scalar);
        MIX = "mix": 1., MIX, PERCENT;
    }
    fx_gate = "fx.gate", InsertFx, sidechain 0 {
        THRESHOLD_DB = "threshold_db": -40., DB, native(Db);
        RATIO = "ratio": 10., linear(1., 40.), native(Scalar);
        ATTACK_MS = "attack_ms": 2., linear(0.1, 100.), native(Millis);
        HOLD_MS = "hold_ms": 20., linear(0., 500.), native(Millis);
        RELEASE_MS = "release_ms": 80., linear(5., 2000.), native(Millis);
        RANGE_DB = "range_db": -80., DB, native(Db);
    }
}
