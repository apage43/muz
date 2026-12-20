//! Which per-note expression lanes (`GestureKind::VoiceExpression` params) each built-in
//! instrument consumes, so callers can diagnose lanes a target would silently ignore.
use muz_types::{PatchOp, PatchProgram};

/// Canonical lane names by `VoiceExpression` param index.
pub const EXPRESSION_LANES: [&str; 8] = [
    "volume",
    "pan",
    "expression",
    "tuning",
    "level",
    "vibrato",
    "brightness",
    "pressure",
];

const NONE: &[u16] = &[];
const VELOCITY_ONLY: &[u16] = &[0];
// Every SFZ program applies these. Brightness (a per-note override of controller 74) and
// pressure (controller 129, channel aftertouch) act only where the program routes those
// controllers: see `sfz_program_lanes` and `SfzKernel::consumed_expression_lanes`.
const SFZ: &[u16] = &[0, 1, 2, 3, 4];
const ZONES: &[u16] = &[0, 1, 2, 3, 4];
const WAVEGUIDE: &[u16] = &[0, 4];
// Kit pads are patch voices: volume, pan and level scale every pad (see `patch_expression_lanes`).
const KIT: &[u16] = &[0, 1, 4];
const ALL: &[u16] = &[0, 1, 2, 3, 4, 5, 6, 7];

/// Lanes the built-in device `type_id` responds to whatever its program, ascending; `None` for
/// ids that are not built-in devices (hosted plugins receive every lane as CLAP note
/// expressions). For `sampler.sfz` and `sampler.dir` this is the set every program consumes;
/// `SfzKernel::program_expression_lanes` adds brightness and pressure for programs that route
/// controllers 74 and 129.
/// `sampler.clean_strat` lists what both its SFZ and its synth fallback consume. For
/// `synth.kit` this is what every pad consumes; a patch pad adds the lanes its program reads.
/// A device instantiated from a patch program consumes `patch_expression_lanes` instead.
pub fn consumed_expression_lanes(type_id: &str) -> Option<&'static [u16]> {
    Some(match type_id {
        "sampler.sfz" | "sampler.dir" => SFZ,
        "sampler.zones" => ZONES,
        "synth.studio" | "vocal.synth" | "sampler.clean_strat" => VELOCITY_ONLY,
        "synth.waveguide" => WAVEGUIDE,
        "synth.string_instrument" | "synth.woodwind" => ALL,
        "synth.kit" => KIT,
        "synth.drums" => NONE,
        id if id.starts_with("fx.") || id.starts_with("bus.") => NONE,
        _ => return None,
    })
}

/// Lanes a patch instrument consumes: volume, pan and level scale every voice, plus each lane
/// the program reads with `NoteExpr`.
pub fn patch_expression_lanes(program: &PatchProgram) -> Vec<u16> {
    let mut lanes = vec![0, 1, 4];
    for op in &program.ops {
        if let PatchOp::NoteExpr { slot } = op {
            lanes.push(u16::from(*slot));
        }
    }
    lanes.retain(|&lane| (lane as usize) < EXPRESSION_LANES.len());
    lanes.sort_unstable();
    lanes.dedup();
    lanes
}

/// Lanes an SFZ program with these region opcode names consumes: `SFZ`, plus brightness when
/// an opcode routes controller 74 and pressure when one routes controller 129. Trigger and
/// gate ranges (`locc`/`hicc`, `on_locc`/`on_hicc`) read the channel controller, not the note.
pub(crate) fn sfz_program_lanes<'a>(opcodes: impl IntoIterator<Item = &'a str>) -> Vec<u16> {
    let routes = |k: &str, cc: &str| {
        k.strip_suffix(cc).is_some_and(|rest| {
            rest.ends_with("cc") && !matches!(rest, "locc" | "hicc" | "on_locc" | "on_hicc")
        })
    };
    let mut lanes = SFZ.to_vec();
    for k in opcodes {
        for (cc, lane) in [("74", 6), ("129", 7)] {
            if routes(k, cc) && !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
    }
    lanes.sort_unstable();
    lanes
}

/// Per-voice pan lane gains, the same law patch voices use: unity at centre.
pub(crate) fn pan_gains(pan: f32) -> [f32; 2] {
    if pan == 0. || pan.is_nan() {
        [1.; 2]
    } else {
        let pan = pan.clamp(-1., 1.);
        [(1. - pan).sqrt(), (1. + pan).sqrt()]
    }
}
