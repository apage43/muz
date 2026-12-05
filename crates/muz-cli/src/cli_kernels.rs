//! Static `mz check` kernel instantiation pass: every device the render
//! would build is instantiated once, so a device that cannot be built is
//! found before anything renders.
//!
//! A missing external asset (an uninstalled pack, an absent sample or IR) is
//! a warning, because the piece is fine on a machine that has it. Every other
//! `KernelError` is an error. Each diagnostic points at the declaration of
//! the track or bus the device belongs to (the instrument expression for
//! instruments and kit pads).

use muz_kernels::{KernelError, instantiate_kernel};
use muz_score::CompiledWorkspace;
use muz_types::{
    ByteSpan, DeviceInstanceSpec, Diagnostic, DiagnosticSeverity, NodeId, SessionTopology,
};
use std::collections::BTreeMap;

/// A device that cannot be built.
pub(crate) const KERNEL_ERROR_CODE: &str = "E0500";
/// A device whose external asset is not on this machine.
pub(crate) const MISSING_ASSET_CODE: &str = "W0350";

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
    for (path, src) in &ws.sources {
        let file = path.to_string_lossy().into_owned();
        let text = |span: ByteSpan| {
            src.get(span.start as usize..span.end as usize)
                .unwrap_or("")
                .to_owned()
        };
        for item in muz_syntax::parse(&file, src).file.items {
            let (name, decl) = match item {
                muz_syntax::Item::Track(t) => (
                    t.name.name,
                    RouteDecl {
                        file: file.clone(),
                        span: t.span,
                        instrument: Some(t.device.span),
                        inserts: t.inserts.iter().map(|e| (e.span, text(e.span))).collect(),
                    },
                ),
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
            ws.target_path.to_string_lossy().into_owned(),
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
            format!("{err}; it is not on this machine, so `mz render` fails until it is"),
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

/// Instantiates every device of `topo` that `skip` does not exclude, at
/// `sample_rate`, and reports each one that cannot be built.
pub(crate) fn kernel_diagnostics(
    ws: &CompiledWorkspace,
    topo: &SessionTopology,
    sample_rate: u32,
    skip: impl Fn(&DeviceInstanceSpec) -> bool,
) -> Vec<Diagnostic> {
    let mut decls = None;
    let mut out = Vec::new();
    for dev in &topo.devices {
        let resolved = muz_score::resolve_device_paths(dev, &ws.root_dir);
        if skip(&resolved) {
            continue;
        }
        if let Err(err) = instantiate_kernel(&resolved, sample_rate) {
            let decls = decls.get_or_insert_with(|| route_decls(ws));
            let (file, span) = device_location(decls, ws, topo, dev.node_id, err.device_path());
            out.push(kernel_diagnostic(&err, file, span));
        }
    }
    out
}
