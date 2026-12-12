//! Full-chain stem null: every channel of a `DAWProject` export, replayed as
//! a host plays it (the instrument and each `Muz2.clap` insert, the track's
//! fader included, loaded from the exported state files), sounds exactly as
//! the track stems `mz render` writes for the same piece, and the channels
//! summed at their exported volumes through the master chain match the
//! rendered master.

use super::W_clap_roundtrip::{Element, Stereo, clap_block, host_events, parse, read_entry};
use crate::*;
use muz_interchange::{DawProjectOptions, export_dawproject};
use muz_render::{
    Checkpoints, PrepareOptions, PreparedRender, RenderRequest, Selection, StemCaching,
    ensure_renderable_topology,
};
use muz_score::compile_source_str;
use std::path::Path;

/// A patch instrument through a built-in insert, a patch effect and the
/// track fader (gain and pan); a built-in instrument through a compressor and
/// its fader into a bus with its own insert; the master bus with an insert.
const PIECE: &str = r#"piece chain
meter 4/4
tempo 110bpm
key C major
form a:2
tail 0.5s

patch reed(cutoff: Freq = 1.8kHz, drive: Ratio = 20%) : Instrument {
  node core = osc.saw(note.freq * detune(-6c))
  node edge = osc.square(note.freq, 40%)
  node flt = filter.svf_lp(core * 0.6 + edge * 0.3, cutoff, q = 0.9)
  node env = env.adsr(6ms, 90ms, 55%, 140ms)
  out stereo(tanh(flt * (1 + drive * 2.0)) * env * note.vel)
}

patch warmth(amount: Ratio = 30%) : Fx {
  out stereo(tanh(audio.in_l * (1 + amount)), tanh(audio.in_r * (1 + amount)))
}

part line : Poly {
  score {
    | c4:q e4:q@vel(60%) g4:e a4:e [c5 e5]:q | d4:h [f4 a4]:h |
  }
}

part pad : Poly {
  score {
    | [c3 g3 e4]:w | [d3 a3 f4]:h. r:q |
  }
}

track line_trk = line -> reed(cutoff = 2.4kHz, drive = 35%)
  -> [hp(90Hz), warmth(amount = 45%)] -> master @ -4dB, pan = -0.3
track pad_trk = pad -> synth.studio()
  -> [comp(thresh = -18dB, ratio = 3.0)] -> keys_bus @ -2dB, pan = 0.25

bus keys_bus = [hp(60Hz)] -> master @ -1.5dB

bus master = [comp(thresh = -10dB, ratio = 2.0)]
"#;

/// The `ClapPlugin` elements of the channel named `name`, in signal order.
fn channel_devices<'a>(project: &'a Element, name: &str) -> Vec<&'a Element> {
    let mut tracks = Vec::new();
    project.find("Track", &mut tracks);
    let track = tracks
        .into_iter()
        .find(|t| t.attrs["name"] == name)
        .unwrap_or_else(|| panic!("no exported track `{name}`"));
    let channel = track.all("Channel").next().expect("track has a channel");
    let mut devices = Vec::new();
    channel.find("ClapPlugin", &mut devices);
    devices
}

/// The channel volume of `name` as a linear gain.
fn channel_gain(project: &Element, name: &str) -> f32 {
    let mut tracks = Vec::new();
    project.find("Track", &mut tracks);
    let track = tracks
        .into_iter()
        .find(|t| t.attrs["name"] == name)
        .unwrap();
    let channel = track.all("Channel").next().unwrap();
    let volume = channel.all("Volume").next().expect("channel volume");
    assert_eq!(volume.attrs["unit"], "decibel");
    let pan = channel.all("Pan").next().expect("channel pan");
    // The fader plugin applies the pan, so the channel's own stays centred.
    assert_eq!(pan.attr::<f64>("value"), 0.5, "`{name}` pans twice");
    10_f32.powf(volume.attr::<f32>("value") / 20.)
}

/// Host block lengths: irregular ones, and the whole multiples of the
/// engine's block that hosts commonly use.
const IRREGULAR: &[usize] = &[333, 1, 4096, 257, 1000];
const ALIGNED: &[usize] = &[512, 1024, 256];

