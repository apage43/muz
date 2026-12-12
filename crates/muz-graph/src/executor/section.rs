//! Range renders: an exact entry point that restores persisted checkpoints
//! (or renders the prefix from the beginning and writes them), and an
//! explicitly approximate preview that cold-starts with a pre-roll.
//!
//! Both keep the processing blocks on the grid a render from frame zero
//! uses (multiples of the block size on the timeline), so a range is the
//! same computation as the matching stretch of a full render, not merely a
//! similar one. A range that ends the piece takes the same tail policy as a
//! full render.
use super::*;
use crate::checkpoint_store::{CheckpointIssue, CheckpointIssueKind, CheckpointStore};
use muz_perform::GestureSchedule;
use std::collections::BTreeSet;
use std::ops::Range;

/// Tail chunks start at the range end and are this long, as a full render's.
const TAIL_CHUNK: u64 = 4096;
/// Discarded prefix audio is rendered in pieces of about this many frames
/// (rounded up to a multiple of the block size).
const PREFIX_CHUNK: u64 = 1 << 20;
/// With a progress callback or captures, rendering stops about this often
/// to report and to hand the captured audio on (rounded up to a multiple of
/// the block size; long enough for the parallel pipeline).
const PROGRESS_CHUNK: u64 = 1 << 16;
const MAGIC: &[u8; 8] = b"MZCKPT01";

/// What a range render produces past the end of its range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TailPolicy {
    /// Nothing: the output stops at the range end.
    None,
    /// Exactly `frames` more frames.
    Fixed { frames: u64 },
    /// Up to `max_frames` more frames, stopping once master has stayed
    /// below `peak` for `quiet_frames` consecutive frames. Frames before
    /// timeline frame `quiet_from` (the last scheduled event, typically)
    /// never count as quiet. The stopping frame itself is kept. Only master
    /// decides: requested stems and node captures are cut to the same
    /// length, so asking for them never changes the length of master.
    UntilSilent {
        max_frames: u64,
        quiet_from: u64,
        quiet_frames: u64,
        peak: f32,
    },
}

/// Receives a range render's track stems or node outputs while it renders,
/// in timeline order, a stretch of at most 65 536 frames at a time, so a long
/// render never holds a whole capture. A map collects them in memory.
pub trait CaptureSink {
    /// The nodes whose outputs to capture, when the sink takes node captures.
    fn nodes(&self) -> Vec<NodeId> {
        Vec::new()
    }
    /// Appends `left` and `right` (of equal length) to `output`
    /// ([`GraphOutput::Stem`] or [`GraphOutput::Node`]). Returning `false`
    /// stops the render with [`GraphError::CaptureFailed`]; the sink keeps
    /// the reason.
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool;
}

fn append_to(buffer: &mut StereoBuffer, left: &[f32], right: &[f32]) {
    buffer.0.extend_from_slice(left);
    buffer.1.extend_from_slice(right);
}

/// Collects every track stem.
impl CaptureSink for BTreeMap<String, StereoBuffer> {
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool {
        if let GraphOutput::Stem(track) = output {
            append_to(self.entry(track.clone()).or_default(), left, right);
        }
        true
    }
}

/// Collects the outputs of the nodes it holds keys for.
impl CaptureSink for BTreeMap<NodeId, StereoBuffer> {
    fn nodes(&self) -> Vec<NodeId> {
        self.keys().copied().collect()
    }
    fn append(&mut self, output: &GraphOutput, left: &[f32], right: &[f32]) -> bool {
        if let GraphOutput::Node(node) = output {
            append_to(self.entry(*node).or_default(), left, right);
        }
        true
    }
}

