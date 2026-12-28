//! Test-only bounded master renders. Run inside the checker's disposable score sandbox.

use muz_render::{
    AudioFileKind, Checkpoints, Exactness, PrepareOptions, PreparedRender, RenderError,
    RenderRequest, RenderScope, SampleFormat, SectionMode, StemCaching, VocalFallback, VocalPolicy,
    ensure_renderable_topology, song_end_frame, write_audio_file,
};
use muz_types::{DeviceCategory, DeviceInstanceSpec, GestureKind, SessionTopology, VoiceMode};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

const RATE: u32 = 48_000;
const BLOCK: usize = 256;
const PREFIX_LIMIT: u64 = 10 * RATE as u64;
const ERROR: u8 = 1;
const REJECTED: u8 = 3;
const EXTERNAL: u8 = 5;
const UNAVAILABLE: u8 = 6;
const EMPTY: u8 = 7;
const NO_RELEASE: u8 = 8;
const NO_ATTACK: u8 = 9;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Onset,
    Busy,
    Release,
}

struct Request {
    score: PathBuf,
    output: PathBuf,
    end: u64,
    focus: Option<Focus>,
    builtin_vocals: bool,
    exact: bool,
}

fn arguments() -> Option<Request> {
    let mut args = std::env::args_os().skip(1);
    if args.next()? != "render" {
        return None;
    }
    let (mut score, mut output, mut end, mut rate, mut block) = (None, None, None, None, None);
    let mut focus = None;
    let mut builtin_vocals = false;
    let mut exact = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--onset") if focus.is_none() => focus = Some(Focus::Onset),
            Some("--busy") if focus.is_none() => focus = Some(Focus::Busy),
            Some("--release") if focus.is_none() => focus = Some(Focus::Release),
            Some("--builtin-vocals") if !builtin_vocals => builtin_vocals = true,
            Some("--exact") if !exact => exact = true,
            Some("-o") if output.is_none() => output = Some(PathBuf::from(args.next()?)),
            Some("--frames") if end.is_none() => {
                end = Some(args.next()?.to_str()?.strip_prefix("0:")?.parse::<u64>().ok()?);
            }
            Some("--sample-rate") if rate.is_none() => rate = Some(args.next()?.to_str()?.parse::<u32>().ok()?),
            Some("--block-size") if block.is_none() => block = Some(args.next()?.to_str()?.parse::<usize>().ok()?),
            Some(flag) if flag.starts_with('-') => return None,
            _ if score.is_none() => score = Some(PathBuf::from(arg)),
            _ => return None,
        }
    }
    let end = end?;
    if rate? != RATE || block? != BLOCK || !(1..PREFIX_LIMIT).contains(&end) {
        return None;
    }
    Some(Request { score: score?, output: output?, end, focus, builtin_vocals, exact })
}

// Preserve the same output window in a bounded preview and its exact replay.
fn window(args: &Request, attack: Option<u64>, song_end: u64) -> Result<(u64, u64), u8> {
    if args.focus == Some(Focus::Onset) {
        let at = attack.filter(|&at| at < song_end).ok_or(EMPTY)?;
        let end = at.saturating_add(args.end).min(song_end);
        if end < PREFIX_LIMIT {
            return Ok((0, end));
        }
        if at >= u64::from(RATE) {
            return Ok((at, end));
        }
    }
    Ok((0, args.end.min(song_end)))
}

// Inspect the compiled graph, not source spellings. Imports, kit expansion, inline
// inserts and buses have resolved by now; rack branches still own their devices.
fn external(device: &DeviceInstanceSpec, builtin_vocals: bool) -> bool {
    device.is_external_plugin()
        || (!builtin_vocals && (device.spec.category == DeviceCategory::VocalSynth
            || device.spec.type_id == "vocal.synth"
            || matches!(device.voice_mode, VoiceMode::Vocal { .. })))
        || device.extra.as_ref().and_then(|e| e.rack.as_ref()).is_some_and(|rack| {
            rack.branches.iter().any(|branch| branch.devices.iter().any(|d| external(d, builtin_vocals)))
        })
}

