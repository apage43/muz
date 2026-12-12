use super::*;
use anyhow::ensure;
use muz_gates::{
    AcousticCheckInput, StaticCheckInput, evaluate_acoustic_report, evaluate_static_checks,
    performed_parts,
};
use muz_kernels::write_wav_stereo;
use muz_proto::{
    JobContext, JobWarning, PluginInspection, PluginParamInfo, RenderFailure, RenderJob,
};
use muz_render::{
    Checkpoints, DEFAULT_SAMPLE_RATE, PrepareOptions, PreparedRender, RenderError, RenderOutput,
    RenderRequest, RenderWarning, SectionMode, Selection, VocalFallback, VocalPolicy,
    ensure_renderable_topology,
};
use std::collections::BTreeMap;

/// Keeps the typed render error in the chain under a coded message.
fn render_error(error: RenderError) -> anyhow::Error {
    let message = error.to_diagnostic().to_string();
    anyhow::Error::new(error).context(message)
}

/// Warnings go to the worker's stderr, which the supervisor keeps.
fn emit_warnings(warnings: &[RenderWarning]) {
    for warning in warnings {
        eprintln!("{}", warning.to_diagnostic());
    }
}

pub(super) fn execute(root: &Path, req: DaemonRequest) -> Result<DaemonResponse> {
    execute_with(root, req, &Checkpoints::Default)
}

