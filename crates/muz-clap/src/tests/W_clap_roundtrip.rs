//! A piece exported strictly to `DAWProject`, replayed as a host would play
//! it through `Muz2.clap` (notes and CLAP note expressions, controllers and
//! pitch wheel as MIDI 1.0), sounds as the native render does.

use super::{RawEvent, raw_event};
use crate::{plugin::translate, *};
use muz_interchange::{DawProjectOptions, export_dawproject};
use muz_kernels::instantiate_kernel;
use muz_perform::{lower_part_performed, lower_performed_to_gestures};
use muz_rt::AudioBlock;
use muz_score::{CompiledWorkspace, ScoreEvent, compile_source_str};
use muz_types::*;
use std::{collections::BTreeMap, io::Read, path::Path};

const RATE: u32 = 48_000;
const FRAMES: usize = 3 * RATE as usize;

const PIECE: &str = r#"piece roundtrip
meter 4/4
tempo 120bpm
key C major
form a:1

part line in a : Poly = score { | c4:q@cc(1, 1.0) e4:q@bend(1) g4:q@cc(11, 0.0) c5:q@bend(-2) | }.express({ volume: 0.5, pan: -0.5, tuning: 0.25, brightness: 0.25, pressure: 0.75 })
part held in a : Poly { score { | c4~>e4:h g4:h | } }

track line_trk = line -> synth.string_instrument () -> master @ 0dB
track held_trk = held -> synth.studio () -> master @ 0dB
"#;

pub(super) type Stereo = [Vec<f32>; 2];
/// Host events at absolute frames.
type HostEvents = Vec<(usize, Muz2EventKind)>;

/// One XML element: its name, attributes and the elements inside it.
#[derive(Debug)]
pub(super) struct Element {
    pub(super) name: String,
    pub(super) attrs: BTreeMap<String, String>,
    pub(super) children: Vec<Element>,
}

impl Element {
    pub(super) fn attr<T: std::str::FromStr>(&self, key: &str) -> T
    where
        T::Err: std::fmt::Debug,
    {
        self.attrs[key].parse().unwrap()
    }

    pub(super) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Every element named `name` at any depth, in document order.
    pub(super) fn find<'a>(&'a self, name: &str, out: &mut Vec<&'a Element>) {
        for child in &self.children {
            if child.name == name {
                out.push(child);
            }
            child.find(name, out);
        }
    }
}

pub(super) fn parse(text: &str) -> Element {
    let mut stack = vec![Element {
        name: String::new(),
        attrs: BTreeMap::new(),
        children: Vec::new(),
    }];
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let close = open + rest[open..].find('>').unwrap();
        let tag = &rest[open + 1..close];
        rest = &rest[close + 1..];
        if tag.starts_with('?') {
            continue;
        }
        if tag.starts_with('/') {
            let done = stack.pop().unwrap();
            stack.last_mut().unwrap().children.push(done);
            continue;
        }
        let empty = tag.ends_with('/');
        let tag = tag.trim_end_matches('/');
        let (name, mut list) = tag.split_once(' ').unwrap_or((tag, ""));
        let mut attrs = BTreeMap::new();
        while let Some((key, tail)) = list.split_once("=\"") {
            let (value, tail) = tail.split_once('"').unwrap();
            attrs.insert(key.trim().to_owned(), value.to_owned());
            list = tail;
        }
        let element = Element {
            name: name.to_owned(),
            attrs,
            children: Vec::new(),
        };
        if empty {
            stack.last_mut().unwrap().children.push(element);
        } else {
            stack.push(element);
        }
    }
    assert_eq!(stack.len(), 1, "unbalanced XML");
    stack.pop().unwrap()
}

