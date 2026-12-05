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
use alloc::vec::Vec;

/// One parameter of a built-in device. Its `ParamIdx` is its position in
/// [`BuiltinDevice::params`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BuiltinParam {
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
            $( $name:ident = $id:literal : $default:expr, $scale:expr $(, $fixed:ident)? ; )+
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

catalogue! {
    synth_studio = "synth.studio", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB;
        CUTOFF_HZ = "cutoff_hz": 3200., HZ;
        RESONANCE = "resonance": 0.707, linear(0.1, 30.);
        WAVEFORM = "waveform": 0., stepped(5);
        ATTACK_S = "attack_s": 0.006, linear(0., 10.);
        DECAY_S = "decay_s": 0.12, linear(0., 10.);
        SUSTAIN = "sustain": 0.65, linear(0., 1.);
        RELEASE_S = "release_s": 0.18, linear(0., 20.);
        DRIVE = "drive": 1., linear(0., 32.);
        FILTER_MODE = "filter_mode": 0., stepped(3);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.);
        VIBRATO_SEMITONES = "vibrato_semitones": 0.06, linear(0., 2.);
    }
    synth_drums = "synth.drums", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -6., DB;
    }
    sampler_clean_strat = "sampler.clean_strat", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB;
        CUTOFF_HZ = "cutoff_hz": 3200., HZ;
        RESONANCE = "resonance": 0.707, linear(0.1, 30.);
        WAVEFORM = "waveform": 3., stepped(5);
        ATTACK_S = "attack_s": 0.001, linear(0., 10.);
        DECAY_S = "decay_s": 0.32, linear(0., 10.);
        SUSTAIN = "sustain": 0.03, linear(0., 1.);
        RELEASE_S = "release_s": 0.18, linear(0., 20.);
        DRIVE = "drive": 1., linear(0., 32.);
        FILTER_MODE = "filter_mode": 0., stepped(3);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.);
        VIBRATO_SEMITONES = "vibrato_semitones": 0., linear(0., 2.);
    }
    vocal_synth = "vocal.synth", VocalSynth, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB;
        CUTOFF_HZ = "cutoff_hz": 750., HZ;
        RESONANCE = "resonance": 4., linear(0.1, 30.);
        WAVEFORM = "waveform": 4., stepped(5);
        ATTACK_S = "attack_s": 0.006, linear(0., 10.);
        DECAY_S = "decay_s": 0.12, linear(0., 10.);
        SUSTAIN = "sustain": 0.65, linear(0., 1.);
        RELEASE_S = "release_s": 0.18, linear(0., 20.);
        DRIVE = "drive": 1., linear(0., 32.);
        FILTER_MODE = "filter_mode": 2., stepped(3);
        VIBRATO_HZ = "vibrato_hz": 5., linear(0., 30.);
        VIBRATO_SEMITONES = "vibrato_semitones": 0.06, linear(0., 2.);
    }
    fx_gain = "fx.gain", InsertFx, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        INVERT = "invert": 0., TOGGLE;
    }
    fx_hp = "fx.hp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ;
        Q = "q": 0.707, linear(0.1, 30.);
    }
    fx_lp = "fx.lp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ;
        Q = "q": 0.707, linear(0.1, 30.);
    }
    fx_bp = "fx.bp", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ;
        Q = "q": 0.707, linear(0.1, 30.);
    }
    fx_comp = "fx.comp", InsertFx, sidechain 2 {
        THRESHOLD_DB = "threshold_db": -18., DB;
        RATIO = "ratio": 4., linear(1., 40.);
        ATTACK_MS = "attack_ms": 5., linear(0.01, 500.);
        RELEASE_MS = "release_ms": 80., linear(0.01, 5000.);
        MAKEUP_DB = "makeup_db": 0., DB;
        UPWARD = "upward": 0., TOGGLE;
        UPWARD_THRESHOLD_DB = "upward_threshold_db": -36., DB;
        UPWARD_RATIO = "upward_ratio": 4., linear(1., 20.);
        KNEE_DB = "knee_db": 0., linear(0., 24.);
        MIX = "mix": 1., MIX;
        MAX_UP_DB = "max_up_db": 18., linear(0., 36.);
    }
    fx_amp_crunch = "fx.amp_crunch", InsertFx, sidechain 0 {
        DRIVE = "drive": 3., linear(0., 32.);
        TONE_HZ = "tone_hz": 4500., HZ;
        OUTPUT_DB = "output_db": -6., DB;
    }
    bus_stereo = "bus.stereo", BusFx, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        PAN = "pan": 0., PAN;
    }
    sampler_sfz = "sampler.sfz", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        PAN = "pan": 0., PAN;
        // Override every region's `ampeg_release` / `ampeg_attack` when the
        // program is loaded; a negative value keeps the program's own.
        RELEASE_S = "release_s": -1., linear(-1., 20.), fixed;
        ATTACK_MS = "attack_ms": -1., linear(-1., 500.), fixed;
    }
    sampler_dir = "sampler.dir", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
    }
    synth_waveguide = "synth.waveguide", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": -12., DB;
        FEEDBACK = "feedback": 0.995, MIX;
        DAMPING = "damping": 0.18, MIX;
        EXCITATION = "excitation": 0., stepped(3);
    }
    synth_bowed_string = "synth.bowed_string", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        // 0 violin, 1 viola, 2 cello, 3 contrabass.
        FAMILY = "family": 0., stepped(4);
        // 0 legato, 1 spiccato, 2 marcato, 3 tremolo, 4 pizzicato, 5 detache.
        ARTICULATION = "articulation": 0., stepped(6);
        BOW_FORCE = "bow_force": 1., linear(0., 2.);
        BOW_SPEED = "bow_speed": 1., linear(0., 2.);
        BOW_POS = "bow_pos": 0.125, linear(0.04, 0.28);
        ROSIN = "rosin": 0.28, MIX;
        BRIGHTNESS = "brightness": 4800., HZ;
        VIBRATO_DEPTH = "vibrato_depth": 0.45, linear(0., 1.2);
        VIBRATO_RATE = "vibrato_rate": 5.4, linear(2., 9.);
        MUTE = "mute": 0., MIX;
        ENSEMBLE_SIZE = "ensemble_size": 1., linear(1., 16.);
        ENSEMBLE_SPREAD = "ensemble_spread": 0.55, MIX;
        ENSEMBLE_DETUNE = "ensemble_detune": 6.5, linear(0., 30.);
        ENSEMBLE_TIMING_MS = "ensemble_timing_ms": 12., linear(0., 50.);
        BODY_MIX = "body_mix": 0.85, MIX;
        SEED = "seed": 1., linear(0., 10000.);
        GLIDE_MS = "glide_ms": 55., linear(0., 500.);
    }
    fx_convolution = "fx.convolution", InsertFx, sidechain 0 {
        MIX = "mix": 1., MIX;
        GAIN_DB = "gain_db": 0., DB;
    }
    fx_reverb = "fx.reverb", InsertFx, sidechain 0 {
        FEEDBACK = "feedback": 0.82, MIX;
        DAMPING = "damping": 0.35, MIX;
        MIX = "mix": 0.18, MIX;
        SIZE = "size": 1., linear(0.25, 2.5);
        PRE_DELAY_MS = "pre_delay_ms": 0., linear(0., 500.);
        EARLY = "early": 0., MIX;
        EARLY_MS = "early_ms": 40., linear(1., 100.);
    }
    fx_stage = "fx.stage", InsertFx, sidechain 0 {
        STAGE_X = "stage_x": 0., PAN;
        STAGE_Y = "stage_y": 0.30, MIX;
        ROOM_SIZE = "room_size": 1., linear(0.5, 2.);
        SPOT_MIX = "spot_mix": 0.42, MIX;
        TREE_MIX = "tree_mix": 0.62, MIX;
        OUTRIGGER_MIX = "outrigger_mix": 0.38, MIX;
        EARLY_MIX = "early_mix": 0.36, MIX;
        HALL_MIX = "hall_mix": 0., MIX;
        RT60_S = "rt60_s": 2.2, linear(0.4, 6.);
        DAMPING = "damping": 0.45, MIX;
        WIDTH = "width": 1., linear(0., 1.5);
        GAIN_DB = "gain_db": 0., DB;
    }
    fx_delay = "fx.delay", InsertFx, sidechain 0 {
        TIME_S = "time_s": 0.25, linear(0., 2.);
        FEEDBACK = "feedback": 0.35, PAN;
        MIX = "mix": 0.3, MIX;
        PING_PONG = "ping_pong": 0., TOGGLE;
        DAMPING = "damping": 0., MIX;
    }
    fx_eq = "fx.eq", InsertFx, sidechain 0 {
        FREQUENCY_HZ = "frequency_hz": 1000., HZ;
        Q = "q": 0.707, linear(0.1, 32.);
        GAIN_DB = "gain_db": 0., DB;
        MODE = "mode": 0., stepped(4);
    }
    fx_rack = "fx.rack", InsertFx, sidechain 0 {
        MIX = "mix": 1., MIX;
        GAIN_DB = "gain_db": 0., DB;
    }
    synth_kit = "synth.kit", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        PAN = "pan": 0., PAN;
    }
    sampler_zones = "sampler.zones", Instrument, sidechain 0 {
        GAIN_DB = "gain_db": 0., DB;
        PAN = "pan": 0., PAN;
        RELEASE_S = "release_s": 0.035, linear(0., 20.);
        VELOCITY_TRACK = "velocity_track": 1., linear(0., 2.);
        ATTACK_MS = "attack_ms": 2., linear(0., 500.);
    }
    fx_limiter = "fx.limiter", InsertFx, sidechain 0 {
        CEILING_DB = "ceiling_db": -1., DB;
        RELEASE_MS = "release_ms": 60., linear(1., 2000.);
        LOOKAHEAD_MS = "lookahead_ms": 2., linear(0., 20.);
        GAIN_DB = "gain_db": 0., DB;
    }
    fx_chorus = "fx.chorus", InsertFx, sidechain 0 {
        RATE_HZ = "rate_hz": 0.4, linear(0.01, 20.);
        DEPTH_MS = "depth_ms": 5., linear(0., 40.);
        DELAY_MS = "delay_ms": 18., linear(0., 60.);
        FEEDBACK = "feedback": 0., linear(-0.95, 0.95);
        VOICES = "voices": 1., stepped(8);
        SPREAD = "spread": 0.5, MIX;
        MIX = "mix": 0.3, MIX;
    }
    fx_allpass = "fx.allpass", InsertFx, sidechain 0 {
        FREQUENCY_HZ = "frequency_hz": 800., HZ;
        STAGES = "stages": 4., linear(1., 32.);
        FEEDBACK = "feedback": 0.5, linear(-0.98, 0.98);
        MIX = "mix": 0.5, MIX;
        PINCH = "pinch": 0., linear(-4., 4.);
    }
    fx_pitch_shift = "fx.pitch_shift", InsertFx, sidechain 0 {
        SEMITONES = "semitones": 0., linear(-24., 24.);
        CENTS = "cents": 0., linear(-100., 100.);
        WINDOW_MS = "window_ms": 40., linear(5., 200.);
        MIX = "mix": 1., MIX;
    }
    fx_sympathetic = "fx.sympathetic", InsertFx, sidechain 0 {
        DECAY_S = "decay_s": 1.5, linear(0.05, 12.);
        DAMPING = "damping": 0.35, MIX;
        MIX = "mix": 0.25, MIX;
        GAIN_DB = "gain_db": 0., DB;
    }
    fx_granular = "fx.granular", InsertFx, sidechain 0 {
        GRAIN_MS = "grain_ms": 80., linear(5., 500.);
        DENSITY = "density": 12., linear(1., 64.);
        PITCH_ST = "pitch_st": 0., linear(-24., 24.);
        SPRAY = "spray": 0.25, MIX;
        FREEZE = "freeze": 0., TOGGLE;
        MIX = "mix": 0.5, MIX;
    }
    fx_stereo = "fx.stereo", InsertFx, sidechain 0 {
        WIDTH = "width": 1., linear(0., 2.);
        HAAS_MS = "haas_ms": 0., linear(0., 30.);
        MONO_BELOW_HZ = "mono_below_hz": 0., linear(0., 500.);
        PAN = "pan": 0., PAN;
    }
    fx_drive = "fx.drive", InsertFx, sidechain 0 {
        DRIVE = "drive": 3., linear(0., 36.);
        MODE = "mode": 0., stepped(4);
        TONE_HZ = "tone_hz": 6000., HZ;
        ASYMMETRY = "asymmetry": 0., PAN;
        MIX = "mix": 1., MIX;
        OUTPUT_DB = "output_db": 0., DB;
        OVERSAMPLE = "oversample": 2., linear(1., 4.), fixed;
    }
    fx_tape = "fx.tape", InsertFx, sidechain 0 {
        DRIVE = "drive": 0.35, MIX;
        WOW_HZ = "wow_hz": 0.6, linear(0.05, 4.);
        WOW_DEPTH = "wow_depth": 0.15, MIX;
        FLUTTER_HZ = "flutter_hz": 6., linear(2., 20.);
        FLUTTER_DEPTH = "flutter_depth": 0.08, MIX;
        HISS_DB = "hiss_db": -60., DB;
        TONE_HZ = "tone_hz": 12000., HZ;
        MIX = "mix": 1., MIX;
    }
    fx_spring = "fx.spring", InsertFx, sidechain 0 {
        DECAY = "decay": 0.65, MIX;
        BOING = "boing": 0.3, MIX;
        DAMPING = "damping": 0.4, MIX;
        MIX = "mix": 0.25, MIX;
    }
    fx_rotary = "fx.rotary", InsertFx, sidechain 0 {
        SPEED_HZ = "speed_hz": 6., linear(0.1, 15.);
        HORN_DEPTH = "horn_depth": 0.7, MIX;
        DRUM_DEPTH = "drum_depth": 0.5, MIX;
        DRIVE = "drive": 0.2, MIX;
        MIX = "mix": 1., MIX;
    }
    fx_envelope_filter = "fx.envelope_filter", InsertFx, sidechain 0 {
        BASE_HZ = "base_hz": 300., HZ;
        RANGE_HZ = "range_hz": 2400., linear(0., 16000.);
        Q = "q": 2.5, linear(0.2, 20.);
        ATTACK_MS = "attack_ms": 8., linear(0.5, 250.);
        RELEASE_MS = "release_ms": 120., linear(5., 2000.);
        SENSITIVITY = "sensitivity": 0.7, linear(0., 4.);
        MODE = "mode": 0., stepped(3);
        MIX = "mix": 1., MIX;
    }
    fx_bitcrusher = "fx.bitcrusher", InsertFx, sidechain 0 {
        BITS = "bits": 12., linear(1., 24.);
        DOWNSAMPLE = "downsample": 1., linear(1., 64.);
        MIX = "mix": 1., MIX;
    }
    fx_dynamic_eq = "fx.dynamic_eq", InsertFx, sidechain 2 {
        FREQUENCY_HZ = "frequency_hz": 1000., HZ;
        Q = "q": 1.5, linear(0.1, 24.);
        THRESHOLD_DB = "threshold_db": -18., DB;
        RATIO = "ratio": 3., linear(1., 20.);
        MAX_CUT_DB = "max_cut_db": -6., linear(-24., 24.);
        ATTACK_MS = "attack_ms": 10., linear(0.5, 250.);
        RELEASE_MS = "release_ms": 100., linear(5., 2000.);
        MODE = "mode": 0., stepped(3);
    }
    fx_transient = "fx.transient", InsertFx, sidechain 0 {
        ATTACK = "attack": 0., decibel(-36., 36.);
        SUSTAIN = "sustain": 0., decibel(-36., 36.);
        FAST_MS = "fast_ms": 4., linear(0.5, 50.);
        SLOW_MS = "slow_ms": 120., linear(10., 300.);
        MIX = "mix": 1., MIX;
    }
    fx_morph_filter = "fx.morph_filter", InsertFx, sidechain 0 {
        CUTOFF_HZ = "cutoff_hz": 1200., HZ;
        Q = "q": 1.2, linear(0.2, 20.);
        MORPH = "morph": 0., MIX;
        DRIVE = "drive": 0., linear(0., 32.);
        MIX = "mix": 1., MIX;
        PRESET = "preset": 6., stepped(7);
        STEREO_OFFSET = "stereo_offset": 0., linear(-0.5, 0.5);
    }
    fx_freq_shift = "fx.freq_shift", InsertFx, sidechain 0 {
        SHIFT_HZ = "shift_hz": 0., linear(-2000., 2000.);
        STEREO_OFFSET_HZ = "stereo_offset_hz": 0., linear(-500., 500.);
        FEEDBACK = "feedback": 0., linear(-0.95, 0.95);
        MIX = "mix": 1., MIX;
    }
    fx_stutter = "fx.stutter", InsertFx, sidechain 0 {
        ACTIVE = "active": 0., TOGGLE;
        SLICE_S = "slice_s": 0.125, linear(0.01, 2.);
        RATE = "rate": 1., linear(-2., 4.);
        REVERSE = "reverse": 0., TOGGLE;
        TAPE_STOP = "tape_stop": 0., MIX;
        FEEDBACK = "feedback": 0., linear(0., 0.95);
        MIX = "mix": 1., MIX;
    }
    fx_gate = "fx.gate", InsertFx, sidechain 0 {
        THRESHOLD_DB = "threshold_db": -40., DB;
        RATIO = "ratio": 10., linear(1., 40.);
        ATTACK_MS = "attack_ms": 2., linear(0.1, 100.);
        HOLD_MS = "hold_ms": 20., linear(0., 500.);
        RELEASE_MS = "release_ms": 80., linear(5., 2000.);
        RANGE_DB = "range_db": -80., DB;
    }
}
