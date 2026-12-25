//! Written origins of controls. Kept beside the score, outside audio state.
use super::*;
use muz_types::{NodeId, ParamDomain, ParamIdx, ParamUnit};

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceOrigin {
    pub file: PathBuf,
    pub binding: ByteSpan,
    pub constructor: ByteSpan,
    /// Outermost first. Includes method calls and references to named devices.
    pub adapters: Vec<ByteSpan>,
    pub controls: BTreeMap<ParamIdx, ParamOrigin>,
    pub tempo: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ParamOrigin {
    pub domain: ParamDomain,
    pub argument: Option<ByteSpan>,
    pub site: ParamSite,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParamSite {
    Literal {
        span: ByteSpan,
        number: f64,
        unit: UnitSuffix,
    },
    Default {
        anchor: u32,
        comma: bool,
        record: bool,
    },
    Computed(ByteSpan),
    Ambiguous(ByteSpan),
    Converted(ByteSpan),
}

pub(super) fn written_unit(unit: UnitSuffix) -> Option<ParamUnit> {
    Some(match unit {
        UnitSuffix::None => return None,
        UnitSuffix::Hz => ParamUnit::Hz,
        UnitSuffix::KHz => ParamUnit::KHz,
        UnitSuffix::Seconds => ParamUnit::Seconds,
        UnitSuffix::Millis => ParamUnit::Millis,
        UnitSuffix::Db | UnitSuffix::DbTp | UnitSuffix::Lufs | UnitSuffix::Lu => ParamUnit::Db,
        UnitSuffix::Percent => ParamUnit::Percent,
        UnitSuffix::Bpm => ParamUnit::Bpm,
        UnitSuffix::Semitones => ParamUnit::Semitones,
        UnitSuffix::Cents => ParamUnit::Cents,
        UnitSuffix::Ticks => ParamUnit::Ticks,
        UnitSuffix::Beats => ParamUnit::Beats,
    })
}

/// Collect origins from the AST used for this compile, including fresh spans
/// after trivia edits. A synthetic or expanded chain has no direct insertion site.
pub(crate) fn collect<'a>(
    modules: impl Iterator<Item = (&'a PathBuf, &'a SourceFile)>,
    sources: &crate::SourceFiles,
    topology: &SessionTopology,
    tempo: f64,
) -> BTreeMap<NodeId, DeviceOrigin> {
    let mut origins = BTreeMap::new();
    for (path, file) in modules {
        let Some(src) = sources.get(path) else {
            continue;
        };
        for item in &file.items {
            let chain = match item {
                Item::Track(t) => {
                    let Some(b) = topology.tracks.iter().find(|b| b.track_id == t.name.name) else {
                        continue;
                    };
                    let (device, inserts) = t.chain(plays_inline(t, b));
                    pair_chain(
                        topology,
                        &t.name.name,
                        b.instrument_node.map(|n| (device, n)),
                        inserts,
                        &b.insert_nodes,
                    )
                }
                Item::Bus(t) => {
                    let Some(b) = topology.buses.iter().find(|b| b.bus_id == t.name.name) else {
                        continue;
                    };
                    pair_chain(topology, &t.name.name, None, &t.inserts, &b.insert_nodes)
                }
                _ => continue,
            };
            if let Ok(chain) = chain {
                for dev in chain {
                    origins.insert(dev.device.node_id, resolve(src, path, file, &dev, tempo));
                }
            }
        }
    }
    origins
}

pub(super) fn resolve(
    src: &str,
    path: &Path,
    file: &SourceFile,
    dev: &ChainDevice<'_>,
    tempo: f64,
) -> DeviceOrigin {
    let mut expr = dev.expr;
    let mut adapters = Vec::new();
    let mut layers = Vec::new();
    let spec = &dev.device.spec;
    // Follow transparent adapters only. An arbitrary helper call is opaque.
    loop {
        if adapters.contains(&expr.span) {
            break;
        }
        if let ExprKind::Call { callee, .. } = &expr.kind
            && let ExprKind::Field { base, field } = &callee.kind
            && matches!(field.name.as_str(), "id" | "with")
        {
            if field.name == "with"
                && let Some(site) = ArgSite::of(src, expr)
            {
                layers.push(site);
            }
            adapters.push(expr.span);
            expr = base;
            continue;
        }
        if let Some(bound) = referenced_value(file, expr) {
            adapters.push(expr.span);
            expr = bound;
            continue;
        }
        break;
    }
    let constructor = expr.span;
    let name = callee_name(expr).unwrap_or_default();
    let direct = muz_sema::resolve_builtin_type_id(&name) == Some(spec.type_id.as_str())
        || name == "fx"
        || name == spec.type_id
        || spec.type_id.strip_prefix("patch.") == Some(name.as_str());
    if direct {
        // A generic fx call can take a local record by name. Writing a third
        // argument to that call would leave the bound record unchanged.
        if name == "fx"
            && let ExprKind::Call { args, .. } = &expr.kind
            && let [_, options] = args.as_slice()
        {
            let value = referenced_value(file, &options.value).unwrap_or(&options.value);
            if let ExprKind::Record(entries) = &value.kind
                && value.span.end > 0
                && src.as_bytes().get(value.span.end as usize - 1) == Some(&b'}')
            {
                if value.span != options.value.span {
                    adapters.push(options.value.span);
                }
                layers.push(ArgSite::Record {
                    entries,
                    close: value.span.end - 1,
                });
            }
        } else if let Some(site) = ArgSite::of(src, expr) {
            layers.push(site);
        }
    }
    let layers: Vec<_> = layers
        .iter()
        .map(|layer| (layer, layer.written()))
        .collect();
    let mut controls = BTreeMap::new();
    for p in &spec.params {
        let mut origin = ParamOrigin {
            domain: p.domain,
            argument: None,
            site: ParamSite::Computed(expr.span),
        };
        for (layer, args) in &layers {
            if let ArgSite::Record { entries, .. } = layer
                && entries
                    .iter()
                    .any(|e| matches!(e, RecordEntry::Spread { .. }))
            {
                origin.site = ParamSite::Computed(constructor);
                break;
            }

            let mut hits = args.iter().filter(|a| {
                a.key
                    .is_some_and(|k| k == p.id || resolve_param_idx(spec, k) == Some(p.index))
            });
            let hit = hits.next().or_else(|| {
                args.first().filter(|a| {
                    args.len() == 1
                        && a.key.is_none()
                        && matches!(p.id.as_str(), "cutoff_hz" | "frequency_hz")
                        && !matches!(a.value.kind, ExprKind::StringLit(_))
                })
            });
            if let Some(second) = hits.next() {
                origin.site = ParamSite::Ambiguous(second.value.span);
                break;
            }
            if let Some(arg) = hit {
                let value = arg.value;
                origin.argument = Some(value.span);
                let target = referenced_value(file, value).unwrap_or(value);
                origin.site = if arg
                    .key
                    .is_some_and(|k| non_invertible_key(&spec.type_id, k))
                {
                    ParamSite::Converted(value.span)
                } else if let Some((number, unit, _)) = literal_number(target) {
                    ParamSite::Literal {
                        span: target.span,
                        number,
                        unit,
                    }
                } else {
                    ParamSite::Computed(target.span)
                };
                break;
            }
            // Prefer the innermost constructor. A .with(...) can instead
            // supply a local value for a device from an opaque helper.
            origin.site = layer.default_site();
        }
        controls.insert(p.index, origin);
    }
    DeviceOrigin {
        file: path.to_owned(),
        binding: dev.expr.span,
        constructor,
        adapters,
        controls,
        tempo,
    }
}