/// A timeline range to render, its tail, and which outputs to capture.
pub struct RangeRequest<'a> {
    pub range: Range<u64>,
    pub tail: TailPolicy,
    /// Stream the kept master to this sink, leaving the returned buffer empty.
    pub master_sink: Option<&'a mut dyn CaptureSink>,
    /// Every track's stem goes here (as in the other offline entry points).
    pub stems: Option<&'a mut dyn CaptureSink>,
    /// The outputs of the sink's [`CaptureSink::nodes`] go here.
    pub node_captures: Option<&'a mut dyn CaptureSink>,
    /// Optional full-tail node captures for populating the on-disk stem cache.
    /// Unlike `node_captures`, when `TailPolicy::UntilSilent` stops `master` early,
    /// these buffers continue capturing up to `max_frames` (or until all needed
    /// nodes report silence) so cached stems stay bit-exact even if a later mix
    /// boosts downstream gain.
    pub stem_captures: Option<&'a mut BTreeMap<NodeId, StereoBuffer>>,
    /// Called with the timeline frame reached, at least every 65 536 frames
    /// of prefix and range and every 4096 frames of tail; returning `false`
    /// stops the render with [`GraphError::Cancelled`]. Reporting does not
    /// change the audio.
    pub progress: Option<&'a dyn Fn(u64) -> bool>,
}
impl<'a> RangeRequest<'a> {
    pub fn new(range: Range<u64>) -> Self {
        Self {
            range,
            tail: TailPolicy::None,
            master_sink: None,
            stems: None,
            node_captures: None,
            stem_captures: None,
            progress: None,
        }
    }
    pub fn tail(mut self, tail: TailPolicy) -> Self {
        self.tail = tail;
        self
    }
    pub fn stems(mut self, stems: &'a mut dyn CaptureSink) -> Self {
        self.stems = Some(stems);
        self
    }
    pub fn node_captures(mut self, captures: &'a mut dyn CaptureSink) -> Self {
        self.node_captures = Some(captures);
        self
    }
    pub fn stem_captures(mut self, captures: &'a mut BTreeMap<NodeId, StereoBuffer>) -> Self {
        self.stem_captures = Some(captures);
        self
    }
    pub fn progress(mut self, progress: &'a dyn Fn(u64) -> bool) -> Self {
        self.progress = Some(progress);
        self
    }
}

/// Where the state at the start of a range came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeStart {
    /// Exact: restored from the persisted checkpoint at timeline frame `frame`
    /// and rendered on from there.
    Checkpoint { frame: u64 },
    /// Exact: rendered from timeline frame zero.
    Beginning,
    /// Approximate: every kernel reset, automation chased, and rendered from
    /// `from_frame`. Anything sounding before it is missing.
    Preview { from_frame: u64 },
}

#[derive(Debug)]
pub struct RangeRender {
    /// Master for the range followed by the kept tail, empty when streamed.
    pub master: StereoBuffer,
    /// Frames of `master` (and of each stem and capture sent to the sinks)
    /// past the range end.
    pub tail_frames: u64,
    pub start: RangeStart,
    /// Checkpoints written to the store by this render.
    pub checkpoints_written: usize,
    /// Identity of the candidate on the block containing the requested start,
    /// whether restored, absent, or first written by this run.
    pub requested_prefix: Option<u64>,
    /// Store problems met on the way. None of them changes the audio.
    pub issues: Vec<CheckpointIssue>,
}
impl RangeRender {
    /// Whether the output is sample-identical to the same stretch of a full render.
    pub fn is_exact(&self) -> bool {
        !matches!(self.start, RangeStart::Preview { .. })
    }
}

/// Rendered PCM of a stretch of the timeline.
struct Pcm {
    master: StereoBuffer,
    stems: Option<BTreeMap<String, StereoBuffer>>,
    nodes: Option<BTreeMap<NodeId, StereoBuffer>>,
}
impl Pcm {
    fn empty_like(stems: bool, nodes: Option<Vec<NodeId>>) -> Self {
        Self {
            master: Default::default(),
            stems: stems.then(BTreeMap::new),
            nodes: nodes.map(|ids| ids.into_iter().map(|id| (id, Default::default())).collect()),
        }
    }
    fn template(&self) -> Self {
        Self::empty_like(
            self.stems.is_some(),
            self.nodes
                .as_ref()
                .map(|nodes| nodes.keys().copied().collect()),
        )
    }
    fn len(&self) -> usize {
        self.master.0.len()
    }
    /// Whether master is below `peak` at frame `i`.
    fn quiet_at(&self, i: usize, peak: f32) -> bool {
        let (l, r) = &self.master;
        l.get(i).is_none_or(|x| x.abs() < peak) && r.get(i).is_none_or(|x| x.abs() < peak)
    }
}

