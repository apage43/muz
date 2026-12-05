//! A piece exported strictly to `DAWProject`, replayed as a host would play
//! it through `Muz2.clap` (notes and CLAP note expressions, controllers and
//! pitch wheel as MIDI 1.0), sounds as the native render does.

use super::{RawEvent, raw_event};
use crate::{plugin::translate, *};
use muz_interchange::{DawProjectOptions, export_dawproject_performed};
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

track line_trk = line -> synth.bowed_string () -> master @ 0dB
track held_trk = held -> synth.studio () -> master @ 0dB
"#;

type Stereo = [Vec<f32>; 2];

/// One XML element: its name, attributes and the elements inside it.
#[derive(Debug)]
struct Element {
    name: String,
    attrs: BTreeMap<String, String>,
    children: Vec<Element>,
}

impl Element {
    fn attr<T: std::str::FromStr>(&self, key: &str) -> T
    where
        T::Err: std::fmt::Debug,
    {
        self.attrs[key].parse().unwrap()
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Every element named `name` at any depth, in document order.
    fn find<'a>(&'a self, name: &str, out: &mut Vec<&'a Element>) {
        for child in &self.children {
            if child.name == name {
                out.push(child);
            }
            child.find(name, out);
        }
    }
}

fn parse(text: &str) -> Element {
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

fn read_entry(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    let mut bytes = Vec::new();
    zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
    bytes
}

fn compile() -> CompiledWorkspace {
    let mut ws = compile_source_str("roundtrip.mz", PIECE).unwrap();
    // `~>` glides for 35 ms unless told otherwise; an instant glide is exact.
    for event in &mut ws.parts.get_mut("held").unwrap().events {
        let ScoreEvent::Voicing { tones, .. } = event;
        for tie in tones.iter_mut().filter_map(|t| t.tie_from.as_mut()) {
            tie.glide = Seconds(0.0);
        }
    }
    ws
}

/// Some kernels seed per-note variation from a tone's identity, which a host
/// cannot carry: it numbers notes itself. Renumbers the renderer's tones in
/// the order `Muz2.clap` numbers the notes it is sent, a tied tone keeping
/// the number of the note it continues.
fn renumber_tones(gestures: &mut [GestureEvent]) {
    let mut tones = BTreeMap::new();
    let mut slots = BTreeMap::new();
    let mut next = 1;
    for gesture in gestures {
        match &mut gesture.kind {
            GestureKind::NoteOn {
                voice_slot,
                voicing_id,
                tone_id,
                ..
            } => {
                let id = DefId(next);
                next += 1;
                tones.insert(*tone_id, id);
                slots.insert(*voice_slot, id);
                (*voicing_id, *tone_id) = (id, id);
            }
            GestureKind::NoteGlide {
                voice_slot,
                voicing_id,
                tone_id,
                ..
            } => {
                let id = slots[voice_slot];
                tones.insert(*tone_id, id);
                (*voicing_id, *tone_id) = (id, id);
            }
            GestureKind::NoteOff { tone_id, .. } => *tone_id = tones[tone_id],
            _ => {}
        }
    }
}

/// The native render of `part` on `track`'s instrument, in one call.
fn native(ws: &CompiledWorkspace, part: &str, track: &str) -> Stereo {
    let spine = &ws.topology.spine;
    let performed =
        lower_part_performed(&ws.parts[part], ws.part_performance.get(part), spine).unwrap();
    let mut gestures =
        lower_performed_to_gestures(&performed, &[], None, spine, RATE, 0, FRAMES as u32);
    renumber_tones(&mut gestures);
    let path = format!("{track}.instrument");
    let device = ws.topology.devices.iter().find(|d| d.path == path).unwrap();
    let mut kernel = instantiate_kernel(device, RATE).unwrap();
    kernel.reset(RATE);
    let mut out: Stereo = [vec![0.; FRAMES], vec![0.; FRAMES]];
    let silence = vec![0.; FRAMES];
    let [left, right] = &mut out;
    kernel.process(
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
            sample_rate: RATE,
        },
    );
    out
}

/// What a host sends for the clip of `track`, at absolute frames: notes and
/// their expressions, channel controllers and pitch bend.
fn host_events(
    ws: &CompiledWorkspace,
    project: &Element,
    track: &str,
) -> Vec<(usize, Muz2EventKind)> {
    let spine = &ws.topology.spine;
    let frame = |beats: f64| {
        let tick = ScoreTick((beats * CANONICAL_PPQ as f64).round() as i64);
        (spine.ticks_to_seconds(tick).0 * f64::from(RATE)).round() as usize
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
    events.sort_by_key(|e| (e.0, e.1));
    events.into_iter().map(|(at, _, kind)| (at, kind)).collect()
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
        let block: Vec<Muz2Event> = events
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
            .collect();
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

#[test]
fn a_strict_dawproject_export_replays_through_muz2_clap_as_rendered() {
    let ws = compile();
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("roundtrip.dawproject");
    let options = DawProjectOptions {
        strict: true,
        ..DawProjectOptions::default()
    };
    let report = export_dawproject_performed(
        &ws.topology,
        &ws.parts,
        &ws.part_performance,
        &options,
        &archive,
    )
    .expect("controllers, bends and note expressions export exactly");
    assert!(report.passes_strict());
    let project = parse(&String::from_utf8(read_entry(&archive, "project.xml")).unwrap());

    for (part, track) in [("line", "line_trk"), ("held", "held_trk")] {
        let mut devices = Vec::new();
        project.find("ClapPlugin", &mut devices);
        let instrument = devices
            .iter()
            .find(|d| d.attrs["name"] == format!("{track}.instrument"))
            .unwrap();
        let state_path = &instrument.all("State").next().unwrap().attrs["path"];
        let events = host_events(&ws, &project, track);
        let kinds = |pred: fn(&Muz2EventKind) -> bool| events.iter().filter(|e| pred(&e.1)).count();
        if part == "line" {
            assert_eq!(
                kinds(|k| matches!(k, Muz2EventKind::ControlChange { .. })),
                2
            );
            assert_eq!(kinds(|k| matches!(k, Muz2EventKind::PitchWheel { .. })), 4);
            assert_eq!(
                kinds(|k| matches!(k, Muz2EventKind::NoteExpression { .. })),
                20
            );
        } else {
            assert_eq!(
                kinds(|k| matches!(k, Muz2EventKind::NoteExpression { .. })),
                2
            );
        }
        let rendered = hosted(&read_entry(&archive, state_path), &events);
        let reference = native(&ws, part, track);
        super::assert_null(&rendered, &reference);
    }
}
