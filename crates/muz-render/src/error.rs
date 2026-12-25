//! Typed render errors and warnings. Codes come from the muz-render range
//! (E0520-E0533, W0362-W0369, W0372), plus the instrument coverage warnings
//! W0351-W0353 whose text `coverage.rs` builds and the clipped-file warning
//! W0354; other message text is built here and nowhere else.

use crate::{Capture, CoverageIssue};
use muz_graph::{CheckpointIssue, CheckpointIssueKind, GraphError, GraphOutput};
use muz_kernels::KernelError;
use muz_perform::PerformError;
use muz_plugins::vocal_runner::{VocalError, VocalFallbackReason};
use muz_plugins::{HostError, IsolationError, PluginError};
use muz_types::{DiagCode, Diagnostic};
use muz_types::{GateMetric, GateSeverity, NodeId};
use std::path::PathBuf;
use std::sync::Arc;

/// How an external plugin failed. Nothing stands in for a plugin that
/// failed: the render fails.
#[derive(Clone, Debug)]
pub enum PluginFailure {
    /// The plugin could not be resolved or loaded in this process (an alias
    /// no `plugins.json` names, a module that is not there, a module that
    /// does not load).
    Load(PluginError),
    /// The plugin loaded in this process but could not be activated.
    Activate(HostError),
    /// The plugin was hosted out of process and its host could not start,
    /// could not load it, or crashed, hung or broke protocol while rendering.
    Isolated(Arc<IsolationError>),
    /// The command that starts an out-of-process plugin host could not be
    /// built (the host program could not be found).
    HostCommand(Arc<std::io::Error>),
}

/// Why a render could not be produced.
#[derive(Debug)]
pub enum RenderError {
    /// A part's score could not be performed.
    Perform { part: String, error: PerformError },
    /// A device could not be built (unknown type, missing or unreadable asset).
    Device(KernelError),
    /// Vocal requests could not be built for a part.
    VocalRequest { part: String, message: String },
    /// The vocal backend failed for a part and no fallback was allowed.
    Vocal { part: String, error: VocalError },
    /// The topology does not form a renderable graph.
    Graph(GraphError),
    /// The render produced a NaN or infinite sample.
    NonFinite {
        /// `master`, a track id, or the path of a captured node.
        output: String,
        /// Timeline frame of the first non-finite sample on `output`.
        frame: u64,
        channel: u8,
        /// Path of the earliest device seen producing non-finite output.
        source: Option<String>,
    },
    /// The executor failed for another reason (a kernel panicked, a worker
    /// was lost, an invalid range).
    Render(GraphError),
    UnknownSection {
        query: String,
        available: Vec<String>,
    },
    AmbiguousSection {
        query: String,
        candidates: Vec<String>,
    },
    /// A requested stem or bus is not in the piece.
    UnknownCapture {
        kind: &'static str,
        name: String,
        available: Vec<String>,
    },
    /// A device kept changing its latency while the render was restarted.
    LatencyUnsettled { node: String, attempts: u32 },
    /// A hosted plugin asked to be restarted and could not be reactivated.
    PluginRestart { node: String, message: String },
    /// The caller's progress callback stopped the render.
    Cancelled,
    /// An external plugin could not be used. `reference` is its bundle id,
    /// alias or path.
    Plugin {
        node: String,
        reference: String,
        failure: PluginFailure,
    },
    /// The capture sink could not take a capture (`None`: could not start
    /// the captures over for a restarted render), a file that could not be
    /// written for example.
    Capture {
        capture: Option<Capture>,
        error: std::io::Error,
    },
}

impl RenderError {
    /// The error as a diagnostic that points at no source.
    pub fn to_diagnostic(&self) -> Diagnostic {
        Diagnostic::unplaced(self.code(), self.to_string())
    }

    pub fn code(&self) -> DiagCode {
        match self {
            Self::Perform { .. } => DiagCode::E0520,
            Self::Device(_) => DiagCode::E0521,
            Self::VocalRequest { .. } | Self::Vocal { .. } => DiagCode::E0522,
            Self::Graph(_) => DiagCode::E0523,
            Self::NonFinite { .. } => DiagCode::E0524,
            Self::Render(_) => DiagCode::E0525,
            Self::UnknownSection { .. } => DiagCode::E0526,
            Self::AmbiguousSection { .. } => DiagCode::E0527,
            Self::UnknownCapture { .. } => DiagCode::E0528,
            Self::LatencyUnsettled { .. } => DiagCode::E0529,
            Self::PluginRestart { .. } => DiagCode::E0530,
            Self::Cancelled => DiagCode::E0531,
            Self::Plugin { .. } => DiagCode::E0532,
            Self::Capture { .. } => DiagCode::E0533,
        }
    }

