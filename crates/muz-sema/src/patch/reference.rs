//! Patch signal lookup and reference text share the same operator and field tables.
use super::*;
use std::fmt::Write;

type Field = (&'static str, PatchOp, DimType);
static NOTE: &[Field] = &[
    ("freq", PatchOp::NoteFreq, DimType::Hz),
    ("target_freq", PatchOp::TargetFreq, DimType::Hz),
    ("velocity", PatchOp::NoteVelocity, DimType::Ratio),
    ("vel", PatchOp::NoteVelocity, DimType::Ratio),
    ("gate", PatchOp::NoteGate, DimType::Signal),
    ("age", PatchOp::NoteAge, DimType::Seconds),
    ("brightness", PatchOp::NoteExpr { slot: 6 }, DimType::Signal),
    ("pressure", PatchOp::NoteExpr { slot: 7 }, DimType::Signal),
    ("expression", PatchOp::NoteExpr { slot: 2 }, DimType::Signal),
    ("tuning", PatchOp::NoteExpr { slot: 3 }, DimType::Signal),
];
static AUDIO: &[Field] = &[
    ("in_l", PatchOp::AudioInL, DimType::Signal),
    ("left", PatchOp::AudioInL, DimType::Signal),
    ("in_r", PatchOp::AudioInR, DimType::Signal),
    ("right", PatchOp::AudioInR, DimType::Signal),
    ("sample_rate", PatchOp::SampleRate, DimType::Hz),
];
static SONG: &[Field] = &[
    ("beats", PatchOp::SongBeats, DimType::Scalar),
    ("seconds", PatchOp::SongSeconds, DimType::Seconds),
    ("tempo", PatchOp::Tempo, DimType::Bpm),
];
static CONTEXTS: &[(&str, &[Field])] = &[("note", NOTE), ("audio", AUDIO), ("song", SONG)];

pub(super) fn context_fields(root: &str) -> Option<&'static [Field]> {
    CONTEXTS
        .iter()
        .find(|(name, _)| *name == root)
        .map(|(_, fields)| *fields)
}

fn unit(dim: ArgDim) -> &'static str {
    match dim {
        ArgDim::Dimless => "unitless",
        ArgDim::Hz => "Hz",
        ArgDim::Seconds => "seconds",
        ArgDim::ScoreTime => "beats or ticks",
        ArgDim::Bool => "bool",
        ArgDim::DbOrDimless => "dB or number",
        ArgDim::CentsOrScalar => "interval or cents",
        ArgDim::PitchOrDimless => "pitch or MIDI",
        ArgDim::HzSecondsOrDimless => "Hz, seconds or unitless",
        ArgDim::AnyNumeric => "numeric",
    }
}

pub(super) fn signature(name: &str) -> String {
    let Some(op) = op_signature(name) else {
        return name.into();
    };
    let mut args = vec![];
    for a in op.args {
        let kind = match a.kind {
            ArgKind::Signal(dim) => format!("signal<{}>", unit(dim)),
            ArgKind::Const(dim) => format!("constant<{}>", unit(dim)),
            ArgKind::Choice(set) => set.expected().join("|"),
            ArgKind::Table => "constant table".into(),
            ArgKind::DelayHandle => "delay.read node".into(),
        };
        let mut arg = a.name.to_string();
        if let Some(alias) = a.alias {
            write!(arg, "|{alias}").unwrap();
        }
        write!(arg, ": {kind}").unwrap();
        match a.default {
            ArgDefault::Value(v) => write!(arg, " = {v}").unwrap(),
            ArgDefault::NoteFreq => arg.push_str(" = note.freq"),
            ArgDefault::Required => {}
        }
        args.push(arg);
    }
    if op.variadic.is_some() {
        args.push("...".into());
    }
    format!("{name}({})", args.join(", ")).replace('`', "")
}

/// All fields and operators accepted by the signal lowerer.
pub fn signal_reference() -> String {
    let mut out = String::from(
        "## Patch signals\n\nA signal changes during playback. A constant is fixed when the patch is compiled. Pass changing values to signal inputs.\n\n",
    );
    for (root, fields) in CONTEXTS {
        for (field, _, dim) in *fields {
            writeln!(out, "- `{root}.{field}` ({dim})").unwrap();
        }
    }
    out.push_str("\n### Operators\n\nUse `out stereo(left, right)` for a stereo pair or `out stereo(mono)` for both channels. Default numbers use canonical units such as seconds and Hz.\n\n");
    for name in OP_NAMES {
        writeln!(out, "- `{}`", signature(name)).unwrap();
    }
    out.push_str("\n### Lists\n\n`map(range(8), fn(i) => ...)` builds one signal per element, each with its own state. Read the list with `sum(xs)` or `xs[i]`.\n");
    out
}