pub(super) fn read_entry(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    let mut bytes = Vec::new();
    zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

/// Model the host independently of the exporter. A host reads the preset
/// header and passes only the remaining bytes to the CLAP state extension.
pub(super) fn plugin_chunk(archive: &Path, device: &Element) -> Vec<u8> {
    let path = &device.all("State").next().unwrap().attrs["path"];
    assert!(path.ends_with(".clap-preset"));
    let file = read_entry(archive, path);
    assert_eq!(&file[..4], b"clap");
    let n = u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize;
    assert_eq!(&file[8..8 + n], device.attrs["deviceID"].as_bytes());
    assert_eq!(&file[8 + n..12 + n], b"MZDS");
    file[8 + n..].to_vec()
}

fn compile(piece: &str) -> CompiledWorkspace {
    let mut ws = compile_source_str("roundtrip.mz", piece).unwrap();
    // `~>` glides for 35 ms unless told otherwise; an instant glide is exact.
    for part in ws.parts.values_mut() {
        for event in &mut std::sync::Arc::make_mut(part).score.events {
            let ScoreEvent::Voicing { tones, .. } = event;
            for tie in tones.iter_mut().filter_map(|t| t.tie_from.as_mut()) {
                tie.glide = Seconds(0.0);
            }
        }
    }
    ws
}

/// The native render of `part` on `track`'s instrument, in one call.
fn native(ws: &CompiledWorkspace, part: &str, track: &str) -> Stereo {
    let spine = &ws.topology.spine;
    let performed = lower_part_performed(
        &ws.parts[part].score,
        Some(&ws.parts[part].performance),
        spine,
    )
    .unwrap();
    let gestures =
        lower_performed_to_gestures(&performed, &[], None, spine, RATE, 0, FRAMES as u32);
    let path = format!("{track}.instrument");
    let device = ws.topology.devices.iter().find(|d| d.path == path).unwrap();
    let mut kernel = instantiate_kernel(device, RATE).unwrap();
    kernel.reset(RATE);
    let mut out: Stereo = [vec![0.; FRAMES], vec![0.; FRAMES]];
    let silence = vec![0.; FRAMES];
    let [left, right] = &mut out;
    let _ = kernel.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: 0,
            frames: FRAMES as u32,
        },
        &gestures,
        &mut AudioBlock {
            inputs: &[&silence, &silence],
            sidechain: &[],
            outputs: &mut [left, right],
            frames: FRAMES,
        },
    );
    out
}

/// What a host sends for the clip of `track`, at absolute frames of `rate`:
/// notes and their expressions, channel controllers and pitch bend.
pub(super) fn host_events(
    project: &Element,
    track: &str,
    rate: u32,
) -> Vec<(usize, Muz2EventKind)> {
    // Read the clock back from the archive. Consulting the input score here
    // would hide a missing or displaced tempo point.
    let mut timelines = Vec::new();
    project.find("TempoAutomation", &mut timelines);
    let [tempo] = timelines[..] else {
        panic!("one tempo map")
    };
    let points = tempo
        .all("RealPoint")
        .map(|point| {
            assert_eq!(point.attrs["interpolation"], "hold");
            (point.attr::<f64>("time"), point.attr::<f64>("value"))
        })
        .collect::<Vec<_>>();
    assert_eq!(points[0].0, 0.0);
    let frame = |beats: f64| {
        let mut seconds = 0.;
        for (i, &(start, bpm)) in points.iter().enumerate() {
            if start >= beats {
                break;
            }
            let end = points
                .get(i + 1)
                .map_or(beats, |&(next, _)| beats.min(next));
            seconds += (end - start) * 60. / bpm;
        }
        (seconds * f64::from(rate)).round() as usize
    };
    let mut tracks = Vec::new();
    project.find("Track", &mut tracks);
    let id = &tracks
        .iter()
        .find(|t| t.attrs["name"] == track)
        .unwrap()
        .attrs["id"];
    let mut lanes = Vec::new();
    project.find("Lanes", &mut lanes);
    let lane = lanes
        .into_iter()
        .find(|l| l.attrs.get("track") == Some(id))
        .unwrap();
    let mut clips = Vec::new();
    lane.find("Clip", &mut clips);
    let [clip] = clips[..] else {
        panic!("one clip")
    };
    assert_eq!(clip.attr::<f64>("time"), 0.0);

    // `(frame, order within the frame, event)`: releases, then controllers,
    // then attacks, then the expressions of the notes just attacked.
    let mut events = Vec::new();
    let mut notes = Vec::new();
    clip.find("Note", &mut notes);
    for (index, note) in notes.into_iter().enumerate() {
        let start = note.attr::<f64>("time");
        let address = NoteAddress {
            note_id: index as i32,
            port: 0,
            channel: note.attr("channel"),
            key: note.attr("key"),
        };
        let velocity = note.attr("vel");
        events.push((
            frame(start),
            2,
            Muz2EventKind::NoteOn {
                note: address,
                velocity,
            },
        ));
        let end = frame(start + note.attr::<f64>("duration"));
        events.push((
            end,
            0,
            Muz2EventKind::NoteOff {
                note: address,
                velocity: 0.,
            },
        ));
        let mut points = Vec::new();
        note.find("Points", &mut points);
        for timeline in points {
            let target = &timeline.all("Target").next().unwrap().attrs["expression"];
            let expression = match target.as_str() {
                "gain" => Muz2Expression::Volume,
                "pan" => Muz2Expression::Pan,
                "transpose" => Muz2Expression::Tuning,
                "timbre" => Muz2Expression::Brightness,
                "pressure" => Muz2Expression::Pressure,
                other => panic!("unexpected note expression {other}"),
            };
            for point in timeline.all("RealPoint") {
                assert_eq!(point.attrs["interpolation"], "hold");
                events.push((
                    frame(start + point.attr::<f64>("time")),
                    3,
                    Muz2EventKind::NoteExpression {
                        note: address,
                        expression,
                        value: point.attr("value"),
                    },
                ));
            }
        }
    }
    for timeline in clip.children.iter().flat_map(|c| c.all("Points")) {
        let target = timeline.all("Target").next().unwrap();
        for point in timeline.all("RealPoint") {
            assert_eq!(point.attrs["interpolation"], "hold");
            let value = point.attr::<f64>("value");
            let kind = match target.attrs["expression"].as_str() {
                "pitchBend" => Muz2EventKind::PitchWheel {
                    value: value / muz_interchange::MUZ2_PITCH_BEND_RANGE_SEMITONES as f64,
                },
                "channelController" => Muz2EventKind::ControlChange {
                    cc: target.attr("controller"),
                    value,
                },
                other => panic!("unexpected channel expression {other}"),
            };
            events.push((frame(point.attr("time")), 1, kind));
        }
    }
    let mut devices = Vec::new();
    project.find("ClapPlugin", &mut devices);
    let instrument = devices
        .iter()
        .find(|d| d.attrs["name"] == format!("{track}.instrument"))
        .unwrap();
    let mut params = Vec::new();
    instrument.find("RealParameter", &mut params);
    let mut automations = Vec::new();
    project.find("Points", &mut automations);
    for timeline in automations {
        let Some(id) = timeline
            .all("Target")
            .next()
            .and_then(|t| t.attrs.get("parameter"))
        else {
            continue;
        };
        let Some(param) = params.iter().find(|p| p.attrs.get("id") == Some(id)) else {
            continue;
        };
        assert_eq!(param.attrs["unit"], "normalized");
        assert_eq!(timeline.attrs["unit"], "normalized");
        let param = ParamIdx(param.attr("parameterID"));
        let state = muz_interchange::DeviceState::from_base64(
            instrument.attrs["comment"]
                .strip_prefix(muz_interchange::dawproject::STATE_COMMENT_PREFIX)
                .unwrap(),
        )
        .unwrap();
        let spec = state.host_spec(true);
        let p = spec.params.iter().find(|p| p.index == param).unwrap();
        let loaded = state.params.iter().find(|v| v.0 == param.0).unwrap().2;
        let (min, max) = muz_interchange::clap_parameter_range(p, loaded);
        for point in timeline.all("RealPoint") {
            assert_eq!(point.attrs["interpolation"], "hold");
            events.push((
                frame(point.attr("time")),
                1,
                Muz2EventKind::ParamValue {
                    param,
                    // The plugin applies parameter values at native f32 precision.
                    value: f64::from((min + (max - min) * point.attr::<f64>("value")) as f32),
                },
            ));
        }
    }
    events.sort_by_key(|e| (e.0, e.1));
    events.into_iter().map(|(at, _, kind)| (at, kind)).collect()
}

