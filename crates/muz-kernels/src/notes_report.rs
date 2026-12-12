//! What a sampled instrument does with the notes it is sent.
//!
//! - [`instrument_profile`] reads a device's definition (zone table, kit pads, SFZ source text;
//!   no sample is decoded) and says which keys can start a voice and which per-note expression
//!   lanes it consumes, so static checks can warn before rendering.
//! - [`UnansweredNotes`] counts, while rendering, the notes that no zone, region or pad
//!   answered. It also catches what the definition cannot show: a keyswitch selecting an
//!   articulation that lacks the key, a controller gate, a random or sequence gap.

use crate::{
    KernelError, SfzKernel, consumed_expression_lanes, patch_expression_lanes,
    registry::{sfz_load_error, sfz_program_path},
    sfz_parse,
};
use muz_types::{DeviceInstanceSpec, KitVoiceSource, builtin_device};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Notes an instrument received that no sample zone, SFZ region or kit pad answered, counted
/// while rendering. Clones share one count, so a caller keeps a handle while the boxed kernel
/// renders. Recording is a relaxed atomic add: safe on the audio thread.
#[derive(Clone, Debug, Default)]
pub struct UnansweredNotes(Arc<Counter>);

#[derive(Debug, Default)]
struct Counter {
    count: AtomicU64,
    keys: [AtomicU64; 2],
}

impl UnansweredNotes {
    /// How many notes went unanswered since the kernel was built or [`Self::clear`]ed.
    pub fn count(&self) -> u64 {
        self.0.count.load(Ordering::Relaxed)
    }

    /// The MIDI keys of those notes, ascending.
    pub fn keys(&self) -> Vec<u8> {
        (0..128u8)
            .filter(|&k| {
                self.0.keys[usize::from(k / 64)].load(Ordering::Relaxed) & (1 << (k % 64)) != 0
            })
            .collect()
    }

    pub fn clear(&self) {
        self.0.count.store(0, Ordering::Relaxed);
        for word in &self.0.keys {
            word.store(0, Ordering::Relaxed);
        }
    }

    pub(crate) fn record(&self, key: u8) {
        let key = key.min(127);
        self.0.count.fetch_add(1, Ordering::Relaxed);
        self.0.keys[usize::from(key / 64)].fetch_or(1 << (key % 64), Ordering::Relaxed);
    }
}

/// Keys `lo..=hi` struck at MIDI velocities `lovel..=hivel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyRange {
    pub lokey: u8,
    pub hikey: u8,
    pub lovel: u8,
    pub hivel: u8,
}

/// The keys and velocities that can start a voice, from the instrument's definition alone. It
/// is an upper bound: keyswitches, controller gates and random ranges can still leave a
/// covered note silent at render time (see [`UnansweredNotes`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyCoverage {
    pub ranges: Vec<KeyRange>,
}

impl KeyCoverage {
    /// Whether a note at `pitch_midi` (rounded, as the engine does) and `velocity` (0..1) can
    /// start a voice.
    pub fn answers(&self, pitch_midi: f64, velocity: f32) -> bool {
        let key = pitch_midi.round().clamp(0., 127.) as u8;
        let vel = (velocity.clamp(0., 1.) * 127.).round() as u8;
        self.ranges
            .iter()
            .any(|r| (r.lokey..=r.hikey).contains(&key) && (r.lovel..=r.hivel).contains(&vel))
    }

    fn key(key: u8) -> KeyRange {
        KeyRange {
            lokey: key,
            hikey: key,
            lovel: 0,
            hivel: 127,
        }
    }
}

/// What static checks can know about an instrument before rendering.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstrumentProfile {
    /// Keys that can sound; `None` when every note sounds (synthesisers, patches).
    pub coverage: Option<KeyCoverage>,
    /// Per-note expression lanes (`EXPRESSION_LANES` indices) the instrument consumes,
    /// ascending; `None` for hosted plugins, which receive every lane.
    pub expression_lanes: Option<Vec<u16>>,
    /// The keys that select an articulation, ascending: an SFZ program's keyswitches (each
    /// region's `sw_last` inside its `sw_lokey..sw_hikey`), the bowed string's articulation
    /// keys; empty for an instrument without articulations; `None` for hosted plugins, which
    /// receive every keyswitch.
    pub keyswitches: Option<Vec<u8>>,
}

/// Keys `synth.string_instrument` reads as fallback articulations: 0..=5 and C1..F1 (24..=29).
const STRING_INSTRUMENT_KEYSWITCHES: [u8; 12] = [0, 1, 2, 3, 4, 5, 24, 25, 26, 27, 28, 29];

impl InstrumentProfile {
    /// Whether a keyswitch (a per-note `ks` value or a keyswitch event) at `key` selects an
    /// articulation. Any other key selects none: on a keyswitched program the keyswitched
    /// regions stay silent until a declared key is struck, and on any other instrument it does
    /// nothing. Always true for hosted plugins.
    pub fn keyswitch_selects(&self, key: u8) -> bool {
        self.keyswitches
            .as_ref()
            .is_none_or(|keys| keys.contains(&key))
    }

    /// The lanes of `used` this instrument ignores, ascending and without repeats.
    pub fn unconsumed_lanes(&self, used: impl IntoIterator<Item = u16>) -> Vec<u16> {
        let Some(consumed) = &self.expression_lanes else {
            return Vec::new();
        };
        let mut lanes: Vec<u16> = used
            .into_iter()
            .filter(|lane| !consumed.contains(lane))
            .collect();
        lanes.sort_unstable();
        lanes.dedup();
        lanes
    }
}