    /// True when the failure is an external file that does not exist on this
    /// machine (an uninstalled sample pack), which `mz check` reports as a
    /// warning.
    pub fn is_missing_external_asset(&self) -> bool {
        match self {
            Self::Device(e) => e.is_missing_external_asset(),
            Self::Plugin {
                failure: PluginFailure::Load(e),
                ..
            } => e.is_not_on_this_machine(),
            _ => false,
        }
    }

    /// A check render that produced a non-finite sample is a failed check
    /// (DESIGN 18), not a crash of the checker: the failing row
    /// `render.non_finite` on the output where it appeared, valued at the
    /// timeline frame of the first bad sample. `None` for every other error.
    pub fn as_failed_check(&self, section: Option<&str>) -> Option<GateMetric> {
        let Self::NonFinite { output, frame, .. } = self else {
            return None;
        };
        let mut metric = GateMetric::new(
            "render.non_finite",
            output.clone(),
            *frame as f64,
            GateSeverity::Fail,
        );
        metric.section = section.map(str::to_owned);
        Some(metric)
    }
}

fn list(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_owned()
    } else {
        items.join(", ")
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Perform { part, error } => write!(f, "performing part `{part}` failed: {error}"),
            Self::Device(error) => write!(f, "{error}"),
            Self::VocalRequest { part, message } => {
                write!(f, "vocal request for part `{part}` failed: {message}")
            }
            Self::Vocal { part, error } => {
                write!(f, "vocal synthesis failed for part `{part}`: {error}")
            }
            Self::Graph(error) => write!(f, "graph compilation failed: {error:?}"),
            Self::NonFinite {
                output,
                frame,
                channel,
                source,
            } => {
                write!(
                    f,
                    "non-finite sample on `{output}` at frame {frame} (channel {channel})"
                )?;
                match source {
                    Some(node) => write!(f, ", first seen at `{node}`"),
                    None => Ok(()),
                }
            }
            Self::Render(error) => write!(f, "render failed: {error:?}"),
            Self::UnknownSection { query, available } => write!(
                f,
                "unknown section `{query}`; available sections: {}",
                list(available)
            ),
            Self::AmbiguousSection { query, candidates } => write!(
                f,
                "section `{query}` is ambiguous; specify one of: {}",
                candidates.join(", ")
            ),
            Self::UnknownCapture {
                kind,
                name,
                available,
            } => write!(f, "unknown {kind} `{name}`; available: {}", list(available)),
            Self::LatencyUnsettled { node, attempts } => write!(
                f,
                "latency of `{node}` did not settle after {attempts} render restarts"
            ),
            Self::PluginRestart { node, message } => {
                write!(f, "restarting plugin `{node}` failed: {message}")
            }
            Self::Cancelled => write!(f, "render cancelled"),
            Self::Capture {
                capture: Some(capture),
                error,
            } => write!(f, "writing {capture} failed: {error}"),
            Self::Capture {
                capture: None,
                error,
            } => write!(f, "restarting captures failed: {error}"),
            Self::Plugin {
                node,
                reference,
                failure,
            } => {
                write!(f, "external plugin `{reference}` on `{node}` ")?;
                match failure {
                    PluginFailure::Load(e) if e.is_not_on_this_machine() => {
                        write!(f, "is not installed on this machine ({e})")
                    }
                    PluginFailure::Load(e) => write!(f, "could not be loaded ({e})"),
                    PluginFailure::Activate(e) => write!(f, "failed to activate ({e})"),
                    PluginFailure::HostCommand(e) => write!(
                        f,
                        "could not be hosted: plugin host executable not found ({e})"
                    ),
                    PluginFailure::Isolated(e) => match &**e {
                        IsolationError::Spawn { program, source } => write!(
                            f,
                            "could not be hosted: starting `{} plugin-host` failed ({source})",
                            program.display()
                        ),
                        IsolationError::Load { detail } => {
                            write!(f, "could not be loaded ({detail})")
                        }
                        other => write!(f, "failed in its isolated plugin host ({other})"),
                    },
                }
            }
        }
    }
}

impl std::error::Error for RenderError {}

impl From<KernelError> for RenderError {
    fn from(error: KernelError) -> Self {
        Self::Device(error)
    }
}