/// Where a range render's output goes: master to memory or a sink, stems and
/// node captures to their sinks as each stretch is rendered.
struct Output<'s, 'a> {
    master: StereoBuffer,
    master_sink: Option<&'s mut (dyn CaptureSink + 'a)>,
    stems: Option<&'s mut (dyn CaptureSink + 'a)>,
    nodes: Option<&'s mut (dyn CaptureSink + 'a)>,
    stem_captures: Option<&'s mut BTreeMap<NodeId, StereoBuffer>>,
}
impl Output<'_, '_> {
    /// An empty chunk of the shape this output captures.
    fn template(&self) -> Pcm {
        let mut node_ids: BTreeSet<NodeId> = BTreeSet::new();
        let mut has_nodes = false;
        if let Some(sink) = self.nodes.as_ref() {
            has_nodes = true;
            node_ids.extend(sink.nodes());
        }
        if let Some(captures) = self.stem_captures.as_ref()
            && !captures.is_empty()
        {
            has_nodes = true;
            node_ids.extend(captures.keys().copied());
        }
        Pcm::empty_like(
            self.stems.is_some(),
            has_nodes.then(|| node_ids.into_iter().collect()),
        )
    }
    fn stem_capture_ids(&self) -> Option<Vec<NodeId>> {
        let captures = self.stem_captures.as_ref()?;
        (!captures.is_empty()).then(|| captures.keys().copied().collect())
    }
    fn slice<'b>((l, r): &'b StereoBuffer, range: &Range<usize>) -> (&'b [f32], &'b [f32]) {
        let end = range.end.min(l.len()).min(r.len());
        let start = range.start.min(end);
        (&l[start..end], &r[start..end])
    }
    /// Appends only `stem_captures` for frames `range` of `chunk`.
    fn extend_stem_captures(&mut self, chunk: &Pcm, range: Range<usize>) {
        if let (Some(captures), Some(source)) =
            (self.stem_captures.as_deref_mut(), chunk.nodes.as_ref())
        {
            for (id, dst) in captures.iter_mut() {
                if let Some(buffer) = source.get(id) {
                    let (l, r) = Self::slice(buffer, &range);
                    append_to(dst, l, r);
                }
            }
        }
    }
    /// Hands on frames `range` of `chunk`.
    fn extend(&mut self, chunk: &Pcm, range: Range<usize>) -> Result<(), GraphError> {
        let send = |sink: &mut dyn CaptureSink, output: GraphOutput, buffer: &StereoBuffer| {
            let (l, r) = Self::slice(buffer, &range);
            if sink.append(&output, l, r) {
                Ok(())
            } else {
                Err(GraphError::CaptureFailed { output })
            }
        };
        if let Some(sink) = self.master_sink.as_deref_mut() {
            send(sink, GraphOutput::Master, &chunk.master)?;
        } else {
            let (l, r) = Self::slice(&chunk.master, &range);
            append_to(&mut self.master, l, r);
        }
        if let (Some(sink), Some(source)) = (self.stems.as_deref_mut(), chunk.stems.as_ref()) {
            for (name, buffer) in source {
                send(sink, GraphOutput::Stem(name.clone()), buffer)?;
            }
        }
        if let (Some(sink), Some(source)) = (self.nodes.as_deref_mut(), chunk.nodes.as_ref()) {
            for (id, buffer) in source {
                send(sink, GraphOutput::Node(*id), buffer)?;
            }
        }
        self.extend_stem_captures(chunk, range);
        Ok(())
    }
}

/// A persisted checkpoint could not be used.
enum Unusable {
    Issue(CheckpointIssueKind),
    Graph(GraphError),
}

/// Writes checkpoints for one graph key.
struct Writer<'a> {
    store: &'a CheckpointStore,
    key: u64,
    existing: BTreeSet<u64>,
    prefixes: BTreeMap<u64, u64>,
    /// Cleared after a kernel failed to snapshot.
    enabled: bool,
}

fn block_floor(frame: u64, block: usize) -> u64 {
    frame - frame % block as u64
}

/// `frames` rounded up to a whole number of blocks.
fn whole_blocks(frames: u64, block: usize) -> u64 {
    frames.div_ceil(block as u64).saturating_mul(block as u64)
}