fn family(workspace: &muz_score::CompiledWorkspace, topology: &SessionTopology) -> Result<&'static str, u8> {
    let mut instruments = BTreeSet::new();
    for track in &topology.tracks {
        if let (Some(part), Some(node)) = (&track.part_id, track.instrument_node)
            && workspace.parts.get(part).is_some()
        {
            instruments.insert(node);
        }
    }
    if instruments.is_empty() {
        return Err(EMPTY);
    }
    if workspace.topology.tracks.is_empty() {
        return Ok("default");
    }
    let mut family = None;
    for device in &topology.devices {
        if !instruments.remove(&device.node_id) {
            continue;
        }
        let kind = match device.spec.type_id.as_str() {
            "synth.woodwind" => "wind",
            "synth.string_instrument" | "synth.waveguide" => "string",
            "synth.studio" => "studio",
            "vocal.synth" => "voice",
            "synth.kit" | "synth.drums" => "drums",
            id if id.starts_with("sampler.") => "sampler",
            id if id.starts_with("patch.") => "patch",
            _ => return Err(ERROR),
        };
        family = Some(if family.is_none_or(|previous| previous == kind) { kind } else { "mixed" });
    }
    family.ok_or(ERROR)
}

// Read actual NoteOns, not RMS, written ticks, glides or controls. A late first
// attack can explain a silent prefix, so do not stop at the requested end.
fn first_attack(render: &PreparedRender) -> Option<u64> {
    let last = render.schedule.last_event_frame()?;
    let mut events = Vec::new();
    let mut start = 0;
    let mut width = RATE;
    loop {
        let mut first = None;
        for node in render.topology.tracks.iter().filter_map(|track| track.instrument_node) {
            events.clear();
            render.schedule.events_for_block(node, start, width, &mut events);
            if let Some(event) = events.iter().find(|e| matches!(e.kind, GestureKind::NoteOn { .. })) {
                let at = start + u64::from(event.sample_offset);
                first = Some(first.map_or(at, |other: u64| other.min(at)));
                if at == start {
                    return first;
                }
            }
        }
        if first.is_some() || last - start < u64::from(width) {
            return first;
        }
        start += u64::from(width);
        width = width.saturating_mul(2);
    }
}

// Maximize the number of performed attacks in a half-open span. The
// reference alone chooses it, without inspecting either engine's audio.
// A tie favors the middle of the piece over another intro or outro.
fn busy_attack(render: &PreparedRender, song_end: u64, frames: u64) -> Option<(u64, u64)> {
    let stop = render.schedule.last_event_frame()?.saturating_add(1).min(song_end);
    let mut attacks = Vec::new();
    let mut events = Vec::new();
    let mut start = 0;
    while start < stop {
        let width = (stop - start).min(u64::from(u32::MAX)) as u32;
        for node in render.topology.tracks.iter().filter_map(|t| t.instrument_node) {
            events.clear();
            render.schedule.events_for_block(node, start, width, &mut events);
            attacks.extend(events.iter().filter_map(|e| {
                matches!(e.kind, GestureKind::NoteOn { .. }).then_some(start + u64::from(e.sample_offset))
            }));
        }
        start += u64::from(width);
    }
    attacks.sort_unstable();
    let first = *attacks.first()?;
    let middle = song_end.saturating_sub(frames) / 2;
    let (mut best, mut count, mut end) = (first, 0, 0);
    for (i, &at) in attacks.iter().enumerate() {
        while end < attacks.len() && attacks[end] - at < frames {
            end += 1;
        }
        if end - i > count || (end - i == count && at.abs_diff(middle) < best.abs_diff(middle)) {
            best = at;
            count = end - i;
        }
    }
    Some((first, best))
}

// Work backwards from the form boundary, not the last control change.
// Use half-open blocks even when a release lands exactly on the boundary.
fn last_release(render: &PreparedRender, song_end: u64) -> Option<u64> {
    let mut end = render.schedule.last_event_frame()?.min(song_end).saturating_add(1);
    let mut events = Vec::new();
    let mut width = RATE;
    loop {
        let start = end.saturating_sub(u64::from(width));
        let mut last = None;
        for node in render.topology.tracks.iter().filter_map(|t| t.instrument_node) {
            events.clear();
            render.schedule.events_for_block(node, start, (end - start) as u32, &mut events);
            if let Some(event) = events.iter().rev().find(|e| matches!(e.kind, GestureKind::NoteOff { .. })) {
                let frame = start + u64::from(event.sample_offset);
                last = Some(last.map_or(frame, |previous: u64| previous.max(frame)));
            }
        }
        if last.is_some() || start == 0 {
            return last;
        }
        end = start;
        width = width.saturating_mul(2);
    }
}

