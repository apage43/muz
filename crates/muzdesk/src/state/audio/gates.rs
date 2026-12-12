use super::*;
use muz_gates::{AcousticCheckInput, GateUnit, StaticCheckInput, metric_unit};
use muz_render::Selection;
use muz_types::{GateBound, GateMetric, GateRule, GateScope, GateSeverity, GateStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeskGatesReport {
    pub source_generation: u64,
    pub passed: usize,
    pub failed: usize,
    pub warnings: usize,
    pub unverified: usize,
    pub metrics: Vec<DeskGateMetric>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeskGateMetric {
    pub id: String,
    pub target: String,
    pub section: Option<String>,
    pub status: GateStatus,
    pub measured: String,
    pub threshold: String,
    pub track_id: Option<String>,
    pub source_file: Option<PathBuf>,
    pub source_line: Option<usize>,
}

fn gate_value(value: f64, unit: GateUnit) -> String {
    match unit {
        GateUnit::Lufs => format!("{value:.1} LUFS"),
        GateUnit::Lu => format!("{value:.1} LU"),
        GateUnit::DbTp => format!("{value:.1} dBTP"),
        GateUnit::Db => format!("{value:.1} dB"),
        GateUnit::Seconds => format!("{value:.3} s"),
        GateUnit::Notes | GateUnit::Rules | GateUnit::Count => format!("{value:.0}"),
        GateUnit::MidiPitch | GateUnit::Scalar => format!("{value:.3}"),
    }
}

fn gate_bound(rule: &GateRule) -> Option<&GateBound> {
    match rule {
        GateRule::PitchRange { bound }
        | GateRule::Lufs { bound, .. }
        | GateRule::Lra { bound, .. }
        | GateRule::TruePeak { bound, .. }
        | GateRule::CrestFactor { bound, .. }
        | GateRule::LtasBand { bound, .. }
        | GateRule::MidSideRatio { bound, .. }
        | GateRule::SubMonoCorr { bound, .. }
        | GateRule::StemNull { bound, .. } => Some(bound),
        _ => None,
    }
}

fn gates_report(
    ws: &CompiledWorkspace,
    topology: &SessionTopology,
    mut metrics: Vec<GateMetric>,
    generation: u64,
) -> DeskGatesReport {
    metrics.sort_by_key(GateMetric::status);
    let unverified = metrics
        .iter()
        .filter(|m| m.status() == GateStatus::Unverified)
        .count();
    let passed = metrics
        .iter()
        .filter(|m| m.severity == GateSeverity::Pass)
        .count();
    let failed = metrics
        .iter()
        .filter(|m| m.severity == GateSeverity::Fail)
        .count();
    let warnings = metrics
        .iter()
        .filter(|m| m.status() == GateStatus::Warned)
        .count();
    let metrics = metrics
        .into_iter()
        .map(|metric| {
            let unit = metric_unit(&metric);
            let location = metric
                .location
                .as_ref()
                .and_then(|at| source_line(ws, &at.file, at.span.start));
            let track_id = topology
                .tracks
                .iter()
                .find(|track| track.track_id == metric.target)
                .or_else(|| {
                    let mut tracks = topology
                        .tracks
                        .iter()
                        .filter(|track| track.part_id.as_deref() == Some(metric.target.as_str()));
                    let track = tracks.next()?;
                    tracks.next().is_none().then_some(track)
                })
                .map(|track| track.track_id.clone());
            let bound = metric.location.as_ref().and_then(|location| {
                topology
                    .gates
                    .iter()
                    .filter(|gate| gate.target == metric.target)
                    .find_map(|gate| {
                        gate.rule_locations
                            .iter()
                            .position(|at| at == location)
                            .and_then(|index| gate.rules.get(index))
                            .and_then(gate_bound)
                    })
            });
            let threshold = match bound {
                Some(GateBound::Window { min, max }) => {
                    format!("{} .. {}", gate_value(*min, unit), gate_value(*max, unit))
                }
                Some(GateBound::Ceiling { max, inclusive }) => {
                    format!(
                        "{} {}",
                        if *inclusive { "≤" } else { "<" },
                        gate_value(*max, unit)
                    )
                }
                Some(GateBound::Floor { min, inclusive }) => {
                    format!(
                        "{} {}",
                        if *inclusive { "≥" } else { ">" },
                        gate_value(*min, unit)
                    )
                }
                None => metric
                    .threshold
                    .map(|value| gate_value(value, unit))
                    .unwrap_or_default(),
            };
            DeskGateMetric {
                status: metric.status(),
                id: muz_gates::metric_label(&metric).into_owned(),
                target: metric.target,
                section: metric.section,
                measured: if matches!(metric.detail, Some(muz_types::GateDetail::Unevaluated(_))) {
                    "—".into()
                } else {
                    gate_value(metric.value, unit)
                },
                threshold,
                track_id,
                source_file: location
                    .as_ref()
                    .map(|(file, _)| file.clone())
                    .or_else(|| metric.location.map(|at| PathBuf::from(at.file))),
                source_line: location.map(|(_, line)| line),
            }
        })
        .collect();
    DeskGatesReport {
        source_generation: generation,
        passed,
        failed,
        warnings,
        unverified,
        metrics,
    }
}

fn measure_acoustic_gates(
    ws: &CompiledWorkspace,
    topology: &SessionTopology,
    daemon: Option<&crate::daemon_link::DaemonLink>,
    rate: u32,
    job: &BgJobEntry,
    metrics: &mut Vec<GateMetric>,
) -> Result<()> {
    let sections = std::iter::once(None).chain(
        topology
            .spine
            .sections
            .iter()
            .map(|section| Some(section.id.as_str())),
    );
    for section in sections {
        ensure!(!job.cancel.load(Ordering::Relaxed));
        let include = |rule: &GateRule| {
            rule.scope().is_some_and(|scope| {
                scope.applies_to(section) && (section.is_none() || *scope != GateScope::Any)
            })
        };
        if !topology
            .gates
            .iter()
            .any(|gate| gate.rules.iter().any(include))
        {
            continue;
        }
        let (measurement_topology, request) = if let Some(section) = section {
            let mut filtered = topology.clone();
            for gate in &mut filtered.gates {
                let mut index = 0;
                gate.rule_locations.retain(|_| {
                    let keep = include(&gate.rules[index]);
                    index += 1;
                    keep
                });
                gate.rules.retain(include);
            }
            (
                filtered,
                RenderRequest::section(section, SectionMode::Exact),
            )
        } else {
            (topology.clone(), RenderRequest::full())
        };
        let capture = muz_gates::AcousticCapture::for_render(&measurement_topology, section);
        let request = request
            .stems(Selection::Only(capture.tracks))
            .buses(Selection::Only(capture.buses));
        let rendered = render_desk_audio(
            ws,
            topology.clone(),
            OfflineMix::default(),
            RenderOrigin::Score(daemon),
            &request,
            rate,
            job,
        );
        match rendered {
            Ok(mut output) => {
                ensure!(!job.cancel.load(Ordering::Relaxed));
                output.stems.extend(output.buses);
                metrics.extend(muz_gates::evaluate_acoustic_checks(&AcousticCheckInput {
                    topology: &measurement_topology,
                    start_frame: output.start_frame,
                    section,
                    sample_rate: rate,
                    master: (&output.master.0, &output.master.1),
                    stems: &output.stems,
                    references: &BTreeMap::new(),
                }));
            }
            Err(err) => metrics.push(render_failed_check(&err, section).ok_or(err)?),
        }
    }
    Ok(())
}

fn render_failed_check(
    err: &anyhow::Error,
    section: Option<&str>,
) -> Option<muz_types::GateMetric> {
    err.downcast_ref::<muz_render::RenderError>()
        .and_then(|error| error.as_failed_check(section))
        .or_else(|| {
            err.downcast_ref::<muz_workspace::attach::DaemonRenderError>()
                .and_then(|error| error.as_failed_check(section))
        })
}

#[cfg(test)]
#[test]
fn daemon_non_finite_error_becomes_a_failed_gate_row() {
    use muz_workspace::attach::DaemonRenderError;

    let error = DaemonRenderError::Failed(Box::new(muz_proto::RenderFailure {
        code: muz_types::DiagCode::E0524,
        message: "non-finite".into(),
        warnings: Vec::new(),
        failed_check: Some(GateMetric::new(
            "render.non_finite",
            "master",
            12.0,
            GateSeverity::Fail,
        )),
        diagnostics: Vec::new(),
    }));
    let message = error.to_diagnostic().to_string();
    let error = anyhow::Error::new(error).context(message);
    let metric = render_failed_check(&error, Some("a#1")).unwrap();
    let ws = muz_score::compile_source_str("probe.mz", "piece probe\nform a:1\n").unwrap();
    let report = gates_report(&ws, &ensure_renderable_topology(&ws), vec![metric], 1);
    assert_eq!(report.failed, 1);
    assert_eq!(report.metrics[0].id, "render.non_finite");
    assert_eq!(report.metrics[0].section.as_deref(), Some("a#1"));
    assert_eq!(report.metrics[0].status, GateStatus::Failed);
}

impl DeskState {
    pub fn run_gates(&mut self) {
        let job = self.register_bg_job(BgJobKind::Gates, "Gates".into());
        let ws = self.document.workspace.clone();
        let rate = self.audio_sample_rate();
        let daemon = self.services.daemon.clone();
        self.spawn_bg_job(
            job,
            "mz-desk-gates",
            move |entry| {
                let run = || -> Result<_> {
                    let topology = ensure_renderable_topology(&ws);
                    let plan = muz_perform::PerformancePlan::new(&ws, &topology);
                    let performed = muz_gates::performed_parts(&plan)?;
                    let mut metrics = muz_gates::evaluate_static_checks(&StaticCheckInput {
                        topology: &topology,
                        parts: &ws.parts,
                        performed: &performed,
                        assertions: &ws.check_assertions,
                        root_dir: &ws.source.root_dir,
                    });
                    measure_acoustic_gates(
                        &ws,
                        &topology,
                        daemon.as_ref(),
                        rate,
                        entry,
                        &mut metrics,
                    )?;
                    Ok(gates_report(
                        &ws,
                        &topology,
                        metrics,
                        entry.stamp.source_generation,
                    ))
                };
                run().map_err(|err| err.to_string())
            },
            |job, result| BgCompletion::GatesDone { job, result },
        );
    }
}

#[test]
fn missing_input_does_not_read_as_a_measured_zero_or_a_pass() {
    let ws = muz_score::compile_source_str("probe.mz", "piece probe\nform a:1\n").unwrap();
    let mut missing = GateMetric::new("stem_null", "master", 0.0, GateSeverity::Warn);
    missing.detail = Some(muz_types::GateDetail::Unevaluated(
        muz_types::GateUnevaluated::NoReference,
    ));
    let measured = GateMetric::new("level", "master", 0.0, GateSeverity::Info);
    let report = gates_report(
        &ws,
        &ensure_renderable_topology(&ws),
        vec![measured, missing],
        1,
    );
    assert_eq!(
        (
            report.unverified,
            report.failed,
            report.passed,
            report.warnings
        ),
        (1, 0, 0, 0)
    );
    assert_eq!(report.metrics[0].status, GateStatus::Unverified);
    assert_eq!(report.metrics[0].measured, "—");
    assert_eq!(report.metrics[1].status, GateStatus::Measured);
}
