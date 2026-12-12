//! Control messages between a desk, supervisor and live worker. Only the
//! worker touches audio devices, plugin instances and live sample buffers.
mod source;
pub use source::{SourceImage, SourceInput};

use muz_types::{NodeId, ParamIdx, ScoreTick, TickSpan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Generation belongs to one worker lifetime. Lease epochs alone can repeat
/// after a daemon restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Epoch {
    pub generation: u64,
    pub client_id: u64,
    pub lease_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub epoch: Epoch,
    /// Contiguous within one worker lifetime, starting at one.
    pub sequence: u64,
    /// Stable across retransmission and reconciliation after restart.
    pub operation: u64,
    pub revision: u64,
    /// Program against which node and parameter numbers are meaningful.
    pub expected_program: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    /// Restore the exact frame at the same rate, otherwise use the score tick.
    pub tick: ScoreTick,
    pub frame: u64,
    pub sample_rate: u32,
    pub playing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mix {
    pub gain_scale: f32,
    pub pan: f32,
    pub audible: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Controls {
    pub mix: BTreeMap<NodeId, Mix>,
    pub muted_edges: BTreeSet<(NodeId, NodeId)>,
    pub score_muted: BTreeSet<NodeId>,
    pub params: BTreeMap<NodeId, BTreeMap<ParamIdx, f32>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginState {
    /// Exact plugin binary, class and program slot identity.
    pub fingerprint: String,
    /// None until the host has returned a complete safe-boundary capture.
    pub capture: Option<Capture>,
    /// The instance may contain edits newer than its last complete capture.
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capture {
    pub operation: u64,
    pub bytes: Vec<u8>,
}

/// One acknowledged program. The desk's draft and pending collaboration
/// records are independent of this copy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub program: u64,
    pub source: SourceImage,
    pub position: Position,
    pub loop_span: Option<TickSpan>,
    pub looping: bool,
    pub exact_seek: bool,
    pub controls: Controls,
    pub plugins: BTreeMap<NodeId, PluginState>,
}

impl State {
    pub fn new(program: u64, source: SourceImage) -> Self {
        Self {
            program,
            source,
            position: Position::default(),
            loop_span: None,
            looping: false,
            exact_seek: false,
            controls: Controls::default(),
            plugins: BTreeMap::new(),
        }
    }
}

/// E is the worker's typed, non-replayable effect (e.g. a note gesture).
/// Persistent controls are absolute so a replacement worker can restore
/// a checkpoint, then reconcile one pending edit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Action<E = ()> {
    Install {
        state: Box<State>,
        gapless: bool,
    },
    Restore(Box<State>),
    SetPlaying(bool),
    Seek(ScoreTick),
    Loop(Option<TickSpan>),
    Looping(bool),
    ExactSeek(bool),
    TrackMix(NodeId, Mix),
    AllMix {
        mix: BTreeMap<NodeId, Mix>,
        muted_edges: BTreeSet<(NodeId, NodeId)>,
    },
    ScoreMuted(BTreeSet<NodeId>),
    Parameter(NodeId, ParamIdx, f32),
    Editor {
        node: NodeId,
        open: bool,
    },
    Capture(NodeId),
    Effect(E),
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Command<E = ()> {
    pub stamp: Stamp,
    pub action: Action<E>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// A graph may be installed before the first period containing its
    /// samples reaches the sink.
    pub installed: u64,
    pub audible: Option<u64>,
    pub position: Position,
    pub dirty_plugins: BTreeSet<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub epoch: Epoch,
    /// Last command completed by this worker.
    pub through: u64,
    /// Increasing even across backwards seeks.
    pub serial: u64,
    pub observation: Observation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub observation: Observation,
    /// Present only for a successfully completed Capture command.
    pub captured: Option<Vec<u8>>,
    /// A known editor or capture refusal consumes its sequence without
    /// changing the program. A lost or uncertain outcome is a Fault.
    pub refusal: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    Timeout,
    Exited(String),
    LostSupervisor,
    Device(String),
    Plugin { node: NodeId, detail: String },
    Load(String),
    InvalidReply,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub stamp: Stamp,
    pub result: Result<Applied, Fault>,
}
