//! Shared sink for saved-score check jobs, in-process or in a worker.
use muz_gates::{AcousticCapture, StreamingChecks};
use muz_proto::JobAnalysis;
use muz_render::{
    Capture, CaptureSink, PreparedRender, RenderError, RenderOutput, RenderProgress, RenderRequest,
    RenderScope, Selection,
};
use muz_types::{GateMetric, GateScope};
use std::io;

pub struct CheckSink(pub StreamingChecks);

impl CaptureSink for CheckSink {
    fn streams_master(&self) -> bool {
        true
    }
    fn restart(&mut self) -> io::Result<()> {
        self.0.restart()
    }
    fn append(&mut self, capture: &Capture, l: &[f32], r: &[f32]) -> io::Result<()> {
        let name = match capture {
            Capture::Master => "master",
            Capture::Stem(id) | Capture::Bus(id) => id,
            Capture::Node(_) => return Err(io::Error::other("unexpected node in check capture")),
        };
        self.0.append(name, l, r)
    }
}

pub fn measure(
    prepared: &mut PreparedRender,
    request: &RenderRequest,
    analysis: &JobAnalysis,
    monitor: &dyn Fn(RenderProgress) -> bool,
) -> Result<(RenderOutput, Vec<GateMetric>), RenderError> {
    let mut topology = std::borrow::Cow::Borrowed(&prepared.topology);
    let mut request = request.clone();
    let section = match &request.scope {
        RenderScope::Section { id, .. } => {
            Some(muz_render::resolve_section(&topology.spine, id)?.to_owned())
        }
        _ => None,
    };
    // Desk evaluates Any once, in its whole-piece pass.
    if section.is_some() && matches!(analysis, JobAnalysis::Desk) {
        for decl in &mut topology.to_mut().gates {
            let mut indices = decl.rules.iter();
            decl.rule_locations.retain(|_| {
                indices
                    .next()
                    .is_some_and(|r| r.scope() != Some(&GateScope::Any))
            });
            decl.rules.retain(|r| r.scope() != Some(&GateScope::Any));
        }
    }
    let capture = AcousticCapture::for_render(&topology, section.as_deref());
    request.stems = Selection::Only(capture.tracks);
    request.buses = Selection::Only(capture.buses);
    request.nodes.clear();
    let empty = std::collections::BTreeMap::new();
    let (telemetry, references) = match analysis {
        JobAnalysis::Report { references } => (true, references),
        JobAnalysis::Desk => (false, &empty),
    };
    let error = |error| RenderError::Capture {
        capture: None,
        error,
    };
    let mut sink = CheckSink(
        StreamingChecks::new(
            &topology,
            section.as_deref(),
            prepared.sample_rate,
            telemetry,
            references,
        )
        .map_err(error)?,
    );
    let output = prepared.render_streamed(&request, &mut sink, monitor)?;
    let rows = sink.0.finish(output.start_frame).map_err(error)?;
    Ok((output, rows))
}