/// Runs `input` (silence for an instrument) through one exported device in
/// host blocks of the lengths `blocks` cycles through.
#[allow(clippy::too_many_arguments)] // test helper; each argument is part of the host setup
fn host_device(
    rate: u32,
    archive: &Path,
    device: &Element,
    kind: Muz2PluginKind,
    events: &[(usize, Muz2EventKind)],
    input: Option<&Stereo>,
    frames: usize,
    blocks: &[usize],
) -> Stereo {
    let state = &device.all("State").next().unwrap().attrs["path"];
    let mut plugin = Muz2ClapInstance::new(kind, rate).unwrap();
    plugin
        .load_state(&read_entry(archive, state))
        .unwrap_or_else(|e| panic!("`{}` does not load: {e}", device.attrs["name"]));
    let mut out: Stereo = [vec![0.; frames], vec![0.; frames]];
    let mut start = 0;
    for &n in blocks.iter().cycle() {
        if start >= frames {
            break;
        }
        let n = n.min(frames - start);
        let block = clap_block(events, start, n);
        let source = input.map(|[l, r]| [&l[start..start + n], &r[start..start + n]]);
        let [left, right] = &mut out;
        plugin.process(
            &block,
            source,
            None,
            [&mut left[start..start + n], &mut right[start..start + n]],
        );
        start += n;
    }
    out
}

/// A channel's device chain as a host runs it: the instrument (when the
/// channel plays notes) then each insert.
#[allow(clippy::too_many_arguments)] // test helper; each argument is part of the host setup
fn host_channel(
    rate: u32,
    archive: &Path,
    project: &Element,
    name: &str,
    input: Option<Stereo>,
    frames: usize,
    blocks: &[usize],
) -> Stereo {
    let devices = channel_devices(project, name);
    assert!(!devices.is_empty(), "`{name}` exports no devices");
    let mut signal = input;
    for (i, device) in devices.iter().enumerate() {
        let instrument = i == 0 && signal.is_none();
        let (kind, events) = if instrument {
            (Muz2PluginKind::Instrument, host_events(project, name, rate))
        } else {
            (Muz2PluginKind::Fx, Vec::new())
        };
        signal = Some(host_device(
            rate,
            archive,
            device,
            kind,
            &events,
            signal.as_ref(),
            frames,
            blocks,
        ));
    }
    signal.unwrap()
}

fn mix_into(sum: &mut Stereo, channel: &Stereo, gain: f32) {
    for (to, from) in sum.iter_mut().zip(channel) {
        for (t, f) in to.iter_mut().zip(from) {
            *t += f * gain;
        }
    }
}

/// Largest difference between two signals, in dBFS.
fn residual_db(a: &Stereo, b: &Stereo) -> f64 {
    let residual = a
        .iter()
        .flatten()
        .zip(b.iter().flatten())
        .fold(0_f64, |m, (x, y)| m.max(f64::from((x - y).abs())));
    20. * residual.log10()
}

#[test]
fn every_exported_channel_nulls_against_the_render_stems() {
    chain_nulls(48_000);
}

/// The same at another host rate: the plugin renders at the rate the host
/// gives it, as the engine renders at the rate it is asked for.
#[test]
fn the_chain_nulls_at_a_44k1_host_rate() {
    chain_nulls(44_100);
}

fn chain_nulls(rate: u32) {
    verify_chain(rate, PIECE, false)
}

const TRANSFER: &str = include_str!("../../tests/fixtures/transfer.mz");

#[test]
fn layered_expression_and_tempo_steps_replay_from_the_archive() {
    let (strict, _) = TRANSFER.split_once("automate ").unwrap();
    verify_chain(48_000, strict, true);
}