impl GraphExecutor {
    /// Renders timeline frames `request.range` exactly: the output is
    /// sample-identical to the same frames of a render from frame zero, and,
    /// with a tail policy, to the tail of a full render ending at
    /// `range.end`.
    ///
    /// With a store, the nearest valid checkpoint at or before the range
    /// start is restored and rendering continues from it; checkpoints are
    /// written every [`CheckpointStore::interval_frames`] on the way and at
    /// the block containing the range start. Without one, or with no usable
    /// checkpoint, the prefix is rendered from frame zero. Either way the
    /// executor is reset first. A graph containing a node whose state cannot
    /// be checkpointed exactly (an un-frozen external plugin) is always
    /// rendered from frame zero. Store problems never change the audio; they
    /// are listed in [`RangeRender::issues`].
    ///
    /// The store key covers the topology, device configuration, scheduled
    /// events, frozen stems and source digests, but not the contents of
    /// asset files: build the executor with
    /// [`Self::with_source_digests`] carrying a digest of every file a
    /// kernel reads, or a checkpoint taken before the file changed is
    /// restored.
    pub fn render_exact(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        request: RangeRequest<'_>,
        store: Option<&CheckpointStore>,
    ) -> Result<RangeRender, GraphError> {
        check_range(&request.range)?;
        self.clear_live_overrides();
        self.reset_all(rate);
        let body_from = block_floor(request.range.start, self.block_frames);
        let mut issues = Vec::new();
        let mut writer = None;
        if let Some(store) = store {
            match self.checkpoint_blocker() {
                Some(kind) => issues.push(CheckpointIssue {
                    path: store.dir().to_path_buf(),
                    kind,
                }),
                None => {
                    let key = self.checkpoint_key(schedule, rate, store.salt());
                    writer = Some(Writer {
                        store,
                        key,
                        existing: BTreeSet::new(),
                        prefixes: BTreeMap::new(),
                        enabled: true,
                    });
                }
            }
        }
        let mut start = RangeStart::Beginning;
        let mut position = 0u64;
        let mut cuts = BTreeSet::new();
        if let Some(writer) = &writer {
            let interval = whole_blocks(writer.store.interval_frames(rate), self.block_frames);
            if interval > 0 {
                let mut at = interval;
                while at < request.range.end {
                    cuts.insert(at);
                    at = at.saturating_add(interval);
                }
            }
            cuts.insert(body_from);
            cuts.insert(block_floor(request.range.end, self.block_frames));
            cuts.remove(&0);
        }
        if let Some(writer) = writer.as_mut() {
            let frames = match writer.store.frames(writer.key) {
                Ok(frames) => frames,
                Err(error) => {
                    issues.push(CheckpointIssue {
                        path: writer.store.entry_dir(writer.key),
                        kind: CheckpointIssueKind::Io(error.kind()),
                    });
                    Vec::new()
                }
            };
            let mut candidates = cuts.clone();
            candidates.extend(
                frames
                    .iter()
                    .map(|&(f, _)| f)
                    .filter(|&f| f > 0 && f <= body_from),
            );
            writer.prefixes = self.prefix_keys(schedule, writer.key, &candidates);
            for (frame, prefix) in frames {
                if writer.prefixes.get(&frame) == Some(&prefix) {
                    writer.existing.insert(frame);
                }
            }
            for frame in writer
                .existing
                .range(..=body_from)
                .copied()
                .rev()
                .collect::<Vec<_>>()
            {
                let prefix = writer.prefixes[&frame];
                let path = writer.store.path(writer.key, frame, prefix);
                let bytes = match writer.store.read(writer.key, frame, prefix) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        issues.push(CheckpointIssue {
                            path,
                            kind: CheckpointIssueKind::Io(error.kind()),
                        });
                        continue;
                    }
                };
                match self.restore_persisted(rate, prefix, frame, &bytes) {
                    Ok(()) => {
                        start = RangeStart::Checkpoint { frame };
                        position = frame;
                        break;
                    }
                    Err(Unusable::Graph(error)) => return Err(error),
                    Err(Unusable::Issue(kind)) => {
                        issues.push(CheckpointIssue { path, kind });
                        writer.store.remove(writer.key, frame, prefix);
                        writer.existing.remove(&frame);
                        self.reset_all(rate);
                    }
                }
            }
        }
        cuts.retain(|&at| at > position);
        let requested_prefix = writer
            .as_ref()
            .and_then(|w| w.prefixes.get(&body_from).copied());
        let mut render = self.render_range(schedule, rate, request, position, cuts, writer)?;
        render.requested_prefix = requested_prefix;
        render.start = start;
        render.issues.splice(0..0, issues);
        Ok(render)
    }

    /// Renders `request.range` approximately, for auditioning: every kernel
    /// is reset and rendering starts `pre_roll_frames` before the range (on
    /// the block grid) with automation chased there. Notes and tails from
    /// before that point are missing and free-running modulators start from
    /// their reset phase, so the output is not a slice of the full render.
    /// Never reads or writes checkpoints.
    pub fn render_preview(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        request: RangeRequest<'_>,
        pre_roll_frames: u64,
    ) -> Result<RangeRender, GraphError> {
        check_range(&request.range)?;
        self.clear_live_overrides();
        self.reset_all(rate);
        let from = block_floor(
            request.range.start.saturating_sub(pre_roll_frames),
            self.block_frames,
        );
        let mut render = self.render_range(schedule, rate, request, from, BTreeSet::new(), None)?;
        render.start = RangeStart::Preview { from_frame: from };
        Ok(render)
    }

    /// Renders from `position` (where the executor's stream stands, or a
    /// fresh stream) through the range and its tail. Stops at every cut and
    /// writes a checkpoint there when a writer is given.
    fn render_range(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        request: RangeRequest<'_>,
        mut position: u64,
        cuts: BTreeSet<u64>,
        mut writer: Option<Writer<'_>>,
    ) -> Result<RangeRender, GraphError> {
        let RangeRequest {
            range,
            tail,
            master_sink,
            stems,
            node_captures,
            stem_captures,
            progress,
        } = request;
        let capturing = master_sink.is_some()
            || stems.is_some()
            || node_captures.is_some()
            || stem_captures.as_ref().is_some_and(|m| !m.is_empty());
        let body_from = block_floor(range.start, self.block_frames).max(position);
        let progress_chunk = whole_blocks(PROGRESS_CHUNK, self.block_frames);
        let prefix_chunk = whole_blocks(PREFIX_CHUNK, self.block_frames);
        let mut issues = Vec::new();
        let mut written = 0;
        let mut stops = cuts.clone();
        stops.insert(body_from);
        stops.insert(range.end);
        if progress.is_some() || capturing {
            let mut at = (position / progress_chunk + 1) * progress_chunk;
            while at < range.end {
                stops.insert(at);
                at += progress_chunk;
            }
        }
        stops.retain(|&at| at > position);
        let report = |frame: u64| match progress {
            Some(progress) if !progress(frame) => Err(GraphError::Cancelled),
            _ => Ok(()),
        };
        // Reserve the range only if the caller needs the entire buffer.
        let frames = (range.end - range.start).saturating_add(match tail {
            TailPolicy::Fixed { frames } => frames,
            _ => 0,
        }) as usize;
        let mut output = Output {
            master: if master_sink.is_some() {
                Default::default()
            } else {
                (Vec::with_capacity(frames), Vec::with_capacity(frames))
            },
            master_sink,
            stems,
            nodes: node_captures,
            stem_captures,
        };
        let template = output.template();
        // The body begins on the block containing the range start; the frames
        // before the range start are not handed on.
        let mut skip = (range.start - body_from) as usize;
        for stop in stops {
            if stop <= body_from {
                while position < stop {
                    let to = stop.min(position.saturating_add(prefix_chunk));
                    self.try_render_scheduled(schedule, rate, position, (to - position) as usize)?;
                    position = to;
                }
            } else {
                let chunk = self.render_chunk(schedule, rate, position, stop, &template)?;
                let from = skip.min(chunk.len());
                skip -= from;
                output.extend(&chunk, from..chunk.len())?;
                position = stop;
            }
            report(stop)?;
            if let Some(writer) = writer.as_mut()
                && writer.enabled
                && cuts.contains(&stop)
                && !writer.existing.contains(&stop)
            {
                let prefix = writer.prefixes[&stop];
                match self.encode_checkpoint(rate, prefix, stop) {
                    Ok(bytes) => match writer.store.write(writer.key, stop, prefix, &bytes) {
                        Ok(()) => {
                            written += 1;
                            writer.existing.insert(stop);
                        }
                        Err(error) => issues.push(CheckpointIssue {
                            path: writer.store.path(writer.key, stop, prefix),
                            kind: CheckpointIssueKind::Io(error.kind()),
                        }),
                    },
                    Err((node, error)) => {
                        writer.enabled = false;
                        issues.push(CheckpointIssue {
                            path: writer.store.dir().to_path_buf(),
                            kind: CheckpointIssueKind::Snapshot { node, error },
                        });
                    }
                }
            }
        }
        let tail_frames =
            self.render_tail(schedule, rate, range.end, tail, &mut output, &report)?;
        Ok(RangeRender {
            master: output.master,
            tail_frames,
            start: RangeStart::Beginning,
            checkpoints_written: written,
            requested_prefix: None,
            issues,
        })
    }

    /// Renders timeline frames `from..to`, continuing the stream when it
    /// stands at `from` and opening a fresh one (with automation chased at
    /// `from`) otherwise, as [`Self::try_render_scheduled`] does.
    fn render_chunk(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        from: u64,
        to: u64,
        template: &Pcm,
    ) -> Result<Pcm, GraphError> {
        let frames = (to - from) as usize;
        let mut chunk = template.template();
        if chunk.stems.is_none() && chunk.nodes.is_none() {
            chunk.master = self.try_render_scheduled(schedule, rate, from, frames)?;
            return Ok(chunk);
        }
        let fresh = self.aligned_next != Some(from);
        let origin = if fresh { from } else { self.origin };
        chunk.master = self.try_render_with_events_and_nodes(
            &schedule.tempo,
            rate,
            from,
            frames,
            offline::scheduled_events(schedule, origin, fresh),
            chunk.stems.as_mut(),
            chunk.nodes.as_mut(),
        )?;
        Ok(chunk)
    }

    /// Appends the tail after `end` to `output`; returns its length.
    fn render_tail(
        &mut self,
        schedule: &GestureSchedule,
        rate: u32,
        end: u64,
        tail: TailPolicy,
        output: &mut Output<'_, '_>,
        report: &dyn Fn(u64) -> Result<(), GraphError>,
    ) -> Result<u64, GraphError> {
        let (limit, silence) = match tail {
            TailPolicy::None => return Ok(0),
            TailPolicy::Fixed { frames } => (frames, None),
            TailPolicy::UntilSilent {
                max_frames,
                quiet_from,
                quiet_frames,
                peak,
            } => (max_frames, Some((quiet_from, quiet_frames, peak))),
        };
        let mut done = 0;
        let mut quiet = 0u64;
        let mut stream_pos = end;
        let template = output.template();
        while done < limit {
            let from = end.saturating_add(done);
            let frames = (limit - done).min(TAIL_CHUNK);
            let chunk = self.render_chunk(schedule, rate, from, from + frames, &template)?;
            stream_pos = from.saturating_add(frames);
            let mut keep = frames as usize;
            let mut stop = false;
            if let Some((quiet_from, quiet_frames, peak)) = silence {
                for i in 0..frames as usize {
                    if from + (i as u64) < quiet_from {
                        continue;
                    }
                    quiet = if chunk.quiet_at(i, peak) {
                        quiet + 1
                    } else {
                        0
                    };
                    if quiet >= quiet_frames {
                        keep = i + 1;
                        stop = true;
                        break;
                    }
                }
            }
            output.extend(&chunk, 0..keep)?;
            if stop && keep < frames as usize {
                output.extend_stem_captures(&chunk, keep..frames as usize);
            }
            done += keep as u64;
            report(end.saturating_add(done))?;
            if stop {
                break;
            }
        }
        // If `UntilSilent` stopped master early while full-tail stem captures were
        // requested, finish capturing those stems up to `end + limit` (stopping once
        // all needed nodes have reached `Tail::Silent` past `quiet_from`).
        if let (Some(ids), Some((quiet_from, _, _))) = (output.stem_capture_ids(), silence) {
            let tail_end = end.saturating_add(limit);
            let stem_template = Pcm::empty_like(false, Some(ids));
            while stream_pos < tail_end {
                if stream_pos >= quiet_from
                    && self
                        .slots
                        .iter()
                        .all(|s| !s.needed || s.node.as_ref().is_none_or(|n| n.silent))
                {
                    break;
                }
                let frames = (tail_end - stream_pos).min(TAIL_CHUNK);
                let chunk = self.render_chunk(
                    schedule,
                    rate,
                    stream_pos,
                    stream_pos + frames,
                    &stem_template,
                )?;
                output.extend_stem_captures(&chunk, 0..frames as usize);
                stream_pos = stream_pos.saturating_add(frames);
            }
        }
        Ok(done)
    }

    /// A needed, un-frozen node whose state a checkpoint cannot capture.
    fn checkpoint_blocker(&self) -> Option<CheckpointIssueKind> {
        self.slots.iter().find_map(|slot| {
            let node = slot.node.as_ref()?;
            if !slot.needed || matches!(node.frozen, Some(super::FrozenNode::Output(_))) {
                return None;
            }
            match self.graph.nodes.get(&slot.id)?.horizon {
                RenderHorizon::OpaqueCachedStem { .. }
                | RenderHorizon::ApproximateAudition { .. } => {
                    Some(CheckpointIssueKind::NotCheckpointable { node: slot.id })
                }
                _ => None,
            }
        })
    }

    /// Bind each boundary to all realized events already consumed. Priming
    /// advances the input clock by the graph latency. Include this lookahead
    /// on every node, including sidechains. All ramp and glide payloads are
    /// hashed in full at onset. A late edit can change such an earlier event.
    fn prefix_keys(
        &self,
        schedule: &GestureSchedule,
        key: u64,
        cuts: &BTreeSet<u64>,
    ) -> BTreeMap<u64, u64> {
        use sha2::{Digest, Sha256};
        let mut hashes: Vec<_> = cuts
            .iter()
            .map(|frame| {
                let mut h = Sha256::new();
                h.update(b"mz-checkpoint-prefix-v1");
                h.update(key.to_le_bytes());
                h.update(frame.to_le_bytes());
                h
            })
            .collect();
        for slot in &self.slots {
            let stops = cuts
                .iter()
                .map(|frame| frame.saturating_add(self.total_latency));
            let prefixes = schedule.node_event_prefixes(slot.id, stops);
            for (hash, digest) in hashes.iter_mut().zip(prefixes) {
                hash.update(slot.id.0.to_le_bytes());
                hash.update(digest.to_le_bytes());
            }
        }
        cuts.iter()
            .copied()
            .zip(
                hashes
                    .into_iter()
                    .map(|h| u64::from_le_bytes(h.finalize()[..8].try_into().unwrap())),
            )
            .collect()
    }

    /// Shared namespace for candidate cuts. Includes the complete tempo
    /// map, routing, automation, immutable inputs, block grid, build, live
    /// overrides and frozen audio. Unknown sources retain whole-score keys.
    fn checkpoint_key(&self, schedule: &GestureSchedule, rate: u32, salt: u64) -> u64 {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(b"muz-graph-checkpoint-v2");
        hash.update(crate::identity::audio_digest(
            "render-clock",
            &schedule.tempo,
        ));
        hash.update(salt.to_le_bytes());
        hash.update(rate.to_le_bytes());
        hash.update((self.block_frames as u64).to_le_bytes());
        hash.update(self.total_latency.to_le_bytes());
        for slot in &self.slots {
            hash.update(slot.id.0.to_le_bytes());
            if let Some(inputs) = &self.checkpoint_inputs {
                hash.update(inputs[&slot.id].to_le_bytes());
            } else {
                hash.update(
                    self.graph
                        .node_input_digest(slot.id)
                        .unwrap_or(0)
                        .to_le_bytes(),
                );
                hash.update(schedule.node_event_digest(slot.id).to_le_bytes());
            }
            let latency = self
                .graph
                .nodes
                .get(&slot.id)
                .map_or(0, |n| n.latency_frames);
            hash.update(latency.to_le_bytes());
            hash.update([u8::from(slot.needed)]);
            match slot.node.as_ref().and_then(|node| node.frozen.as_ref()) {
                Some(super::FrozenNode::Output(stem)) => {
                    hash.update([1]);
                    hash.update(stem_digest(stem).to_le_bytes());
                }
                Some(super::FrozenNode::Input { pcm, .. }) => {
                    hash.update([2]);
                    hash.update(stem_digest(pcm).to_le_bytes());
                }
                None => hash.update([0]),
            }
        }
        if !self.render_mix.is_empty() || !self.render_muted_edges.is_empty() {
            hash.update(b"mix");
            for (id, mix) in &self.render_mix {
                hash.update(id.0.to_le_bytes());
                hash.update(mix.gain_scale.to_le_bytes());
                hash.update(mix.pan.to_le_bytes());
                hash.update([u8::from(mix.audible)]);
            }
            hash.update(b"edges");
            for (from, to) in &self.render_muted_edges {
                hash.update(from.0.to_le_bytes());
                hash.update(to.0.to_le_bytes());
            }
        }
        u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap_or_default())
    }

    /// Serialises the executor's state at timeline frame `frame`, which must
    /// be where the offline stream stands.
    fn encode_checkpoint(
        &mut self,
        rate: u32,
        key: u64,
        frame: u64,
    ) -> Result<Vec<u8>, (NodeId, SnapshotError)> {
        let states = self.snapshot_states(rate, BTreeMap::new())?;
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&key.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&frame.to_le_bytes());
        out.extend_from_slice(&self.origin.to_le_bytes());
        put_len(&mut out, self.slots.len());
        for slot in &self.slots {
            out.extend_from_slice(&slot.id.0.to_le_bytes());
            let reset = slot.node.as_ref().is_some_and(|node| node.needs_reset);
            out.push(u8::from(reset));
            let state = states.get(&slot.id).map_or(&[][..], Vec::as_slice);
            put_len(&mut out, state.len());
            out.extend_from_slice(state);
        }
        put_len(&mut out, self.delays.len());
        for delay in &self.delays {
            put_delay(&mut out, delay);
        }
        put_len(&mut out, self.slots.len());
        for slot in &self.slots {
            match &slot.align {
                Some(tap) => {
                    out.push(1);
                    put_delay(&mut out, &tap.delay);
                }
                None => out.push(0),
            }
        }
        use sha2::{Digest, Sha256};
        let sum = Sha256::digest(&out);
        out.extend_from_slice(&sum);
        Ok(out)
    }

    /// Restores a persisted checkpoint written by [`Self::encode_checkpoint`]
    /// for this graph. On failure the executor needs a reset.
    fn restore_persisted(
        &mut self,
        rate: u32,
        key: u64,
        frame: u64,
        bytes: &[u8],
    ) -> Result<(), Unusable> {
        use sha2::{Digest, Sha256};
        let issue = |kind| Err(Unusable::Issue(kind));
        let Some(split) = bytes.len().checked_sub(32) else {
            return issue(CheckpointIssueKind::Corrupt);
        };
        let (body, sum) = bytes.split_at(split);
        if Sha256::digest(body).as_slice() != sum {
            return issue(CheckpointIssueKind::Corrupt);
        }
        let Some(checkpoint) = self.decode_checkpoint(body, key, frame, rate) else {
            return issue(CheckpointIssueKind::Corrupt);
        };
        let checkpoint = match checkpoint {
            Ok(checkpoint) => checkpoint,
            Err(kind) => return issue(kind),
        };
        match self.restore_checked(rate, &checkpoint) {
            Ok(()) => Ok(()),
            Err(Restore::Graph(error)) => Err(Unusable::Graph(error)),
            Err(Restore::Mismatch) => issue(CheckpointIssueKind::Mismatch),
            Err(Restore::Kernel(node, error)) => {
                issue(CheckpointIssueKind::Snapshot { node, error })
            }
        }
    }

    /// `None` when the bytes do not parse; `Some(Err)` when they parse but
    /// describe another graph or position.
    fn decode_checkpoint(
        &self,
        body: &[u8],
        key: u64,
        frame: u64,
        rate: u32,
    ) -> Option<Result<GraphCheckpoint, CheckpointIssueKind>> {
        let mut r = Reader(body);
        if r.take(8)? != MAGIC {
            return None;
        }
        let (found_key, found_rate, found_frame) = (r.u64()?, r.u32()?, r.u64()?);
        let origin = r.u64()?;
        let mismatch = Some(Err(CheckpointIssueKind::Mismatch));
        if (found_key, found_rate, found_frame) != (key, rate, frame) {
            return mismatch;
        }
        if r.len()? != self.slots.len() {
            return mismatch;
        }
        let mut states = BTreeMap::new();
        let mut frozen = BTreeMap::new();
        for slot in &self.slots {
            let id = NodeId(r.u32()?);
            let reset = match r.take(1)?[0] {
                0 => false,
                1 => true,
                _ => return None,
            };
            let len = r.len()?;
            let state = r.take(len)?.to_vec();
            if id != slot.id {
                return mismatch;
            }
            let live = slot.node.as_ref()?.frozen.clone();
            if live.is_some() || reset {
                frozen.insert(id, (live, reset));
            }
            states.insert(id, state);
        }
        if r.len()? != self.delays.len() {
            return mismatch;
        }
        let mut delays = Vec::with_capacity(self.delays.len());
        for live in &self.delays {
            let delay = r.delay()?;
            if delay.ring.len() != live.ring.len() {
                return mismatch;
            }
            delays.push(delay);
        }
        if r.len()? != self.slots.len() {
            return mismatch;
        }
        let mut taps = Vec::with_capacity(self.slots.len());
        for slot in &self.slots {
            let saved = match r.take(1)?[0] {
                0 => None,
                1 => Some(r.delay()?),
                _ => return None,
            };
            let live = slot.align.as_ref().map(|tap| tap.delay.ring.len());
            if saved.as_ref().map(|delay| delay.ring.len()) != live {
                return mismatch;
            }
            taps.push(saved);
        }
        if !r.0.is_empty() {
            return None;
        }
        Some(Ok(GraphCheckpoint {
            input_digests: self.graph.input_digests.clone(),
            rate,
            states,
            frozen,
            delays,
            taps,
            aligned_next: Some(frame),
            live_next: None,
            origin,
            edges: self.graph.edges.clone(),
            nodes: self.graph.nodes.clone(),
        }))
    }
}