/// Something about the render the caller should report.
#[derive(Clone, Debug, PartialEq)]
pub enum RenderWarning {
    /// An automation target on an external plugin could not be resolved.
    PluginAutomation { message: String },
    /// A part with lyrics was sung by the built-in formant voice.
    VocalBuiltin {
        part: String,
        reason: VocalFallbackReason,
    },
    /// The external vocal backend failed and the built-in voice stood in, as
    /// the caller allowed.
    VocalBackendFailed { part: String, message: String },
    /// The piece has no tracks: each listed part plays on `synth.studio`.
    AutoInstrumented { parts: Vec<String> },
    /// The checkpoint store could not be opened; the section was rendered
    /// from the start.
    CheckpointStoreUnavailable {
        dir: PathBuf,
        kind: std::io::ErrorKind,
    },
    /// A checkpoint problem that did not change the audio.
    Checkpoint {
        issue: CheckpointIssue,
        owner: Option<String>,
        source: Option<(String, muz_types::ByteSpan)>,
    },
    /// A part could not be performed and is silent; only a caller that asked
    /// to keep going (live playback) gets this instead of an error.
    PartNotPerformed {
        part: String,
        track: String,
        error: PerformError,
    },
    /// Live playback could not prepare a vocal preview for a part; the
    /// built-in vocal synth plays its notes instead.
    VocalPreviewUnavailable { part: String, message: String },
    /// A sampled instrument was sent `count` notes in the rendered window that
    /// nothing in it answers (no zone, region or pad), on MIDI `keys`.
    UnansweredNotes {
        device: String,
        count: u64,
        keys: Vec<u8>,
        /// When some of those keys are mapped but were struck after a
        /// keyswitch that selects no articulation: which.
        keyswitch: Option<KeyswitchMiss>,
    },
    /// `count` events for a hosted plugin were lost because a block had no room
    /// for them. Parameter, expression and controller events go first; only an
    /// extreme flood costs notes, a note-off among them.
    PluginEventsDropped { device: String, count: u64 },
    /// A track's instrument does not do something its part asks for.
    Coverage(CoverageIssue),
    /// `samples` samples written to the `bits`-bit integer file `path` were
    /// beyond full scale and stored at full scale.
    Clipped {
        path: PathBuf,
        samples: u64,
        bits: u16,
    },
}

/// Unanswered notes on keys the program maps, struck after keyswitches that
/// select none of its articulations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyswitchMiss {
    /// The keyswitches, ascending.
    pub switches: Vec<u8>,
    /// The mapped keys struck after them, ascending.
    pub keys: Vec<u8>,
    /// The program's keyswitches, ascending.
    pub articulations: Vec<u8>,
}

impl RenderWarning {
    pub fn code(&self) -> DiagCode {
        match self {
            Self::PluginAutomation { .. } => DiagCode::W0362,
            Self::VocalBuiltin { .. } => DiagCode::W0363,
            Self::VocalBackendFailed { .. } => DiagCode::W0364,
            Self::AutoInstrumented { .. } => DiagCode::W0365,
            Self::CheckpointStoreUnavailable { .. } | Self::Checkpoint { .. } => DiagCode::W0366,
            Self::PartNotPerformed { .. } => DiagCode::W0367,
            Self::VocalPreviewUnavailable { .. } => DiagCode::W0368,
            Self::UnansweredNotes { .. } => DiagCode::W0369,
            Self::PluginEventsDropped { .. } => DiagCode::W0372,
            Self::Coverage(issue) => issue.code(),
            Self::Clipped { .. } => DiagCode::W0354,
        }
    }

    /// Preserve the written constructor of the blocking processor.
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut d = Diagnostic::unplaced(self.code(), self.to_string());
        if let Self::Checkpoint {
            source: Some((file, span)),
            ..
        } = self
        {
            d.file.clone_from(file);
            d.span = *span;
        }
        d
    }
}

