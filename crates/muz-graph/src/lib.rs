//! Layer `G` (`muz-graph`): audio/modulation DAG topology, topological wave
//! scheduling, latency-compensation alignment, and four-tier `RenderHorizon`
//! section/stem planning.

use muz_types::{DeviceSpec, NodeId, RenderHorizon};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: NodeId,
    pub path: String,
    pub spec: DeviceSpec,
    pub horizon: RenderHorizon,
    pub latency_frames: u32,
}
