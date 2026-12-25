//! Static `mz check` kernel instantiation pass: every device the render
//! would build is instantiated once, so a device that cannot be built is
//! found before anything renders.
//!
//! A missing external asset (an uninstalled pack, an absent sample or IR, an
//! external plugin that is not installed) is a warning, because the piece is
//! fine on a machine that has it. Every other `KernelError` is an error.
//! External plugins are only located, never loaded: loading runs third-party
//! code. Each diagnostic points at the declaration of the track or bus the
//! device belongs to (the instrument expression for instruments and kit
//! pads).

use muz_kernels::{KernelError, instantiate_kernel};
use muz_plugins::{PluginError, locate_device_plugin};
use muz_score::CompiledWorkspace;
use muz_types::DiagCode;
use muz_types::{
    ByteSpan, DeviceInstanceSpec, Diagnostic, DiagnosticSeverity, NodeId, SessionTopology,
};
use std::collections::BTreeMap;

/// A device that cannot be built.
pub(crate) const KERNEL_ERROR_CODE: DiagCode = DiagCode::E0500;
/// A device whose external asset is not on this machine.
pub(crate) const MISSING_ASSET_CODE: DiagCode = DiagCode::W0350;

/// Where a track or bus was declared.
struct RouteDecl {
    file: String,
    span: ByteSpan,
    /// The instrument expression of a track.
    instrument: Option<ByteSpan>,
    /// Each insert expression with its source text.
    inserts: Vec<(ByteSpan, String)>,
}

fn route_decls(ws: &CompiledWorkspace) -> BTreeMap<String, RouteDecl> {
    let mut decls = BTreeMap::new();
    for (path, src) in &ws.source.files {
        let file = path.to_string_lossy().into_owned();
        let text = |span: ByteSpan| {
            src.get(span.start as usize..span.end as usize)
                .unwrap_or("")
                .to_owned()
        };
        for item in muz_syntax::parse(&file, src).file.items {
            let (name, decl) = match item {
                muz_syntax::Item::Track(t) => {
                    let inline = (ws.topology.tracks.iter())
                        .find(|b| b.track_id == t.name.name)
                        .is_some_and(|b| muz_score::lens::plays_inline(&t, b));
                    let (instrument, inserts) = t.chain(inline);
                    let decl = RouteDecl {
                        file: file.clone(),
                        span: t.span,
                        instrument: Some(instrument.span),
                        inserts: inserts.iter().map(|e| (e.span, text(e.span))).collect(),
                    };
                    (t.name.name, decl)
                }
                muz_syntax::Item::Bus(b) => (
                    b.name.name,
                    RouteDecl {
                        file: file.clone(),
                        span: b.span,
                        instrument: None,
                        inserts: b.inserts.iter().map(|e| (e.span, text(e.span))).collect(),
                    },
                ),
                _ => continue,
            };
            decls.entry(name).or_insert(decl);
        }
    }
    decls
}

/// The insert position of device `node` on the track or bus `route`, and
/// how many devices that route's inserts expanded to (its fader stages,
/// `<route>.out` or the bus fader `<route>`, are not inserts).
fn insert_position(topo: &SessionTopology, route: &str, node: NodeId) -> Option<(usize, usize)> {
    let fader_out = format!("{route}.out");
    let is_insert = |n: &NodeId| {
        topo.devices
            .iter()
            .find(|d| d.node_id == *n)
            .is_some_and(|d| d.path != route && d.path != fader_out)
    };
    let nodes = topo
        .tracks
        .iter()
        .find(|t| t.track_id == route)
        .map(|t| &t.insert_nodes)
        .or_else(|| {
            topo.buses
                .iter()
                .find(|b| b.bus_id == route)
                .map(|b| &b.insert_nodes)
        })?;
    let inserts: Vec<NodeId> = nodes.iter().copied().filter(is_insert).collect();
    let index = inserts.iter().position(|&n| n == node)?;
    Some((index, inserts.len()))
}

