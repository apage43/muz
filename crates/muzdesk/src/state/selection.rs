//! A single selection across the arrangement, mixer, Flow, sketch and review.
//! Indices are valid for one topology only. Rebind by name before swapping it.
use super::{DeskState, FlowDrill, NodeId, SessionTopology, TickSpan};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub track: usize,
    pub device: Option<NodeId>,
    pub bars: Option<TickSpan>,
}

impl Selection {
    pub(super) fn rebind(
        &mut self,
        old: &SessionTopology,
        new: &SessionTopology,
        keep: bool,
        drill: &mut FlowDrill,
    ) {
        let track = keep
            .then(|| old.tracks.get(self.track))
            .flatten()
            .and_then(|t| new.tracks.iter().position(|r| r.track_id == t.track_id));
        self.track = track
            .or_else(|| new.tracks.iter().position(|t| t.part_id.is_some()))
            .unwrap_or(0);
        let rebind_device = |node: NodeId| {
            let before = old.devices.iter().find(|d| d.node_id == node)?;
            new.devices
                .iter()
                .find(|d| d.path == before.path && d.spec.type_id == before.spec.type_id)
                .map(|d| d.node_id)
        };
        self.device = self.device.filter(|_| keep).and_then(rebind_device);
        self.bars = self.bars.filter(|_| keep).and_then(|mut span| {
            span.end = span.end.min(new.spine.sections.last()?.span.end);
            (span.end > span.start).then_some(span)
        });
        *drill = match &*drill {
            _ if !keep => FlowDrill::Piece,
            FlowDrill::Track(_) if track.is_some() => FlowDrill::Track(self.track),
            FlowDrill::Device(node) => {
                rebind_device(*node).map_or(FlowDrill::Piece, FlowDrill::Device)
            }
            FlowDrill::Bus(id) if new.buses.iter().any(|b| &b.bus_id == id) => {
                FlowDrill::Bus(id.clone())
            }
            _ => FlowDrill::Piece,
        };
    }
}

impl DeskState {
    fn focus_track(&mut self, track: usize) -> bool {
        if track >= self.document.topology.tracks.len() || self.selection.track == track {
            return false;
        }
        self.shell.trail = Default::default();
        self.selection.track = track;
        self.selection.device = None;
        if matches!(
            self.shell.flow_drill,
            FlowDrill::Track(_) | FlowDrill::Device(_)
        ) {
            self.shell.flow_drill = FlowDrill::Track(track);
        }
        self.sync_note_scope_from_context();
        true
    }

    pub fn select_track(&mut self, track: usize) {
        if self.focus_track(track) {
            self.on_selection_or_playhead_changed();
            self.sync_keyboard_to_playhead();
        }
    }

    /// The Sketch picker explicitly switches away from the current draft.
    pub fn sketch_pick_track(&mut self, track: usize) {
        self.sketch_view.track_picker_open = false;
        self.focus_track(track.min(self.document.topology.tracks.len().saturating_sub(1)));
        self.reload_sketch_for_target(false);
        self.sync_keyboard_to_playhead();
    }

    pub(super) fn select_device(&mut self, nid: NodeId) {
        if let Some(track) = self
            .strips
            .iter()
            .position(|s| !s.is_bus && (s.node_id == nid || s.chain_nodes.contains(&nid)))
        {
            self.select_track(track);
        }
        self.selection.device = Some(nid);
    }

    pub fn open_inspector_for_node(&mut self, nid: NodeId) {
        self.select_device(nid);
        self.shell.rail = Some(super::Rail::Inspector);
        self.sync_live_bindings();
    }

    pub(crate) fn drill_into(&mut self, target: FlowDrill) {
        self.hovered_flow_node = None;
        match &target {
            FlowDrill::Track(track) => self.select_track(*track),
            FlowDrill::Device(node) => self.select_device(*node),
            _ => {}
        }
        self.shell.flow_drill = target;
    }
}

/// A pointer gesture targets the control pressed in that generation, even
/// when keyboard focus or the inspector changes before release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Control {
    Gain(usize),
    Pan(usize),
    Parameter(usize, usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ControlEdit {
    generation: u64,
    control: Control,
}

impl ControlEdit {
    pub(crate) fn new(generation: u64, control: Control) -> Self {
        Self {
            generation,
            control,
        }
    }
    pub(crate) fn accepts(self, desk: &mut DeskState, phase: rune::Phase) -> bool {
        if self.generation != desk.document.source_generation {
            return false;
        }
        match phase {
            rune::Phase::Down => {
                desk.active_control = Some(self);
                true
            }
            rune::Phase::Move => desk.active_control == Some(self),
            rune::Phase::Up => desk.active_control.take() == Some(self),
        }
    }
}