/// [`execute`] with exact section renders keeping their checkpoints in
/// `checkpoints`.
fn execute_with(
    root: &Path,
    req: DaemonRequest,
    checkpoints: &Checkpoints,
) -> Result<DaemonResponse> {
    let (path, section, preview, fresh) = match &req {
        DaemonRequest::Render(job) => return render_job(root, job),
        DaemonRequest::InspectPlugin { reference, context } => {
            return inspect_plugin_job(reference, context);
        }
        DaemonRequest::ScanPlugins { search_dirs } => {
            return Ok(DaemonResponse::PluginScanCompleted {
                discovered_count: muz_plugins::scan_plugin_paths(
                    &search_dirs.iter().map(PathBuf::from).collect::<Vec<_>>(),
                )
                .len(),
            });
        }
        DaemonRequest::RenderTarget {
            path,
            section,
            preview,
            fresh,
            ..
        } => (path, section.as_deref(), *preview, *fresh),
        DaemonRequest::RunGates { path, section } => (path, section.as_deref(), false, false),
        DaemonRequest::CheckTarget { path } => (path, None, false, false),
        _ => anyhow::bail!("worker.request"),
    };
    // A preview auditions one section; without one it would silently be a
    // full exact render.
    ensure!(!preview || section.is_some(), "render.preview_section");
    let (revision, ws) =
        crate::CollaborationStore::open(root)?.compile_snapshot(Path::new(path))?;
    let plan = muz_perform::PerformancePlan::owned(&ws, ensure_renderable_topology(&ws));
    let gates = matches!(req, DaemonRequest::RunGates { .. });
    let mut metrics = if gates || matches!(req, DaemonRequest::CheckTarget { .. }) {
        // The score rules judge the parts as performed, `with` modifiers included.
        let performed = performed_parts(&plan).map_err(|e| {
            let at = e.at.as_ref().map_or(String::new(), |(file, span)| {
                format!(" (at {file}:{}..{})", span.start, span.end)
            });
            anyhow::anyhow!("error[{}]: {e}{at}", e.code())
        })?;
        evaluate_static_checks(&StaticCheckInput {
            topology: plan.topology(),
            parts: &ws.parts,
            performed: &performed,
            assertions: &ws.check_assertions,
            root_dir: &ws.source.root_dir,
        })
    } else {
        Vec::new()
    };
    if matches!(req, DaemonRequest::CheckTarget { .. }) {
        return Ok(DaemonResponse::GateReport { revision, metrics });
    }

    // Renders and acoustic checks run the shared pipeline: performed events
    // (modifiers and vocals included), the piece's tail, exact sections.
    let options = PrepareOptions {
        vocals: VocalPolicy {
            fresh,
            fallback: VocalFallback::Error,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut prepared = PreparedRender::prepare_planned(plan, &options).map_err(render_error)?;
    emit_warnings(&prepared.warnings);
    let mode = if preview {
        SectionMode::Preview
    } else {
        SectionMode::Exact
    };
    let mut request = match section {
        Some(section) => RenderRequest::section(section, mode),
        None => RenderRequest::full(),
    }
    .fresh_stem_cache(fresh)
    .checkpoints(checkpoints.clone());
    if gates {
        let occurrence = section
            .map(|s| muz_render::resolve_section(&prepared.topology.spine, s))
            .transpose()
            .map_err(render_error)?;
        let capture = muz_gates::AcousticCapture::for_render(&prepared.topology, occurrence);
        request = request
            .stems(Selection::Only(capture.tracks))
            .buses(Selection::Only(capture.buses));
    }
    let output = match prepared.render(&request) {
        Ok(output) => output,
        Err(error) => {
            // A non-finite sample in a gate render is a failed gate.
            let section = section
                .map(|s| muz_render::resolve_section(&prepared.topology.spine, s))
                .transpose()
                .map_err(render_error)?;
            match error.as_failed_check(section).filter(|_| gates) {
                Some(metric) => {
                    eprintln!("{}", error.to_diagnostic());
                    metrics.push(metric);
                    return Ok(DaemonResponse::GateReport { revision, metrics });
                }
                None => return Err(render_error(error)),
            }
        }
    };
    emit_warnings(&output.warnings);
    let topo = prepared.topology.clone();
    drop(prepared);
    let RenderOutput {
        start_frame,
        section,
        master: (left, right),
        mut stems,
        buses,
        ..
    } = output;
    if gates {
        stems.extend(buses);
        metrics.extend(evaluate_acoustic_report(&AcousticCheckInput {
            topology: &topo,
            start_frame,
            section: section.as_deref(),
            sample_rate: DEFAULT_SAMPLE_RATE,
            master: (&left, &right),
            stems: &stems,
            references: &BTreeMap::new(),
        }));
        return Ok(DaemonResponse::GateReport { revision, metrics });
    }
    let DaemonRequest::RenderTarget { out_path, .. } = req else {
        unreachable!()
    };
    let path = PathBuf::from(out_path.unwrap_or_else(|| format!("{}.wav", topo.piece_name)));
    ensure!(
        path.extension().is_some_and(|s| s == "wav"),
        "render.extension"
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("{}.tmp", crate::generate_ulid()));
    let result = write_wav_stereo(&temp, DEFAULT_SAMPLE_RATE, &left, &right)
        .and_then(|_| std::fs::rename(&temp, &path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result?;
    Ok(DaemonResponse::RenderCompleted {
        out_path: path.to_string_lossy().into_owned(),
        frames: left.len() as u64,
        sample_rate: DEFAULT_SAMPLE_RATE,
    })
}

/// A `Render` job: the request the client would have run in-process, on the same sources,
/// with the same preparation as `mz render` / `mz stems` / `mz check --audio`. The captured
/// audio goes into the job's capture directory.
fn render_job(root: &Path, job: &RenderJob) -> Result<DaemonResponse> {
    let root = root.canonicalize()?;
    crate::attach::enter_job_context(&job.context)?;
    let (_, ws) = crate::CollaborationStore::open(&root)?.compile_snapshot(Path::new(&job.path))?;
    let digest = crate::attach::source_digest(&ws);
    if digest != job.source_digest {
        return Ok(DaemonResponse::Error {
            code: ErrorCode::SourcesChanged.as_str().into(),
            message: format!(
                "worker read source digest `{digest}`, but client compiled `{}`",
                job.source_digest
            ),
        });
    }
    let mut topology = ensure_renderable_topology(&ws);
    if let Some(tail) = job.tail_s {
        topology.spine.tail_s = Some(tail);
    }
    let options = PrepareOptions {
        sample_rate: job.sample_rate,
        offline: true,
        vocals: crate::attach::vocal_policy(job),
        audition: false,
        ..Default::default()
    };
    let mut prepared = match PreparedRender::prepare(&ws, topology, &options) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(render_failure(&ws, &error, Vec::new())),
    };
    let mut warnings: Vec<JobWarning> = prepared
        .warnings
        .iter()
        .map(crate::attach::job_warning)
        .collect();
    let progress = ProgressRegion::open(Path::new(&job.capture_dir), job.sample_rate);
    let rendered = prepared.render_monitored(&crate::attach::render_request(job), &|p| {
        progress.publish(p);
        true
    });
    progress.finish();
    let output = match rendered {
        Ok(output) => output,
        Err(error) => return Ok(render_failure(&ws, &error, warnings)),
    };
    drop(prepared);
    warnings.extend(output.warnings.iter().map(crate::attach::job_warning));
    let captures = crate::attach::write_captures(Path::new(&job.capture_dir), &output, warnings)?;
    Ok(DaemonResponse::Rendered(captures))
}

/// The render job's progress region in its capture directory
/// ([`crate::attach::RENDER_PROGRESS_FILE`]). Progress is advisory: a region that cannot be
/// created leaves the render running without it.
struct ProgressRegion(
    Option<std::sync::Mutex<(crate::TelemetryShmWriter, std::time::Instant)>>,
    u32,
);
impl ProgressRegion {
    /// How often the region is written at most.
    const EVERY: std::time::Duration = std::time::Duration::from_millis(10);
    fn open(capture_dir: &Path, sample_rate: u32) -> Self {
        let path = capture_dir.join(crate::attach::RENDER_PROGRESS_FILE);
        let region = match crate::TelemetryShmWriter::try_acquire(&path) {
            Ok(Some(writer)) => Some(std::sync::Mutex::new((
                writer,
                std::time::Instant::now() - Self::EVERY,
            ))),
            Ok(None) | Err(_) => None,
        };
        Self(region, sample_rate)
    }
    fn publish(&self, progress: muz_render::RenderProgress) {
        let Some(region) = &self.0 else {
            return;
        };
        let mut region = region
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if region.1.elapsed() < Self::EVERY {
            return;
        }
        region.1 = std::time::Instant::now();
        region.0.publish(&muz_proto::ShmTelemetrySnapshot {
            playing: 1,
            sample_rate: self.1,
            current_frame: progress.frame,
            current_tick: progress.last_frame as i64,
            ..Default::default()
        });
    }
    /// The render ended: the last frame stops claiming to render.
    fn finish(self) {
        if let Some(region) = self.0 {
            let (mut writer, _) = region
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            writer.publish_idle();
        }
    }
}

/// The answer to a render job the pipeline refused. A refused patch program carries the
/// diagnostic at the expression it came from, as `mz render` shows it in-process.
fn render_failure(
    ws: &muz_score::CompiledWorkspace,
    error: &RenderError,
    warnings: Vec<JobWarning>,
) -> DaemonResponse {
    let mut diagnostics = Vec::new();
    if let RenderError::Device(muz_kernels::KernelError::InvalidPatch { type_id, error, .. }) =
        error
        && let Some(compiled) = type_id
            .strip_prefix("patch.")
            .and_then(|id| ws.patches.get(id))
    {
        diagnostics.push(compiled.engine_rejection(error.op(), &format!("{error:?}")));
    }
    DaemonResponse::RenderFailed(RenderFailure {
        code: error.code().to_owned(),
        message: error.to_string(),
        warnings,
        failed_check: error.as_failed_check(None),
        diagnostics,
    })
}

/// An `InspectPlugin` job: resolves and loads the plugin as `mz devices inspect` does.
fn inspect_plugin_job(reference: &str, context: &JobContext) -> Result<DaemonResponse> {
    crate::attach::enter_job_context(context)?;
    let failed = |code: ErrorCode, error: muz_plugins::PluginError| DaemonResponse::Error {
        code: code.as_str().into(),
        message: error.to_string(),
    };
    let resolved = match muz_plugins::resolve_plugin(reference) {
        Ok(resolved) => resolved,
        Err(error) => return Ok(failed(ErrorCode::PluginResolve, error)),
    };
    let params = match muz_plugins::inspect_plugin_params(reference) {
        Ok(params) => params,
        Err(error) => return Ok(failed(ErrorCode::PluginInspect, error)),
    };
    Ok(DaemonResponse::PluginInspected(PluginInspection {
        path: resolved.path.display().to_string(),
        format: format!("{:?}", resolved.format),
        plugin_id: resolved.plugin_id,
        params: params
            .into_iter()
            .map(|p| PluginParamInfo {
                id: p.id,
                name: p.name,
                module: p.module,
                min: p.min,
                max: p.max,
                default: p.default,
                is_stepped: p.is_stepped,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headless_jobs_compile_gate_scan_and_render() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("piece.mz");
        std::fs::write(
            &file,
            "piece test\nmeter 4/4\ntempo 120bpm\nform section_a:1\npart voice in section_a : Poly { score { | c4:w | } }\ncheck master: true_peak(< -1dBTP)\n",
        )?;
        let path = file.to_string_lossy().into_owned();
        let section = Some("section_a#1".to_owned());
        let store = Checkpoints::Dir(dir.path().join("checkpoints"));
        assert!(matches!(
            execute(
                dir.path(),
                DaemonRequest::CheckTarget { path: path.clone() }
            )?,
            DaemonResponse::GateReport { .. }
        ));
        assert!(
            matches!(execute_with(dir.path(),DaemonRequest::RunGates{path:path.clone(),section:section.clone()},&store)?,DaemonResponse::GateReport{metrics,..} if !metrics.is_empty())
        );
        let wav = dir.path().join("out.wav");
        let response = execute_with(
            dir.path(),
            DaemonRequest::RenderTarget {
                path,
                section,
                out_path: Some(wav.to_string_lossy().into_owned()),
                preview: false,
                fresh: true,
            },
            &store,
        )?;
        // The section ends the form, so it takes the piece's tail (until
        // silent, at most 4.5 s) after its 96 000 frames.
        assert!(
            matches!(
                response,
                DaemonResponse::RenderCompleted {
                    frames: 96_001..=312_000,
                    sample_rate: 48000,
                    ..
                }
            ),
            "{response:?}"
        );
        let bytes = std::fs::read(wav)?;
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(
            execute(
                dir.path(),
                DaemonRequest::ScanPlugins {
                    search_dirs: vec![dir.path().to_string_lossy().into_owned()]
                }
            )?,
            DaemonResponse::PluginScanCompleted {
                discovered_count: 0
            }
        );
        Ok(())
    }

    #[test]
    fn check_target_resolves_track_named_prosody_and_rejects_unknown_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("vocal_check.mz");
        std::fs::write(
            &file,
            r#"piece vocal_check
meter 4/4
tempo 120bpm
form verse:1

part lead_vox in verse#1 : Vocal(voice = "alto", mode = Melody) {
  score { | e4:e f4:e r:q r:h | }
  lyrics "a-bout"
}

track vocal = lead_vox -> vocal.synth() -> master

check vocal: prosody(max_phrase = 5.0s)
"#,
        )?;
        let source = std::fs::read_to_string(&file)?;
        let path = file.to_string_lossy().into_owned();
        let DaemonResponse::GateReport { metrics, .. } =
            execute(dir.path(), DaemonRequest::CheckTarget { path })?
        else {
            anyhow::bail!("expected GateReport");
        };
        let stress = metrics
            .iter()
            .find(|m| m.gate_id == "prosody.stress_meter" && m.target == "vocal")
            .expect("expected prosody.stress_meter for track `vocal`");
        assert_eq!(stress.severity, muz_types::GateSeverity::Warn);
        assert_eq!(stress.value, 1.0);

        // A check on a target that does not exist no longer compiles.
        let typo = dir.path().join("typo_check.mz");
        std::fs::write(
            &typo,
            format!("{source}check missing_trk: prosody(max_phrase = 5.0s)\n"),
        )?;
        let path = typo.to_string_lossy().into_owned();
        assert!(execute(dir.path(), DaemonRequest::CheckTarget { path }).is_err());
        Ok(())
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod S_checks_daemon_tests {
    use super::*;

    /// Acoustic rules on a bus are measured on that bus's output.
    #[test]
    fn run_gates_measures_acoustic_rules_on_buses() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("bus_check.mz");
        std::fs::write(
            &file,
            r#"piece bus_check
tempo 120bpm
meter 4/4
form main:1

bus sub_bus = [fx.gain(gain_db = -1.0dB)] -> master

part p = score { | C4:q E4:q G4:q C5:q | }
track lead = p -> synth.studio() -> sub_bus

check sub_bus: true_peak(< -100dBTP), true_peak(> -100dBTP)
"#,
        )?;
        let path = file.to_string_lossy().into_owned();
        let DaemonResponse::GateReport { metrics, .. } = execute(
            dir.path(),
            DaemonRequest::RunGates {
                path,
                section: None,
            },
        )?
        else {
            panic!("expected a gate report");
        };
        let peaks: Vec<_> = metrics
            .iter()
            .filter(|m| m.gate_id == "true_peak" && m.target == "sub_bus")
            .collect();
        assert_eq!(peaks.len(), 2, "{metrics:#?}");
        assert!(peaks[0].value.is_finite() && peaks[0].value > -100.0);
        assert_eq!(peaks[0].severity, muz_types::GateSeverity::Fail);
        assert_eq!(peaks[1].severity, muz_types::GateSeverity::Pass);
        assert!(!metrics.iter().any(|m| m.gate_id == "target.unresolved"));
        Ok(())
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_render_worker_tests.rs"]
mod W_render_worker_tests;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_perform_worker_tests.rs"]
mod X_perform_worker_tests;
