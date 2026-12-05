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
// Brightness reaches SFZ programs as a per-note override of controller 74. Pressure is routed
// to controller 129, which no loadable program can reference yet, so it is not listed.
const SFZ: &[u16] = &[0, 1, 2, 3, 4, 6];
const ZONES: &[u16] = &[0, 1, 2, 3, 4];
const WAVEGUIDE: &[u16] = &[0, 4];
const ALL: &[u16] = &[0, 1, 2, 3, 4, 5, 6, 7];

/// Lanes the built-in device `type_id` responds to, ascending; `None` for ids that are not
/// built-in devices (hosted plugins receive every lane as CLAP note expressions).
/// `sampler.clean_strat` lists what both its SFZ and its synth fallback consume. A device
/// instantiated from a patch program consumes `patch_expression_lanes` instead.
pub fn consumed_expression_lanes(type_id: &str) -> Option<&'static [u16]> {
    Some(match type_id {
        "sampler.sfz" | "sampler.dir" => SFZ,
        "sampler.zones" => ZONES,
        "synth.studio" | "vocal.synth" | "sampler.clean_strat" => VELOCITY_ONLY,
        "synth.waveguide" => WAVEGUIDE,
        "synth.bowed_string" => ALL,
        "synth.drums" | "synth.kit" => NONE,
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

/// Per-voice pan lane gains, the same law patch voices use: unity at centre.
pub(crate) fn pan_gains(pan: f32) -> [f32; 2] {
    if pan == 0. || pan.is_nan() {
        [1.; 2]
    } else {
        let pan = pan.clamp(-1., 1.);
        [(1. - pan).sqrt(), (1. + pan).sqrt()]
    }
}