impl std::fmt::Display for RenderWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PluginAutomation { message } => write!(f, "{message}"),
            Self::VocalBuiltin { part, reason } => match reason {
                VocalFallbackReason::UnconfiguredBackend { checked_config } => {
                    let checked = checked_config
                        .as_deref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.config/mz/vocals.json".to_owned());
                    write!(
                        f,
                        "part `{part}` uses the built-in voice because no vocal backend is configured (checked `{checked}`), so lyrics will not be intelligible; set `$MZ_VOCAL_BACKEND` or configure `~/.config/mz/vocals.json` (`MZ_VOCAL_BACKEND=builtin` selects the built-in voice explicitly)"
                    )
                }
                VocalFallbackReason::Preview { mixed: true } => write!(
                    f,
                    "part `{part}` mixes cached singing with a built-in preview for uncached phrases"
                ),
                VocalFallbackReason::Preview { mixed: false } => {
                    write!(f, "part `{part}` uses the built-in voice for this preview")
                }
                VocalFallbackReason::ExplicitBuiltin => write!(
                    f,
                    "part `{part}` uses the built-in voice (`builtin` vocal backend selected explicitly)"
                ),
            },
            Self::VocalBackendFailed { part, message } => write!(
                f,
                "vocal backend failed for part `{part}` ({message}); using the built-in voice instead"
            ),
            Self::AutoInstrumented { parts } => write!(
                f,
                "piece declares no tracks; rendering {} on `synth.studio`",
                parts
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::CheckpointStoreUnavailable { dir, kind } => write!(
                f,
                "checkpoint store `{}` is unavailable ({kind}); rendering section from the start",
                dir.display()
            ),
            Self::Checkpoint { issue, owner, .. } => {
                let path = issue.path.display();
                match &issue.kind {
                    CheckpointIssueKind::Io(kind) => {
                        write!(f, "checkpoint `{path}` could not be used ({kind})")
                    }
                    CheckpointIssueKind::Corrupt => {
                        write!(f, "checkpoint `{path}` is corrupt and was removed")
                    }
                    CheckpointIssueKind::Mismatch => write!(
                        f,
                        "checkpoint `{path}` does not match this graph and was removed"
                    ),
                    CheckpointIssueKind::Snapshot { node, error } => {
                        let label = owner.as_deref().unwrap_or("processor");
                        let reason = match error {
                            muz_rt::SnapshotError::UnsupportedByKernel => {
                                "the kernel does not support snapshots".into()
                            }
                            _ => format!("snapshot failed ({error:?})"),
                        };
                        write!(
                            f,
                            "{label} (node {}) prevented checkpoint reuse because {reason}. Exact playback replays the prefix.",
                            node.0
                        )
                    }
                    CheckpointIssueKind::NotCheckpointable { node } => {
                        let label = owner.as_deref().unwrap_or("processor");
                        write!(
                            f,
                            "{label} (node {}) cannot restore exact state. Exact playback replays the prefix.",
                            node.0
                        )
                    }
                }
            }
            Self::PartNotPerformed { part, track, error } => write!(
                f,
                "performing part `{part}` failed: {error}; track `{track}` is silent"
            ),
            Self::VocalPreviewUnavailable { part, message } => write!(
                f,
                "vocal preview unavailable for part `{part}` ({message}); using the built-in voice instead"
            ),
            Self::UnansweredNotes {
                device,
                count,
                keys,
                keyswitch,
            } => {
                let join = |keys: &[u8]| {
                    keys.iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                write!(
                    f,
                    "`{device}` has no sample for {count} note{}, so {} silent (MIDI {})",
                    if *count == 1 { "" } else { "s" },
                    if *count == 1 { "it is" } else { "they are" },
                    join(keys)
                )?;
                if let Some(miss) = keyswitch {
                    let one = miss.switches.len() == 1;
                    write!(
                        f,
                        ": MIDI {} {} mapped, but struck after keyswitch{} {}, which select{} no articulation (the program's keyswitches are {})",
                        join(&miss.keys),
                        if miss.keys.len() == 1 { "is" } else { "are" },
                        if one { "" } else { "es" },
                        join(&miss.switches),
                        if one { "s" } else { "" },
                        join(&miss.articulations),
                    )?;
                }
                Ok(())
            }
            Self::PluginEventsDropped { device, count } => write!(
                f,
                "`{device}` got more events in one block than fit, so {count} of them {} lost",
                if *count == 1 { "was" } else { "were" },
            ),
            Self::Coverage(issue) => write!(f, "{issue}"),
            Self::Clipped {
                path,
                samples,
                bits,
            } => write!(
                f,
                "{samples} sample{} written to `{}` exceeded {bits}-bit full scale and {} clipped; a 32-bit float file keeps them",
                if *samples == 1 { "" } else { "s" },
                path.display(),
                if *samples == 1 { "was" } else { "were" },
            ),
        }
    }
}

/// Maps an executor failure during rendering to a [`RenderError`], naming
/// devices by path.
pub(crate) fn render_failure(error: GraphError, path_of: impl Fn(NodeId) -> String) -> RenderError {
    match error {
        GraphError::NonFiniteOutput {
            output,
            frame,
            channel,
            source,
        } => RenderError::NonFinite {
            output: match output {
                GraphOutput::Master => "master".to_owned(),
                GraphOutput::Stem(track) => track,
                GraphOutput::Node(node) => path_of(node),
            },
            frame,
            channel,
            source: source.map(path_of),
        },
        GraphError::Cancelled => RenderError::Cancelled,
        other => RenderError::Render(other),
    }
}