fn verify_chain(rate: u32, source: &str, layered: bool) {
    let ws = compile_source_str("chain.mz", source).unwrap_or_else(|d| panic!("{d:#?}"));
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("chain.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions {
            strict: true,
            audio_stems: None,
        },
        &archive,
    )
    .unwrap_or_else(|e| panic!("the strict export is refused: {e:?}"));
    assert!(report.passes_strict(), "{:?}", report.non_exact());
    let project = parse(&String::from_utf8(read_entry(&archive, "project.xml")).unwrap());

    let mut channels = vec![("line_trk", None), ("pad_trk", Some("keys_bus"))];
    if layered {
        channels.push(("shadow", Some("keys_bus")));
    }
    let mut tracks = Vec::new();
    project.find("Track", &mut tracks);
    let channel = |name: &str| {
        tracks
            .iter()
            .find(|t| t.attrs["name"] == name)
            .unwrap()
            .all("Channel")
            .next()
            .unwrap()
    };
    for &(track, bus) in &channels {
        assert_eq!(
            channel(track).attrs["destination"],
            channel(bus.unwrap_or("master")).attrs["id"]
        );
    }
    assert_eq!(
        channel("keys_bus").attrs["destination"],
        channel("master").attrs["id"]
    );
    let mut prepared = PreparedRender::prepare(
        &ws,
        ensure_renderable_topology(&ws),
        &PrepareOptions {
            sample_rate: rate,
            ..PrepareOptions::default()
        },
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let rendered = prepared
        .render(
            &RenderRequest::full()
                .stems(Selection::All)
                .buses(Selection::All)
                .checkpoints(Checkpoints::Off)
                .stem_cache(StemCaching::Off),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let frames = rendered.master.0.len();
    let stereo = |b: &muz_graph::StereoBuffer| -> Stereo { [b.0.clone(), b.1.clone()] };

    // A filter stops processing a block once its input and state are
    // silent, so where blocks start shows hundreds of dB down. Hosted in
    // blocks on the engine's grid, a channel is bit for bit the stem until
    // the form ends (the engine renders the tail on a grid that starts
    // there); in any blocks, it nulls far below anything audible.
    for (blocks, exact) in [(ALIGNED, true), (IRREGULAR, false)] {
        let mut keys_bus_in: Stereo = [vec![0.; frames], vec![0.; frames]];
        let mut master_in: Stereo = [vec![0.; frames], vec![0.; frames]];
        for &(track, bus) in &channels {
            let hosted = host_channel(rate, &archive, &project, track, None, frames, blocks);
            // Instrument, inserts and fader, sample for sample.
            let stem = stereo(&rendered.stems[track]);
            let db = residual_db(&hosted, &stem);
            assert!(db < -300., "`{track}` residual {db} dBFS");
            if exact {
                let end = rendered.end_frame as usize;
                let form = |s: &Stereo| -> Stereo { [s[0][..end].to_vec(), s[1][..end].to_vec()] };
                super::assert_null(&form(&hosted), &form(&stem));
            }
            let sum = if bus.is_some() {
                &mut keys_bus_in
            } else {
                &mut master_in
            };
            mix_into(sum, &hosted, channel_gain(&project, track));
        }
        let keys_bus = host_channel(
            rate,
            &archive,
            &project,
            "keys_bus",
            Some(keys_bus_in),
            frames,
            blocks,
        );
        let bus_db = residual_db(&keys_bus, &stereo(&rendered.buses["keys_bus"]));
        assert!(bus_db < -120., "keys_bus residual {bus_db} dBFS");
        mix_into(
            &mut master_in,
            &keys_bus,
            channel_gain(&project, "keys_bus"),
        );
        let master = host_channel(
            rate,
            &archive,
            &project,
            "master",
            Some(master_in),
            frames,
            blocks,
        );
        let master_db = residual_db(&master, &stereo(&rendered.master));
        assert!(master_db < -120., "master residual {master_db} dBFS");
    }
}

#[test]
fn automation_reaches_the_instrument_on_the_new_tempo_boundary() {
    let ws = compile_source_str("transfer.mz", TRANSFER).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("transfer.dawproject");
    let report = export_dawproject(
        &muz_perform::PerformancePlan::new(&ws, &ws.topology),
        &DawProjectOptions::default(),
        &archive,
    )
    .unwrap();
    assert!(
        report
            .non_exact()
            .iter()
            .any(|i| i.code == "automation.host_smoothed"),
        "{report:?}"
    );
    let project = parse(&String::from_utf8(read_entry(&archive, "project.xml")).unwrap());
    let events = host_events(&project, "line_trk", 48_000);
    let moves = events
        .iter()
        .filter_map(|&(at, event)| match event {
            Muz2EventKind::ParamValue { param, value } => Some((at, param, value)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let cutoff = ws
        .topology
        .devices
        .iter()
        .find(|dev| dev.path == "line_trk.instrument")
        .unwrap()
        .spec
        .params
        .iter()
        .find(|p| p.id == "cutoff_hz")
        .unwrap()
        .index;
    assert_eq!(moves, [(0, cutoff, 1800.), (96_000, cutoff, 400.)]);
    let attacks = events
        .iter()
        .filter_map(|&(at, event)| matches!(event, Muz2EventKind::NoteOn { .. }).then_some(at))
        .collect::<Vec<_>>();
    assert_eq!(
        attacks,
        [0, 24000, 48000, 60000, 72000, 72000, 96000, 156000, 156000]
    );
    let device = channel_devices(&project, "line_trk")[0];
    let play = |events: &[(usize, Muz2EventKind)]| {
        host_device(
            48_000,
            &archive,
            device,
            Muz2PluginKind::Instrument,
            events,
            None,
            216000,
            IRREGULAR,
        )
    };
    let automated = play(&events);
    let held = play(
        &events
            .into_iter()
            .filter(|(at, e)| *at == 0 || !matches!(e, Muz2EventKind::ParamValue { .. }))
            .collect::<Vec<_>>(),
    );
    assert_eq!(automated[0][..96_000], held[0][..96_000]);
    assert!(
        automated[0][96_000..]
            .iter()
            .zip(&held[0][96_000..])
            .any(|(a, b)| (a - b).abs() > 1e-4)
    );
}