/// The events of the host block `start..start + n`, sent as CLAP events and
/// read back the way `Muz2.clap` reads them.
pub(super) fn clap_block(
    events: &[(usize, Muz2EventKind)],
    start: usize,
    n: usize,
) -> Vec<Muz2Event> {
    events
        .iter()
        .filter(|(at, _)| (start..start + n).contains(at))
        .map(|&(at, kind)| {
            let raw = raw_event((at - start) as u32, kind);
            let header = match &raw {
                RawEvent::Note(e) => &e.header,
                RawEvent::Expression(e) => &e.header,
                RawEvent::Param(e) => &e.header,
                RawEvent::Midi(e) => &e.header,
                RawEvent::Midi2(e) => &e.header,
            };
            // SAFETY: `header` heads the live event `raw`.
            unsafe { translate(header) }.expect("Muz2.clap reads the event")
        })
        .collect()
}

/// Plays `events` through `Muz2.clap`, loaded from `state`, as CLAP events in
/// awkward host blocks.
fn hosted(state: &[u8], events: &[(usize, Muz2EventKind)]) -> Stereo {
    let mut plugin = Muz2ClapInstance::new(Muz2PluginKind::Instrument, RATE).unwrap();
    plugin.load_state(state).unwrap();
    let mut out: Stereo = [vec![0.; FRAMES], vec![0.; FRAMES]];
    let mut start = 0;
    for n in [333, 1, 4096, 257, 1000].into_iter().cycle() {
        if start >= FRAMES {
            break;
        }
        let n = n.min(FRAMES - start);
        let block = clap_block(events, start, n);
        let [left, right] = &mut out;
        plugin.process(
            &block,
            None,
            None,
            [&mut left[start..start + n], &mut right[start..start + n]],
        );
        start += n;
    }
    out
}