fn render_failure(error: RenderError) -> u8 {
    if error.is_missing_external_asset() { UNAVAILABLE } else { ERROR }
}

fn run() -> Result<(), u8> {
    let args = arguments().ok_or(ERROR)?;
    let workspace = muz_score::compile_target(&args.score).map_err(|_| REJECTED)?;
    let topology = ensure_renderable_topology(&workspace);
    if topology.devices.iter().any(|d| external(d, args.builtin_vocals)) {
        return Err(EXTERNAL);
    }
    let family = family(&workspace, &topology)?;
    let song_end = song_end_frame(&topology, RATE);
    if song_end == 0 {
        return Err(EMPTY);
    }
    let options = PrepareOptions {
        sample_rate: RATE,
        offline: true,
        audition: false,
        // Fail closed at the renderer's dispatch boundary, before plugin lookup.
        plugin_loader: Some(|_| std::process::exit(i32::from(EXTERNAL))),
        vocals: VocalPolicy { fresh: true, fallback: VocalFallback::ForceBuiltin, preview: false },
        ..PrepareOptions::default()
    };
    let mut render = PreparedRender::prepare(&workspace, topology, &options).map_err(render_failure)?;
    if render.executor.block_frames() != BLOCK {
        return Err(ERROR);
    }
    let (attack, anchor) = match args.focus {
        Some(Focus::Busy) => {
            let (first, at) = busy_attack(&render, song_end, args.end).ok_or(NO_ATTACK)?;
            (Some(first), Some(at))
        }
        Some(Focus::Release) => (first_attack(&render), Some(last_release(&render, song_end).ok_or(NO_RELEASE)?)),
        _ => (first_attack(&render), None),
    };
    let (start, end) = if let Some(at) = anchor {
        let after = if args.focus == Some(Focus::Busy) { args.end } else { (args.end * 3 / 8).max(1) };
        let end = at.saturating_add(after).min(song_end);
        (end.saturating_sub(args.end), end)
    } else {
        window(&args, attack, song_end)?
    };
    let preview = start != 0 && !args.exact;
    let mode = if preview { SectionMode::Preview } else { SectionMode::Exact };
    let request = RenderRequest {
        scope: RenderScope::Span { frames: start..end, mode },
        checkpoints: Checkpoints::Off,
        stem_cache: StemCaching::Off,
        ..RenderRequest::full()
    };
    let output = render.render(&request).map_err(render_failure)?;
    let origin = match (mode, output.exactness) {
        (SectionMode::Exact, Exactness::Exact { from_checkpoint: None }) => 0,
        (SectionMode::Preview, Exactness::Preview { from_frame }) => {
            // The executor floors its one-second pre-roll to the block grid.
            let pre_roll = start.saturating_sub(u64::from(RATE));
            if from_frame != pre_roll - pre_roll % BLOCK as u64 {
                return Err(ERROR);
            }
            from_frame
        }
        _ => return Err(ERROR),
    };
    let frames = end - start;
    let (left, right) = output.master;
    if output.start_frame != start || output.end_frame != end || output.tail_frames != 0
        || left.len() as u64 != frames || right.len() as u64 != frames
        || !left.iter().chain(&right).all(|sample| sample.is_finite())
    {
        return Err(ERROR);
    }
    write_audio_file(&args.output, AudioFileKind::Wav(SampleFormat::Float32), RATE, &left, &right)
        .map_err(|_| ERROR)?;
    let mut report = serde_json::json!({"frames": frames, "first_attack": attack, "family": family});
    if let Some(at) = anchor {
        let key = if args.focus == Some(Focus::Busy) { "busy_attack" } else { "last_release" };
        report[key] = at.into();
        report["song_end"] = song_end.into();
    }
    if args.focus.is_some() {
        report["start"] = start.into();
        report["origin"] = origin.into();
        report["preview"] = preview.into();
    }
    println!("{report}");
    Ok(())
}

fn main() -> ExitCode {
    // Never forward a diagnostic or a panic containing source text or paths.
    std::panic::set_hook(Box::new(|_| {}));
    match std::panic::catch_unwind(run) {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(code)) => ExitCode::from(code),
        Err(_) => ExitCode::FAILURE,
    }
}
