//! Every built-in kernel restores from a persisted checkpoint exactly: a
//! range rendered from a warm checkpoint store, with fresh kernels, is
//! sample-identical to the same frames of an uninterrupted render. A kernel
//! whose snapshot misses part of its state would make warm section renders
//! silently differ from the full render.
#![allow(non_snake_case)]

use muz_graph::{CheckpointStore, GraphExecutor, RangeRequest, RangeStart, StereoBuffer};
use muz_kernels::{KernelError, builtin_device_specs, instantiate_kernel};
use muz_perform::{GestureSchedule, PerformedPart};
use muz_rt::AudioKernel;
use muz_types::*;
use std::collections::BTreeMap;

const RATE: u32 = 48_000;
/// Two one-bar sections at 120 bpm.
const END: u64 = 4 * RATE as u64;
/// The boundary, off the block grid and off a whole second.
const B: u64 = 2 * RATE as u64 + 1_000;

fn spine() -> FormSpine {
    let mut spine = FormSpine::default();
    for (id, bars) in [("a", 0..1), ("b", 1..2)] {
        spine.sections.push(SectionSpine {
            id: id.into(),
            span: TickSpan {
                start: ScoreTick(CANONICAL_PPQ * 4 * bars.start),
                end: ScoreTick(CANONICAL_PPQ * 4 * bars.end),
            },
            meter: Meter { beats: 4, unit: 4 },
            tempo: TempoCurve::ConstantBpm(120.),
            harmony: vec![],
            meter_changes: vec![],
        });
    }
    spine
}

fn note(at: f64, pitch: f64, on: bool) -> (Seconds, GestureKind) {
    let kind = if on {
        GestureKind::NoteOn {
            voice_slot: pitch as u16,
            voicing_id: DefId(1),
            tone_id: DefId(pitch as u64),
            pitch_midi: pitch,
            velocity: 0.8,
        }
    } else {
        GestureKind::NoteOff {
            voice_slot: pitch as u16,
            tone_id: DefId(pitch as u64),
            release_velocity: 0.,
        }
    };
    (Seconds(at), kind)
}

struct Piece {
    topo: SessionTopology,
    schedule: GestureSchedule,
}