fn check_range(range: &Range<u64>) -> Result<(), GraphError> {
    if range.start > range.end {
        return Err(GraphError::InvalidRange {
            start: range.start,
            end: range.end,
        });
    }
    Ok(())
}

/// Content digest of frozen PCM, for the store key.
fn stem_digest((left, right): &StereoBuffer) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ left.len() as u64;
    for (l, r) in left.iter().zip(right) {
        let pair = u64::from(l.to_bits()) | (u64::from(r.to_bits()) << 32);
        hash = (hash.rotate_left(5) ^ pair).wrapping_mul(0x5170_3d3a_3a5b_1d1b);
    }
    hash ^ ((right.len() as u64) << 1)
}

fn put_len(out: &mut Vec<u8>, len: usize) {
    out.extend_from_slice(&(len as u64).to_le_bytes());
}
fn put_delay(out: &mut Vec<u8>, delay: &Delay) {
    put_len(out, delay.ring.len());
    put_len(out, delay.cursor);
    for [l, r] in &delay.ring {
        out.extend_from_slice(&l.to_bits().to_le_bytes());
        out.extend_from_slice(&r.to_bits().to_le_bytes());
    }
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn len(&mut self) -> Option<usize> {
        usize::try_from(self.u64()?).ok()
    }
    fn delay(&mut self) -> Option<Delay> {
        let len = self.len()?;
        let cursor = self.len()?;
        if cursor >= len.max(1) || len > self.0.len() / 8 {
            return None;
        }
        let mut ring = Vec::with_capacity(len);
        for _ in 0..len {
            let l = f32::from_bits(self.u32()?);
            let r = f32::from_bits(self.u32()?);
            ring.push([l, r]);
        }
        Some(Delay { ring, cursor })
    }
}