/// Exports `ws` (strictly when `strict`), replays each `(part, track)` clip
/// through `Muz2.clap` as a host would and compares it with the native
/// render; returns the non-exact fidelity codes and the replayed events.
fn replay(
    ws: &CompiledWorkspace,
    clips: &[(&str, &str)],
    strict: bool,
) -> (Vec<(String, String)>, Vec<HostEvents>) {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("roundtrip.dawproject");
    let options = DawProjectOptions {
        strict,
        ..DawProjectOptions::default()
    };
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(ws, &ws.topology),
        &options,
        &archive,
    )
    .expect("the export is written");
    let losses = report
        .non_exact()
        .iter()
        .map(|i| (i.code.clone(), i.node_path.clone()))
        .collect();
    let project = parse(&String::from_utf8(read_entry(&archive, "project.xml")).unwrap());
    let mut replayed = Vec::new();
    for &(part, track) in clips {
        let mut devices = Vec::new();
        project.find("ClapPlugin", &mut devices);
        let instrument = devices
            .iter()
            .find(|d| d.attrs["name"] == format!("{track}.instrument"))
            .unwrap();
        let events = host_events(&project, track, RATE);
        let rendered = hosted(&plugin_chunk(&archive, instrument), &events);
        let reference = native(ws, part, track);
        super::assert_null(&rendered, &reference);
        replayed.push(events);
    }
    (losses, replayed)
}

fn count(events: &[(usize, Muz2EventKind)], pred: fn(&Muz2EventKind) -> bool) -> usize {
    events.iter().filter(|e| pred(&e.1)).count()
}

/// Controllers, bends and five note expressions on the bowed string, and an
/// instant tie glide on the studio synth. The bowed string seeds each note's
/// variation from its pitch and onset frame, which a host carries: the export
/// passes `--strict` and the replay is bit-exact although `Muz2.clap` numbers
/// the notes itself.
#[test]
fn a_dawproject_export_replays_through_muz2_clap_as_rendered() {
    let ws = compile(PIECE);
    let (losses, events) = replay(&ws, &[("line", "line_trk"), ("held", "held_trk")], true);
    assert!(losses.is_empty(), "{losses:?}");
    let line = &events[0];
    assert_eq!(
        count(line, |k| matches!(k, Muz2EventKind::ControlChange { .. })),
        2
    );
    assert_eq!(
        count(line, |k| matches!(k, Muz2EventKind::PitchWheel { .. })),
        4
    );
    assert_eq!(
        count(line, |k| matches!(k, Muz2EventKind::NoteExpression { .. })),
        20
    );
    assert_eq!(
        count(&events[1], |k| matches!(
            k,
            Muz2EventKind::NoteExpression { .. }
        )),
        2
    );
}

/// Chords whose releases ring under later notes, controllers, bends and the
/// volume lane on the studio synth: the export passes `--strict` and the
/// replay is bit-exact.
#[test]
fn a_strict_dawproject_export_replays_through_muz2_clap_as_rendered() {
    const CHORDS: &str = r#"piece chords
meter 3/4
tempo 96bpm
key C major
form a:1

part pad in a : Poly = score { | [c4 e4 g4]:q@cc(74, 1.0) [d4 f4 a4]:q@bend(0.5) [e4 g4 b4]:q@cc(74, 0.0) | }.express({ volume: 0.625 })
part bass in a : Poly { score { | c2~>e2:h g2:q@bend(-1.5) | } }

track pad_trk = pad -> synth.studio () -> master @ 0dB
track bass_trk = bass -> synth.studio () -> master @ 0dB
"#;
    let ws = compile(CHORDS);
    let (losses, events) = replay(&ws, &[("pad", "pad_trk"), ("bass", "bass_trk")], true);
    assert!(losses.is_empty(), "{losses:?}");
    let pad = &events[0];
    assert_eq!(count(pad, |k| matches!(k, Muz2EventKind::NoteOn { .. })), 9);
    // A controller or bend written on a chord is sent for each chord tone,
    // and each bend returns to centre when its note ends.
    assert_eq!(
        count(pad, |k| matches!(k, Muz2EventKind::ControlChange { .. })),
        6
    );
    assert_eq!(
        count(pad, |k| matches!(k, Muz2EventKind::PitchWheel { .. })),
        6
    );
    assert_eq!(
        count(&events[1], |k| matches!(
            k,
            Muz2EventKind::PitchWheel { .. }
        )),
        2
    );
}
