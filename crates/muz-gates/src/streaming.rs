//! Analyze the retained range as PCM arrives. A restart discards every
//! filter state, partial FFT, digest and pending null comparison.
use super::*;
use acoustic::stream::{Meter, Needs};
use capture::Signal;
use std::{io, path::PathBuf};

struct Input {
    needs: Needs,
    meter: Meter,
    references: BTreeMap<String, null::Null>,
}

pub struct StreamingChecks {
    section: Option<String>,
    rate: u32,
    declarations: Vec<(GateDecl, Result<String, GateUnevaluated>, usize)>,
    inputs: BTreeMap<String, Input>,
    telemetry: bool,
    started: bool,
}

impl StreamingChecks {
    pub fn new(
        topology: &SessionTopology,
        section: Option<&str>,
        rate: u32,
        telemetry: bool,
        references: &BTreeMap<String, PathBuf>,
    ) -> io::Result<Self> {
        let mut needs = BTreeMap::<String, Needs>::new();
        if telemetry {
            needs.insert(
                "master".into(),
                Needs {
                    loudness: true,
                    peak: true,
                    spectrum: true,
                    cutoffs: vec![150.],
                },
            );
        }
        let mut declarations = Vec::new();
        let mut nulls = BTreeMap::<String, BTreeMap<String, null::Null>>::new();
        for decl in &topology.gates {
            let rules = decl.rules.iter().filter(|r| capture::in_scope(r, section));
            let count = rules.clone().count();
            if count == 0 {
                continue;
            }
            let resolved = Signal::resolve(topology, &decl.target).map(|s| match s {
                Signal::Master => "master".to_owned(),
                Signal::Track(id) | Signal::Bus(id) => id.to_owned(),
            });
            if let Ok(id) = &resolved {
                let need = needs.entry(id.clone()).or_default();
                for rule in rules {
                    match rule {
                        GateRule::Lufs { .. } | GateRule::Lra { .. } => need.loudness = true,
                        GateRule::TruePeak { .. } => need.peak = true,
                        GateRule::LtasBand { .. } => need.spectrum = true,
                        GateRule::SubMonoCorr { cutoff_hz, .. } => need.cutoffs.push(*cutoff_hz),
                        GateRule::StemNull { .. } => {
                            if let Some(path) = references.get(&decl.target)
                                && let std::collections::btree_map::Entry::Vacant(slot) = nulls
                                    .entry(id.clone())
                                    .or_default()
                                    .entry(decl.target.clone())
                            {
                                slot.insert(null::Null::open(path, rate).map_err(|e| {
                                    io::Error::new(
                                        e.kind(),
                                        format!(
                                            "failed reading stem_null reference {}: {e}",
                                            path.display()
                                        ),
                                    )
                                })?);
                            }
                        }
                        _ => {}
                    }
                }
            }
            declarations.push((decl.clone(), resolved, count));
        }
        let inputs = needs
            .into_iter()
            .map(|(name, needs)| {
                let meter = Meter::new(rate, &needs);
                let references = nulls.remove(&name).unwrap_or_default();
                (
                    name,
                    Input {
                        needs,
                        meter,
                        references,
                    },
                )
            })
            .collect();
        Ok(Self {
            rate,
            telemetry,
            inputs,
            declarations,
            section: section.map(str::to_owned),
            started: false,
        })
    }

    pub fn restart(&mut self) -> io::Result<()> {
        if self.started {
            for input in self.inputs.values_mut() {
                input.meter = Meter::new(self.rate, &input.needs);
                for reference in input.references.values_mut() {
                    reference.restart(self.rate)?;
                }
            }
        }
        self.started = false;
        Ok(())
    }

    pub fn append(&mut self, id: &str, left: &[f32], right: &[f32]) -> io::Result<()> {
        self.started = true;
        if let Some(input) = self.inputs.get_mut(id) {
            input.meter.append(left, right);
            for reference in input.references.values_mut() {
                reference.append(left, right)?;
            }
        }
        Ok(())
    }

    pub fn finish(self, start_frame: u64) -> io::Result<Vec<GateMetric>> {
        let mut metrics = Vec::new();
        let mut measured = BTreeMap::new();
        let mut nulls = BTreeMap::new();
        for (id, input) in self.inputs {
            let audio = input.meter.finish();
            for (target, reference) in input.references {
                nulls.insert(target, reference.finish()?);
            }
            measured.insert(id, audio);
        }
        let section = self.section.as_deref();
        for (decl, signal, count) in self.declarations {
            match signal.and_then(|name| {
                measured
                    .get(&name)
                    .filter(|m| m.frames > 0 || name == "master")
                    .ok_or(GateUnevaluated::NotRendered)
            }) {
                Ok(audio) => measure_acoustic_rules(
                    &decl,
                    section,
                    audio,
                    start_frame,
                    nulls.get(&decl.target),
                    &mut metrics,
                ),
                Err(reason) => metrics.push(unresolved(&decl, section, count, reason)),
            }
        }
        if self.telemetry {
            append_telemetry(&measured["master"], section, start_frame, &mut metrics);
        }
        Ok(metrics)
    }
}