/// Whether `text` holds `word` as a whole identifier (or quoted id).
fn names(text: &str, word: &str) -> bool {
    !word.is_empty()
        && text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|token| token == word)
}

/// The file and span device `node` at `device_path` (`track.slot`,
/// `track.pad.slot`, `bus.slot`) maps back to.
fn device_location(
    decls: &BTreeMap<String, RouteDecl>,
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    node: NodeId,
    device_path: &str,
) -> (String, ByteSpan) {
    let segments: Vec<&str> = device_path.split('.').collect();
    let Some((route, decl)) = segments
        .first()
        .and_then(|route| decls.get(*route).map(|decl| (*route, decl)))
    else {
        return (
            ws.source.target_path.to_string_lossy().into_owned(),
            ByteSpan::default(),
        );
    };
    // A kit pad's devices (`track.pad.slot`) are written inside the
    // instrument expression, like the instrument itself.
    if segments.len() > 2 || segments.last() == Some(&"instrument") {
        return (decl.file.clone(), decl.instrument.unwrap_or(decl.span));
    }
    // An insert: the expression at its position when each insert expression
    // made one device; otherwise the one insert expression that names the
    // device, or the only insert; otherwise the whole declaration.
    if let Some((index, count)) = insert_position(topo, route, node)
        && count == decl.inserts.len()
    {
        return (decl.file.clone(), decl.inserts[index].0);
    }
    let slot = segments.get(1).copied().unwrap_or("");
    let naming: Vec<ByteSpan> = decl
        .inserts
        .iter()
        .filter(|(_, text)| names(text, slot))
        .map(|(span, _)| *span)
        .collect();
    let span = match (naming.as_slice(), decl.inserts.as_slice()) {
        ([only], _) => *only,
        (_, [(only, _)]) => *only,
        _ => decl.span,
    };
    (decl.file.clone(), span)
}

fn kernel_diagnostic(err: &KernelError, file: String, span: ByteSpan) -> Diagnostic {
    let (code, severity, message) = if err.is_missing_external_asset() {
        (
            MISSING_ASSET_CODE,
            DiagnosticSeverity::Warning,
            format!("{err}; not present on this machine, so `mz render` will fail until it is"),
        )
    } else {
        (
            KERNEL_ERROR_CODE,
            DiagnosticSeverity::Error,
            err.to_string(),
        )
    };
    Diagnostic {
        code: code.to_owned(),
        severity,
        file,
        span,
        message,
    }
}

/// W0350 for an external plugin that is not on this machine; E0500 for one
/// that cannot be resolved for another reason (no reference, a broken alias
/// file).
fn plugin_diagnostic(
    dev: &DeviceInstanceSpec,
    err: &PluginError,
    file: String,
    span: ByteSpan,
) -> Diagnostic {
    let reference = dev
        .plugin_bundle_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| dev.asset_path.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&dev.spec.type_id);
    let (code, severity, message) = if err.is_not_on_this_machine() {
        (
            MISSING_ASSET_CODE,
            DiagnosticSeverity::Warning,
            format!(
                "external plugin `{reference}` on `{}` is not installed on this machine ({err}); `mz render` will fail until it is installed",
                dev.path
            ),
        )
    } else {
        (
            KERNEL_ERROR_CODE,
            DiagnosticSeverity::Error,
            format!(
                "external plugin `{reference}` on `{}` cannot be resolved ({err})",
                dev.path
            ),
        )
    };
    Diagnostic {
        code: code.to_owned(),
        severity,
        file,
        span,
        message,
    }
}

/// E0249 at the patch expression whose instruction the engine refused, when `err` is a
/// refused `patch` program. Every instance of a patch has its declaration's
/// instruction layout, so the declaration's compiled program locates it.
pub(crate) fn patch_rejection(ws: &CompiledWorkspace, err: &KernelError) -> Option<Diagnostic> {
    let KernelError::InvalidPatch { type_id, error, .. } = err else {
        return None;
    };
    let compiled = ws.patches.get(type_id.strip_prefix("patch.")?)?;
    Some(compiled.engine_rejection(error.op(), &format!("{error:?}")))
}

