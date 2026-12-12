//! One request in flight per private connection. Only the control thread
//! does I/O. Audio assets cross this boundary as leased references.
use super::*;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

const LIMIT: usize = 128 * 1024 * 1024;
pub(super) fn write(stream: &mut UnixStream, packet: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(packet)?;
    anyhow::ensure!(bytes.len() <= LIMIT, "live control packet exceeds 128 MiB");
    stream.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stream.write_all(&bytes)?;
    Ok(())
}
pub(super) fn read<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> Result<Option<T>> {
    let mut header = [0; 4];
    if stream.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut header[1..])?;
    let n = u32::from_le_bytes(header) as usize;
    anyhow::ensure!(n <= LIMIT, "invalid live control packet size");
    let mut data = vec![0; n];
    stream.read_exact(&mut data)?;
    Ok(Some(serde_json::from_slice(&data)?))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Assets {
    pub digest: String,
    pub frozen: BTreeMap<NodeId, media::FrozenRef>,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Request {
    pub command: Option<Command<Effect>>,
    pub assets: Option<Assets>,
    pub silent: bool,
    pub fast: bool,
}
#[derive(Serialize, Deserialize)]
pub(super) struct Response {
    pub ack: Option<Ack>,
    pub progress: Option<Progress>,
    pub meter: Option<Heartbeat>,
    pub midi: Vec<MidiStatus>,
    pub failure: Option<Fault>,
    pub editors: BTreeSet<NodeId>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(in crate::engine) enum Effect {
    Gesture(NodeId, GestureKind),
    Off,
    Noodle(NodeId, Vec<(i64, i64, u8, f32)>, f64),
    StopNoodle,
    Pair(media::PairRef, u64, f64, bool, bool),
    Trial(bool, u64),
    Side(AbxSide),
    Compare(bool),
    Bounce(Option<media::BounceRef>),
    Frozen(NodeId, Option<media::FrozenRef>),
    Slots(Vec<Option<media::FrozenRef>>),
    Midi(MidiCommand),
}

pub(super) fn mix(m: LiveMixOverride) -> Mix {
    Mix {
        gain_scale: m.gain_scale,
        pan: m.pan,
        audible: m.audible,
    }
}
pub(super) fn local_mix(m: &Mix) -> LiveMixOverride {
    LiveMixOverride {
        gain_scale: m.gain_scale,
        pan: m.pan,
        audible: m.audible,
    }
}
pub(in crate::engine) fn action(cmd: EngineCmd, playing: bool) -> Result<Action<Effect>> {
    use EngineCmd::*;
    Ok(match cmd {
        Play => Action::SetPlaying(true),
        Pause => Action::SetPlaying(false),
        Toggle => Action::SetPlaying(!playing),
        SeekTick(t) => Action::Seek(t),
        SetLoop(s) => Action::Loop(s),
        SetLooping(l) => Action::Looping(l),
        SetSeekMode(m) => Action::ExactSeek(m == SeekMode::Exact),
        SetTrackMix { node_id, mix: m } => Action::TrackMix(node_id, mix(m)),
        SetAllMix {
            overrides,
            muted_edges,
        } => Action::AllMix {
            mix: overrides.into_iter().map(|(k, v)| (k, mix(v))).collect(),
            muted_edges,
        },
        SetDeviceParam {
            node_id,
            param,
            value,
        } => Action::Parameter(node_id, param, value),
        SetScoreMutedNodes(s) => Action::ScoreMuted(s),
        LiveGesture { node_id, kind } => Action::Effect(Effect::Gesture(node_id, kind)),
        AllNotesOff => Action::Effect(Effect::Off),
        PlayNoodleReplay {
            node_id,
            notes,
            bpm,
        } => Action::Effect(Effect::Noodle(node_id, notes, bpm)),
        StopNoodleReplay => Action::Effect(Effect::StopNoodle),
        LoadAbxClips {
            clips,
            generation,
            offset_secs,
            enabled,
            hidden_x_is_b,
        } => Action::Effect(Effect::Pair(
            media::PairRef::save(&clips)?,
            generation,
            offset_secs,
            enabled,
            hidden_x_is_b.0,
        )),
        SetAbxHiddenX(h, g) => Action::Effect(Effect::Trial(h.0, g)),
        SwitchAbx(s) => Action::Effect(Effect::Side(s)),
        SetAbxCompareActive(a) => Action::Effect(Effect::Compare(a)),
        SetCachedBounce(b) => Action::Effect(Effect::Bounce(
            b.as_ref().map(media::BounceRef::save).transpose()?,
        )),
        SetFrozenInput(n, f) => Action::Effect(Effect::Frozen(
            n,
            f.as_ref().map(media::FrozenRef::save).transpose()?,
        )),
        SetFrozenInputs(inputs) => Action::Effect(Effect::Slots(media::save_slots(&inputs)?)),
        Shutdown => Action::Shutdown,
        _ => anyhow::bail!("internal engine message on live control channel"),
    })
}

impl Effect {
    pub(super) fn local(&self) -> Result<EngineCmd> {
        use EngineCmd::*;
        Ok(match self {
            Self::Gesture(n, k) => LiveGesture {
                node_id: *n,
                kind: *k,
            },
            Self::Off => AllNotesOff,
            Self::Noodle(n, notes, bpm) => PlayNoodleReplay {
                node_id: *n,
                notes: notes.clone(),
                bpm: *bpm,
            },
            Self::StopNoodle => StopNoodleReplay,
            Self::Pair(p, g, o, e, h) => LoadAbxClips {
                clips: p.load()?,
                generation: *g,
                offset_secs: *o,
                enabled: *e,
                hidden_x_is_b: HiddenX(*h),
            },
            Self::Trial(h, g) => SetAbxHiddenX(HiddenX(*h), *g),
            Self::Side(s) => SwitchAbx(*s),
            Self::Compare(v) => SetAbxCompareActive(*v),
            Self::Bounce(b) => SetCachedBounce(b.as_ref().map(media::BounceRef::load).transpose()?),
            Self::Frozen(n, f) => {
                SetFrozenInput(*n, f.as_ref().map(media::FrozenRef::load).transpose()?)
            }
            Self::Slots(s) => SetFrozenInputs(media::load_slots(s)?),
            Self::Midi(_) => anyhow::bail!("MIDI configuration requires the hardware owner"),
        })
    }
}