/// `source -> device -> master bus` for an effect, or `device -> master bus`
/// for an instrument, with notes released before and held across `B`.
fn piece(type_id: &str) -> Piece {
    let specs = builtin_device_specs();
    let spec = |id: &str| specs.iter().find(|s| s.type_id == id).unwrap().clone();
    let mut topo = SessionTopology {
        spine: spine(),
        ..Default::default()
    };
    let device = spec(type_id);
    let instrument = device.category == DeviceCategory::Instrument;
    let mut ids = vec![];
    let chain: Vec<&str> = if instrument {
        vec![type_id, "bus.stereo"]
    } else {
        vec!["synth.studio", type_id, "bus.stereo"]
    };
    for (i, ty) in chain.iter().enumerate() {
        let id = NodeId(i as u32 + 1);
        ids.push(id);
        topo.devices.push(DeviceInstanceSpec {
            node_id: id,
            path: format!("n{}", id.0),
            spec: spec(ty),
            param_values: vec![],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    }
    for pair in ids.windows(2) {
        topo.edges.push(AudioEdge {
            from: pair[0],
            to: pair[1],
            gain_db: 0.,
            is_sidechain: false,
        });
    }
    let master = *ids.last().unwrap();
    topo.tracks.push(TrackBinding {
        track_id: "t".into(),
        part_id: None,
        instrument_node: Some(ids[0]),
        insert_nodes: ids[1..ids.len() - 1].to_vec(),
        output_bus: "master".into(),
        send_gain_db: 0.,
        pan: 0.,
        mute: false,
        solo: false,
        extra_sends: vec![],
    });
    topo.buses.push(BusBinding {
        bus_id: "master".into(),
        node_id: master,
        insert_nodes: vec![],
        output_bus: None,
        gain_db: 0.,
        pan: 0.,
    });
    let mut schedule = GestureSchedule::new(&topo.automations, &topo.spine, RATE);
    schedule.add_part(
        ids[0],
        &PerformedPart {
            extra_gestures: vec![
                note(0.1, 48., true),
                note(0.6, 48., false),
                note(1.2, 60., true),
                note(1.5, 67., true),
                note(1.7, 67., false),
                note(3.0, 60., false),
            ],
            ..Default::default()
        },
    );
    Piece { topo, schedule }
}

fn executor(piece: &Piece) -> GraphExecutor {
    let mut kernels: BTreeMap<NodeId, Box<dyn AudioKernel>> = BTreeMap::new();
    for d in &piece.topo.devices {
        let mut k = instantiate_kernel(d, RATE).expect("kernel");
        k.reset(RATE);
        kernels.insert(d.node_id, k);
    }
    GraphExecutor::new(&piece.topo, kernels).unwrap()
}

fn first_difference(found: &StereoBuffer, expected: &StereoBuffer) -> Option<String> {
    if found.0.len() != expected.0.len() {
        return Some(format!("length {} vs {}", found.0.len(), expected.0.len()));
    }
    for (channel, (a, b)) in [(&found.0, &expected.0), (&found.1, &expected.1)]
        .into_iter()
        .enumerate()
    {
        if let Some(i) = a
            .iter()
            .zip(b)
            .position(|(x, y)| x.to_bits() != y.to_bits())
        {
            return Some(format!(
                "channel {channel} differs first at frame {i}: {} vs {}",
                a[i], b[i]
            ));
        }
    }
    None
}

#[test]
fn every_builtin_kernel_restores_a_section_exactly() {
    let mut failures = Vec::new();
    for spec in builtin_device_specs() {
        let type_id = spec.type_id.as_str();
        if type_id == "bus.stereo" {
            continue;
        }
        let piece = piece(type_id);
        // A device that plays an external asset (an SFZ program, a sample
        // directory) cannot be built without one, and is never substituted.
        if piece.topo.devices.iter().any(|d| {
            matches!(
                instantiate_kernel(d, RATE),
                Err(KernelError::MissingAsset { .. })
            )
        }) {
            continue;
        }
        let mut exec = executor(&piece);
        let full = exec
            .try_render_scheduled(&piece.schedule, RATE, 0, END as usize)
            .unwrap();
        let expected = (full.0[B as usize..].to_vec(), full.1[B as usize..].to_vec());
        let dir = tempfile::tempdir().unwrap();
        let store = CheckpointStore::open(dir.path(), 1 << 30).unwrap();
        for pass in ["cold", "warm"] {
            let render = executor(&piece)
                .render_exact(
                    &piece.schedule,
                    RATE,
                    RangeRequest::new(B..END),
                    Some(&store),
                )
                .unwrap();
            if pass == "warm" && !matches!(render.start, RangeStart::Checkpoint { .. }) {
                failures.push(format!(
                    "{type_id}: warm pass did not restore: {:?}",
                    render.issues
                ));
                continue;
            }
            if let Some(difference) = first_difference(&render.master, &expected) {
                failures.push(format!("{type_id} ({pass}): {difference}"));
            }
        }
        // A range that starts and ends inside a processing block, where the
        // full render processed whole blocks across both ends.
        let range = 1_000..B;
        let render = executor(&piece)
            .render_exact(
                &piece.schedule,
                RATE,
                RangeRequest::new(range.clone()),
                None,
            )
            .unwrap();
        let expected = (
            full.0[range.start as usize..range.end as usize].to_vec(),
            full.1[range.start as usize..range.end as usize].to_vec(),
        );
        if let Some(difference) = first_difference(&render.master, &expected) {
            failures.push(format!("{type_id} (first section): {difference}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