/// Instantiates every built-in device of `topo` at `sample_rate`, locates
/// every external plugin, and reports each device that cannot be built.
pub(crate) fn kernel_diagnostics(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    sample_rate: u32,
) -> Vec<Diagnostic> {
    let mut decls = None;
    let mut out = Vec::new();
    for dev in &topo.devices {
        let resolved = muz_score::resolve_device_paths(dev, &ws.source.root_dir);
        if resolved.is_external_plugin() {
            if let Err(err) = locate_device_plugin(&resolved) {
                let decls = decls.get_or_insert_with(|| route_decls(ws));
                let (file, span) = device_location(decls, ws, topo, dev.node_id, &dev.path);
                out.push(plugin_diagnostic(&resolved, &err, file, span));
            }
            continue;
        }
        if let Err(err) = instantiate_kernel(&resolved, sample_rate) {
            if let Some(d) = patch_rejection(ws, &err) {
                out.push(d);
                continue;
            }
            let decls = decls.get_or_insert_with(|| route_decls(ws));
            let (file, span) = device_location(decls, ws, topo, dev.node_id, err.device_path());
            out.push(kernel_diagnostic(&err, file, span));
        }
    }
    out
}

/// What each track's instrument does not do with what its part sends it
/// (W0351-W0353: expression lanes it ignores, keyswitches that select none of
/// its articulations, keys nothing answers), at the instrument expression.
pub(crate) fn coverage_diagnostics(plan: &muz_perform::PerformancePlan<'_>) -> Vec<Diagnostic> {
    let ws = plan.workspace();
    let topo = plan.topology();
    let issues = muz_render::planned_coverage(plan);
    if issues.is_empty() {
        return Vec::new();
    }
    let decls = route_decls(ws);
    issues
        .iter()
        .map(|issue| {
            let (file, span) = device_location(&decls, ws, topo, issue.node, &issue.device);
            Diagnostic {
                code: issue.code().to_owned(),
                severity: DiagnosticSeverity::Warning,
                file,
                span,
                message: issue.to_string(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::PatchOp;

    const SRC: &str = "piece probe\nform a:1\n\
                       patch echo(fb: Float = 0.4) : Fx {\n  \
                       node d = delay.read(120ms, max_s = 0.5s)\n  \
                       delay.write(d, audio.in_l, fb, 0.1)\n  \
                       out stereo(audio.in_l + d)\n}\n\
                       part p { score { | c4:w | } }\n\
                       track t = p -> synth.studio() -> [echo()] -> master\n";

    /// A program the engine refuses is reported at the patch expression its
    /// instruction came from (E0249), not as a bare device error.
    #[test]
    fn a_refused_patch_program_points_at_its_expression() {
        let ws = muz_score::compile_source_str("probe.mz", SRC).unwrap();
        let mut topo = muz_render::ensure_renderable_topology(&ws);
        let dev = topo
            .devices
            .iter_mut()
            .find(|d| d.spec.type_id == "patch.echo")
            .expect("the echo insert");
        let program = dev.patch.as_mut().expect("a patch program");
        for op in &mut program.ops {
            if let PatchOp::DelayRead { max_s, .. } = op {
                *max_s = 1.0e6;
            }
        }
        let diags = kernel_diagnostics(&ws, &topo, 48_000);
        assert_eq!(diags.len(), 1, "{diags:#?}");
        let d = &diags[0];
        assert_eq!(d.code, DiagCode::E0249, "{d:#?}");
        assert_eq!(
            &SRC[d.span.start as usize..d.span.end as usize],
            "delay.read(120ms, max_s = 0.5s)"
        );
    }
}
