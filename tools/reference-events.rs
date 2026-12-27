//! Detached pre-host event oracle. Build with tools/build-reference-events.

use muz_perform::{GestureSchedule, PerformancePlan, planned_events};
use muz_types::{DiagnosticSeverity, GestureEvent, NodeId, devices::param};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

mod render {
    use muz_score::CompiledWorkspace;
    use muz_types::{
        AudioEdge, BusBinding, DeviceInstanceSpec, NodeId, SessionTopology, TrackBinding,
        VoiceMode, builtin_device_spec,
    };
    include!("render_inputs.rs");
}

struct Window {
    sample_rate: u32,
    block_size: u32,
    start_frame: u64,
    end_frame: u64,
}

fn arguments() -> Option<(PathBuf, Window)> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != "eval" {
        return None;
    }
    let (mut path, mut rate, mut block, mut frames) = (None, None, None, None);
    let (mut json, mut events) = (false, false);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") if !json => json = true,
            Some("--events") if !events => events = true,
            Some("--sample-rate") if rate.is_none() => rate = Some(args.next()?.to_str()?.parse().ok()?),
            Some("--block-size") if block.is_none() => block = Some(args.next()?.to_str()?.parse().ok()?),
            Some("--frames") if frames.is_none() => {
                let span = args.next()?;
                let (start, end) = span.to_str()?.split_once(':')?;
                let (start, end) = (start.parse::<u64>().ok()?, end.parse::<u64>().ok()?);
                if start >= end {
                    return None;
                }
                frames = Some((start, end));
            }
            Some(flag) if flag.starts_with('-') => return None,
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            _ => return None,
        }
    }
    let (start_frame, end_frame) = frames.unwrap_or((0, 0));
    let window = Window {
        sample_rate: rate.unwrap_or(48_000),
        block_size: block.unwrap_or(256),
        start_frame,
        end_frame,
    };
    (json && events && window.sample_rate > 0 && window.block_size > 0).then_some((path?, window))
}

struct Streams<'a> {
    schedule: GestureSchedule,
    nodes: BTreeMap<&'a str, NodeId>,
    unsupported: Vec<&'static str>,
}

fn schedule<'a>(plan: &'a PerformancePlan<'_>, rate: u32) -> Result<Streams<'a>, ()> {
    if planned_events(plan).iter().any(|e| e.diagnostic.severity == DiagnosticSeverity::Error) {
        return Err(());
    }
    let topology = plan.topology();
    // Match prepare_planned: only rendered track bindings, not a second generic
    // projection of every part. An isolated module may refer to a sibling part.
    let mut performed = BTreeMap::new();
    for track in &topology.tracks {
        if let (Some(_), Some(node)) = (&track.part_id, track.instrument_node)
            && let Some(realization) = plan.track(&track.track_id)
        {
            performed.insert(node, realization.performed().map_err(|_| ())?);
        }
    }
    // Keep external parameters in their raw compiled form. No host is loaded
    // to translate UNRESOLVED_EXTERNAL_PARAM into a plugin-specific index.
    let mut schedule = GestureSchedule::new(&topology.automations, &topology.spine, rate);
    let mut targets: BTreeSet<_> = topology.automations.iter().map(|a| a.target_node).collect();
    targets.extend(performed.keys().copied());
    let mut nodes = BTreeMap::new();
    let mut unsupported = Vec::new();
    for device in &topology.devices {
        let node = device.node_id;
        if !targets.remove(&node) {
            continue;
        }
        if nodes.insert(device.path.as_str(), node).is_some() {
            unsupported.push("duplicate_device_path");
        }
        if let Some(part) = performed.get(&node) {
            let plugin = device.is_external_plugin();
            let lanes = match device.spec.type_id.as_str() {
                _ if plugin => render::PLUGIN_LANES,
                param::sampler_zones::TYPE_ID => render::ZONES_LANES,
                param::synth_woodwind::TYPE_ID => render::WOODWIND_LANES,
                _ => &[],
            };
            schedule.add_part_with_ramps(node, part, lanes);
            if plugin && !device.extra.as_ref().is_some_and(|e| e.plugin_legato_notes) {
                schedule.resume_glides(node);
            }
        }
    }
    if !targets.is_empty() {
        unsupported.push("missing_device_path");
    }
    Ok(Streams { schedule, nodes, unsupported })
}

// Stream the actual block buffers, avoiding a second full copy of a long score.
fn report(out: &mut impl Write, window: &Window, streams: Streams<'_>) -> io::Result<()> {
    let Streams { schedule, nodes, unsupported } = streams;
    write!(
        out,
        r#"{{"sample_rate":{},"block_size":{},"start_frame":{},"end_frame":{},"unsupported":"#,
        window.sample_rate, window.block_size, window.start_frame, window.end_frame
    )?;
    serde_json::to_writer(&mut *out, &unsupported)?;
    out.write_all(b",\"nodes\":{")?;
    let mut first_node = true;
    let mut block = Vec::<GestureEvent>::new();
    let last = schedule.last_event_frame();
    for (path, node) in nodes {
        let mut start = window.start_frame;
        let mut first_event = true;
        if start != 0 {
            schedule.append_initial_state(node, start, &mut block);
        }
        loop {
            let mut frames = u64::from(window.block_size);
            if window.end_frame != 0 {
                frames = frames.min(window.end_frame - start);
            }
            if last.is_some_and(|frame| start <= frame) {
                schedule.events_for_block(node, start, frames as u32, &mut block);
            }
            for event in &block {
                if first_event {
                    if !first_node {
                        out.write_all(b",")?;
                    }
                    first_node = false;
                    serde_json::to_writer(&mut *out, path)?;
                    out.write_all(b":[")?;
                    first_event = false;
                } else {
                    out.write_all(b",")?;
                }
                let frame = start + u64::from(event.sample_offset);
                serde_json::to_writer(&mut *out, &(frame, event.sample_offset, &event.kind))?;
            }
            block.clear();
            let Some(next) = start.checked_add(frames) else { break };
            if next == window.end_frame || last.is_none_or(|frame| next > frame) {
                break;
            }
            start = next;
        }
        if !first_event {
            out.write_all(b"]")?;
        }
    }
    out.write_all(b"}}\n")?;
    out.flush()
}

fn main() -> ExitCode {
    // Never forward a compiler diagnostic or panic containing source data.
    std::panic::set_hook(Box::new(|_| eprintln!("reference scheduler panicked")));
    let Some((path, window)) = arguments() else {
        eprintln!("usage: reference-events eval FILE_OR_DIR --json --events [--sample-rate HZ] [--block-size N] [--frames START:END]");
        return ExitCode::from(2);
    };
    let Ok(workspace) = muz_score::compile_target(&path) else {
        return ExitCode::from(3);
    };
    let plan = PerformancePlan::owned(&workspace, render::ensure_renderable_topology(&workspace));
    let Ok(streams) = schedule(&plan, window.sample_rate) else {
        return ExitCode::from(3);
    };
    if report(&mut BufWriter::new(io::stdout().lock()), &window, streams).is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