/// The [`InstrumentProfile`] of a resolved device instance. SFZ programs are parsed (with their
/// includes) but no sample is read; a program that cannot be parsed is the same
/// [`KernelError`] instantiation would return.
pub fn instrument_profile(instance: &DeviceInstanceSpec) -> Result<InstrumentProfile, KernelError> {
    if let Some(patch) = &instance.patch {
        return Ok(InstrumentProfile {
            coverage: None,
            expression_lanes: Some(patch_expression_lanes(patch)),
            keyswitches: Some(Vec::new()),
        });
    }
    let type_id = instance.spec.type_id.as_str();
    let Some(device) = builtin_device(type_id) else {
        return Ok(InstrumentProfile::default());
    };
    let extra = instance.extra.as_deref();
    let mut lanes = consumed_expression_lanes(type_id).map(<[u16]>::to_vec);
    // A kit's patch pads add the lanes their programs read.
    if let (Some(lanes), Some(kit)) = (&mut lanes, extra.and_then(|e| e.kit.as_ref())) {
        for pad in &kit.voices {
            if let KitVoiceSource::Patch(patch) = &pad.source {
                lanes.extend(patch_expression_lanes(patch));
            }
        }
        lanes.sort_unstable();
        lanes.dedup();
    }
    let coverage = match type_id {
        "sampler.sfz" | "sampler.dir" => true,
        "sampler.clean_strat" => instance.asset_path.is_some(),
        _ => false,
    };
    if coverage {
        let path = sfz_program_path(device, instance)?;
        let opts = extra.and_then(|e| e.sfz_options.as_ref());
        let program = if path.is_dir() {
            sfz_parse::directory(&path)
        } else {
            sfz_parse::parse(
                Some(&path),
                "",
                path.parent().unwrap_or(std::path::Path::new(".")),
                opts.unwrap_or(&Default::default()),
            )
        }
        .map_err(|err| sfz_load_error(device, instance, &path, err))?;
        return Ok(InstrumentProfile {
            coverage: Some(SfzKernel::program_coverage(&program)),
            expression_lanes: Some(SfzKernel::program_lanes(&program)),
            keyswitches: Some(sfz_program_keyswitches(&program)),
        });
    }
    let coverage = match type_id {
        "sampler.zones" => Some(KeyCoverage {
            ranges: extra
                .map_or(&[][..], |e| &e.zones)
                .iter()
                .filter(|z| z.song_seconds.is_none())
                .map(|z| KeyRange {
                    lokey: z.lokey,
                    hikey: z.hikey,
                    lovel: z.lovel,
                    hivel: z.hivel,
                })
                .collect(),
        }),
        "synth.kit" => Some(KeyCoverage {
            ranges: extra
                .and_then(|e| e.kit.as_ref())
                .map_or(&[][..], |kit| &kit.voices)
                .iter()
                .map(|pad| KeyCoverage::key(pad.midi_note))
                .collect(),
        }),
        _ => None,
    };
    let keyswitches = match type_id {
        "synth.string_instrument" => STRING_INSTRUMENT_KEYSWITCHES.to_vec(),
        _ => Vec::new(),
    };
    Ok(InstrumentProfile {
        coverage,
        expression_lanes: lanes,
        keyswitches: Some(keyswitches),
    })
}

/// The articulation keyswitches of a parsed SFZ program, ascending.
fn sfz_program_keyswitches(program: &sfz_parse::Program) -> Vec<u8> {
    let mut keys: Vec<u8> = program
        .regions
        .iter()
        .filter_map(|region| region_switch(&region.ops))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// A region's `sw_last`, when it lies inside its `sw_lokey..sw_hikey` (as the engine reads it).
pub(crate) fn region_switch(ops: &sfz_parse::Opcodes) -> Option<u8> {
    let key = |k: &str| {
        ops.get(k)
            .map(String::as_str)
            .filter(|v| *v != "-1")
            .and_then(sfz_parse::key)
    };
    key("sw_last")
        .filter(|k| (key("sw_lokey").unwrap_or(0)..=key("sw_hikey").unwrap_or(127)).contains(k))
}

/// Keys a parsed SFZ program can answer: each key-triggered region's key and velocity range,
/// plus its articulation keyswitches (a note there selects, it is not lost).
pub(crate) fn sfz_program_coverage(program: &sfz_parse::Program) -> KeyCoverage {
    let mut ranges = Vec::new();
    for region in &program.regions {
        if let Some(k) = region_switch(&region.ops) {
            ranges.push(KeyCoverage::key(k));
        }
        ranges.extend(region_range(region));
    }
    ranges.sort_unstable_by_key(|r| (r.lokey, r.hikey, r.lovel, r.hivel));
    ranges.dedup();
    KeyCoverage { ranges }
}

pub(crate) fn region_range(region: &sfz_parse::SourceRegion) -> Option<KeyRange> {
    let op = |k: &str| region.ops.get(k).map(String::as_str);
    let key = |k: &str| op(k).filter(|v| *v != "-1").and_then(sfz_parse::key);
    let vel = |k: &str, d: u8| op(k).and_then(|v| v.parse::<u8>().ok()).unwrap_or(d);
    let on_cc = region
        .ops
        .keys()
        .any(|k| k.starts_with("on_locc") || k.starts_with("on_hicc"));
    if on_cc || op("key") == Some("-1") || op("hikey") == Some("-1") {
        return None;
    }
    let fixed = key("key");
    Some(KeyRange {
        lokey: fixed.or(key("lokey")).unwrap_or(0),
        hikey: fixed.or(key("hikey")).unwrap_or(127),
        lovel: vel("lovel", 0).min(127),
        hivel: vel("hivel", 127).min(127),
    })
}
