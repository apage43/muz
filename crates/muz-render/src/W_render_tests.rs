//! End-to-end tests of the render pipeline on small synthetic pieces.

use super::*;
use muz_score::{CompiledWorkspace, compile_target};
use muz_types::SessionTopology;
use std::collections::BTreeSet;
use std::path::Path;

const RATE: u32 = DEFAULT_SAMPLE_RATE;

fn compile(dir: &Path, name: &str, src: &str) -> CompiledWorkspace {
    let path = dir.join(name);
    std::fs::write(&path, src).unwrap();
    compile_target(&path).unwrap_or_else(|d| panic!("{d:#?}"))
}

fn prepare(ws: &CompiledWorkspace) -> PreparedRender {
    PreparedRender::prepare(
        ws,
        ensure_renderable_topology(ws),
        &PrepareOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{e}"))
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

fn window(buffer: &muz_graph::StereoBuffer, start: u64, len: usize) -> (Vec<u32>, Vec<u32>) {
    let s = start as usize;
    (bits(&buffer.0[s..s + len]), bits(&buffer.1[s..s + len]))
}

fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0_f32, |a, s| a.max(s.abs()))
}

/// A sustained sample: four seconds of a 220 Hz sine at `level`.
fn write_sample(path: &Path, level: f32) {
    let n = RATE as usize * 4;
    let tone: Vec<f32> = (0..n)
        .map(|i| (std::f32::consts::TAU * 220.0 * i as f32 / RATE as f32).sin() * level)
        .collect();
    muz_kernels::write_wav_stereo(path, RATE, &tone, &tone).unwrap();
}

/// Two bars at 120 bpm (sections `a` and `b`, 96 000 frames each) of a
/// sampled part: a note struck two beats before `b` and held into it, and a
/// pickup struck one beat before `b` that also sounds into it. Nothing
/// starts inside `b`.
const HELD_INTO_SECTION: &str = r#"piece held_into_section
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.5s

let strings = sampler.zones([
  { path: "tone.wav", root: A3, lokey: C0, hikey: C8, gain_db: 0dB }
])

part held : Poly {
  score { | r:h a3~:h | a3:h r:h | }
}
part pickup : Poly {
  score { | r:h. e4~:q | e4:q r:h. | }
}

track held_trk = held -> strings -> master @ -6dB
track pickup_trk = pickup -> strings -> master @ -6dB
"#;

fn held_piece(dir: &Path) -> CompiledWorkspace {
    write_sample(&dir.join("tone.wav"), 0.5);
    compile(dir, "held.mz", HELD_INTO_SECTION)
}

#[test]
fn an_exact_section_is_the_same_window_of_the_full_render() {
    let dir = tempfile::tempdir().unwrap();
    let ws = held_piece(dir.path());
    let store = dir.path().join("checkpoints");

    let mut prepared = prepare(&ws);
    let full = prepared
        .render(&RenderRequest::full().stems(Selection::All))
        .unwrap();
    assert_eq!(
        full.exactness,
        Exactness::Exact {
            from_checkpoint: None
        }
    );

    for attempt in 0..2 {
        let section = prepared
            .render(
                &RenderRequest::section("b", SectionMode::Exact)
                    .stems(Selection::All)
                    .checkpoints(Checkpoints::Dir(store.clone())),
            )
            .unwrap();
        assert_eq!(section.section.as_deref(), Some("b#1"));
        assert_eq!(section.start_frame, 96_000);
        assert_eq!(section.end_frame, 192_000);
        // `b` ends the form, so it rings out exactly like the full render.
        assert_eq!(section.tail_frames, full.tail_frames);
        let len = section.master.0.len();
        assert_eq!(len as u64, 96_000 + full.tail_frames);
        assert_eq!(
            window(&section.master, 0, len),
            window(&full.master, 96_000, len),
            "attempt {attempt}: master differs from the full render's window"
        );
        for (track, stem) in &section.stems {
            assert_eq!(
                window(stem, 0, len),
                window(&full.stems[track], 96_000, len),
                "attempt {attempt}: stem `{track}` differs"
            );
        }
        // The held note and the pickup sound from the section's first frame.
        for track in ["held_trk", "pickup_trk"] {
            assert!(
                peak(&section.stems[track].0[..2_400]) > 0.05,
                "`{track}` is silent at the start of the section"
            );
        }
        match attempt {
            // Cold store: the prefix was rendered and checkpoints written.
            0 => {
                assert_eq!(
                    section.exactness,
                    Exactness::Exact {
                        from_checkpoint: None
                    }
                );
                assert!(section.checkpoints_written > 0);
            }
            // Warm store: restored from the checkpoint at the boundary.
            _ => assert_eq!(
                section.exactness,
                Exactness::Exact {
                    from_checkpoint: Some(96_000)
                }
            ),
        }
    }
}

#[test]
fn a_preview_says_it_restarts_and_differs_from_the_exact_render() {
    let dir = tempfile::tempdir().unwrap();
    write_sample(&dir.path().join("tone.wav"), 0.5);
    // The held note is struck on the first beat, long before the pre-roll.
    let ws = compile(
        dir.path(),
        "held_long.mz",
        &HELD_INTO_SECTION.replace("| r:h a3~:h | a3:h r:h |", "| a3~:w | a3:h r:h |"),
    );
    let mut prepared = prepare(&ws);
    let exact = prepared
        .render(&RenderRequest::section("b", SectionMode::Exact).checkpoints(Checkpoints::Off))
        .unwrap();
    let preview = prepared
        .render(&RenderRequest::section("b#1", SectionMode::Preview))
        .unwrap();
    let pre_roll = (PREVIEW_PRE_ROLL_SECONDS * f64::from(RATE)) as u64;
    assert_eq!(
        preview.exactness,
        Exactness::Preview {
            // On the 256-frame block grid of a full render.
            from_frame: (96_000 - pre_roll) / 256 * 256
        }
    );
    assert_eq!(preview.master.0.len(), exact.master.0.len());
    // Held notes are struck again at the cold start, so the section is not silent ...
    assert!(peak(&preview.master.0[..2_400]) > 0.01);
    // ... but it is not the full render's audio.
    assert_ne!(bits(&preview.master.0), bits(&exact.master.0));
}

#[test]
fn an_edited_sample_at_the_same_path_does_not_restore_a_stale_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let ws = held_piece(dir.path());
    let store = dir.path().join("checkpoints");
    let section = || {
        RenderRequest::section("b", SectionMode::Exact).checkpoints(Checkpoints::Dir(store.clone()))
    };
    let first = prepare(&ws).render(&section()).unwrap();
    assert!(first.checkpoints_written > 0);

    // Same path, same length, different audio.
    write_sample(&dir.path().join("tone.wav"), 0.25);
    let mut prepared = prepare(&ws);
    let full = prepared.render(&RenderRequest::full()).unwrap();
    let again = prepared.render(&section()).unwrap();
    assert_eq!(
        again.exactness,
        Exactness::Exact {
            from_checkpoint: None
        },
        "a checkpoint taken with the old sample was restored"
    );
    let len = again.master.0.len();
    assert_eq!(
        window(&again.master, 0, len),
        window(&full.master, 96_000, len)
    );
    assert_ne!(bits(&again.master.0), bits(&first.master.0));

    // An unchanged sample keeps using the store.
    let warm = prepare(&ws).render(&section()).unwrap();
    assert_eq!(
        warm.exactness,
        Exactness::Exact {
            from_checkpoint: Some(96_000)
        }
    );
}

#[test]
fn asset_digests_follow_file_edits_not_just_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ws = held_piece(dir.path());
    let topo = ensure_renderable_topology(&ws);
    let sampler = topo
        .devices
        .iter()
        .find(|d| d.spec.type_id == "sampler.zones")
        .unwrap();
    let resolved = muz_score::resolve_device_paths(sampler, &ws.source.root_dir);
    let before = asset_source_digest(&resolved);
    assert_ne!(before, 0);
    assert_eq!(asset_source_digest(&resolved), before);
    write_sample(&dir.path().join("tone.wav"), 0.5);
    assert_ne!(
        asset_source_digest(&resolved),
        before,
        "a rewrite must change the digest"
    );
}

#[test]
fn bus_rules_capture_buses_in_section_renders() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "bus.mz",
        r#"piece bus_capture
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0.25s

part lead : Poly {
  score { | c4:h e4:h | g4:h c5:h | }
}
bus band = [fx.gain(gain_db = -2dB)] -> master
track lead_trk = lead -> synth.studio() -> band @ -3dB

check band: true_peak(< 0dBTP, scope = any)
"#,
    );
    let mut prepared = prepare(&ws);
    assert_eq!(
        muz_gates::AcousticCapture::for_render(&prepared.topology, Some("a#1")).buses,
        BTreeSet::from(["band".to_owned()])
    );
    let only_band = Selection::Only(BTreeSet::from(["band".to_owned()]));
    let full = prepared
        .render(&RenderRequest::full().buses(only_band.clone()))
        .unwrap();
    let section = prepared
        .render(
            &RenderRequest::section("a", SectionMode::Exact)
                .buses(only_band)
                .checkpoints(Checkpoints::Off),
        )
        .unwrap();
    let bus = &section.buses["band"];
    assert_eq!(
        bus.0.len(),
        96_000,
        "a section that does not end the form has no tail"
    );
    assert_eq!(
        window(bus, 0, 96_000),
        window(&full.buses["band"], 0, 96_000)
    );
    assert!(peak(&bus.0) > 0.01);

    let err = prepared
        .render(&RenderRequest::full().buses(Selection::Only(BTreeSet::from(["nope".to_owned()]))))
        .unwrap_err();
    assert_eq!(err.code(), "E0528");
    assert!(err.to_string().contains("band"), "{err}");
}

#[test]
fn offline_output_compensates_limiter_lookahead() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "lookahead.mz",
        r#"piece lookahead
meter 4/4
tempo 120bpm
form a:1
tail 0.25s

patch click() : Instrument {
  node env = env.adsr(0ms, 3ms, 0%, 1ms)
  out stereo(osc.sine(note.freq) * env * note.vel)
}

part pa : Mono {
  score { | c6:q r:q r:q r:q | }
}
part pb : Mono {
  score { | c6:q r:q r:q r:q | }
}

track limited = pa -> click() -> [fx.limiter(ceiling_db = -1dB, release_ms = 60ms, lookahead_ms = 5ms)] -> master @ 0dB
track dry = pb -> click() -> master @ 0dB
"#,
    );
    let mut prepared = prepare(&ws);
    assert!(prepared.executor.total_latency_frames() >= 240);
    let out = prepared
        .render(&RenderRequest::full().stems(Selection::All))
        .unwrap();
    let onset = |s: &[f32]| s.iter().position(|x| x.abs() > 1e-6).unwrap();
    let dry = onset(&out.stems["dry"].0);
    let limited = onset(&out.stems["limited"].0);
    assert!(dry <= 2, "the dry click starts at frame {dry}");
    assert_eq!(
        limited, dry,
        "the limited click is delayed by its lookahead"
    );
    // The declared tail is kept whole: 2 s of form plus 0.25 s.
    assert_eq!(out.master.0.len(), 108_000);
    assert_eq!(out.stems["limited"].0.len(), 108_000);
}

#[test]
fn trackless_pieces_play_every_part_on_the_studio_synth_and_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "sketch.mz",
        "piece sketch\nmeter 4/4\ntempo 120bpm\nform a:1\n\
         part drum_kit = score { | c2:q c2:q c2:q c2:q | }\n\
         part melody = score { | c4:w | }\n",
    );
    let topo = ensure_renderable_topology(&ws);
    for device in topo.devices.iter().filter(|d| d.path.ends_with(".inst")) {
        assert_eq!(device.spec.type_id, "synth.studio", "{}", device.path);
    }
    let prepared = prepare(&ws);
    assert!(prepared.warnings.iter().any(|w| matches!(
        w,
        RenderWarning::AutoInstrumented { parts } if parts.len() == 2
    )));
    let w = prepared
        .warnings
        .iter()
        .find(|w| w.code() == "W0365")
        .unwrap();
    assert!(w.to_string().contains("`drum_kit`"), "{w}");
}

/// Notes a sampled instrument has no sample for are silent, and the render
/// says so (W0369) naming the device and keys; a second render counts afresh.
#[test]
fn notes_no_sample_answers_are_a_render_warning() {
    let dir = tempfile::tempdir().unwrap();
    write_sample(&dir.path().join("tone.wav"), 0.5);
    let ws = compile(
        dir.path(),
        "gaps.mz",
        "piece gaps\nmeter 4/4\ntempo 120bpm\nform a:1\n\
         let narrow = sampler.zones([\n  \
         { path: \"tone.wav\", root: C4, lokey: C4, hikey: E4, gain_db: 0dB }\n])\n\
         part p : Poly { score { | c4:q a2:q d4:q a2:q | } }\n\
         track t = p -> narrow -> master\n",
    );
    let mut prepared = prepare(&ws);
    for _ in 0..2 {
        let out = prepared.render(&RenderRequest::full()).unwrap();
        let found: Vec<_> = out
            .warnings
            .iter()
            .filter(|w| w.code() == "W0369")
            .collect();
        assert_eq!(found.len(), 1, "{:?}", out.warnings);
        assert!(
            matches!(found[0], RenderWarning::UnansweredNotes { count: 2, keys, .. } if keys == &[45]),
            "{:?}",
            found[0]
        );
        assert!(found[0].to_string().contains("MIDI 45"), "{}", found[0]);
    }
}

#[test]
fn sections_resolve_by_id_or_unique_name() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "form.mz",
        "piece form\nmeter 4/4\ntempo 120bpm\nform intro:1 chorus:1 chorus:1\n\
         part p : Poly { score { | c4:w | c4:w | c4:w | } }\n\
         track t = p -> synth.studio() -> master\n",
    );
    let spine = &ws.topology.spine;
    assert_eq!(resolve_section(spine, "intro").unwrap(), "intro#1");
    assert_eq!(resolve_section(spine, "chorus#2").unwrap(), "chorus#2");
    let err = resolve_section(spine, "chorus").unwrap_err();
    assert_eq!(err.code(), "E0527");
    assert!(err.to_string().contains("chorus#1, chorus#2"), "{err}");
    let err = resolve_section(spine, "outro").unwrap_err();
    assert_eq!(err.code(), "E0526");
    assert!(err.to_string().contains("unknown section"), "{err}");
}

/// Passes its input through and writes NaN from timeline frame 120 000 on.
struct Poison(muz_types::NodeId);
impl muz_rt::SnapshotBlob for Poison {
    fn snapshot_byte_len(&self) -> usize {
        0
    }
    fn write_snapshot(&self, _: u32, _: &mut [u8]) -> Result<usize, muz_rt::SnapshotError> {
        Ok(0)
    }
    fn read_snapshot(&mut self, _: u32, _: &[u8]) -> Result<(), muz_rt::SnapshotError> {
        Ok(())
    }
}
impl muz_rt::AudioKernel for Poison {
    fn node_id(&self) -> muz_types::NodeId {
        self.0
    }
    fn horizon(&self) -> muz_types::RenderHorizon {
        muz_types::RenderHorizon::ExactFiniteHistory { frames: 0 }
    }
    fn reset(&mut self, _: u32) {}
    fn process(
        &mut self,
        transport: muz_types::TransportSlice,
        _: &[muz_types::GestureEvent],
        audio: &mut muz_rt::AudioBlock<'_>,
    ) -> muz_rt::ProcessStatus {
        for i in 0..audio.frames {
            let poisoned = transport.start_frame + i as u64 >= 120_000;
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                let input = audio.inputs.get(ch).map_or(0.0, |input| input[i]);
                out[i] = if poisoned { f32::NAN } else { input };
            }
        }
        muz_rt::ProcessStatus::SOUNDING
    }
}

#[test]
fn non_finite_audio_is_a_typed_render_error() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(
        dir.path(),
        "nan.mz",
        "piece nan\nmeter 4/4\ntempo 120bpm\nform a:1 b:1\n\
         part p : Poly { score { | c4:w | c4:w | } }\n\
         track t = p -> synth.studio() -> [fx.gain(gain_db = 0dB)] -> master\n",
    );
    let mut prepared = prepare(&ws);
    let insert = prepared.topology.tracks[0].insert_nodes[0];
    let path = prepared.node_path(insert);
    prepared
        .executor
        .replace_kernel(insert, Box::new(Poison(insert)))
        .unwrap();
    prepared.executor.refresh_latency();
    let err = prepared
        .render(&RenderRequest::full().stems(Selection::All))
        .unwrap_err();
    assert_eq!(err.code(), "E0524", "{err}");
    let RenderError::NonFinite {
        output,
        frame,
        source,
        ..
    } = &err
    else {
        panic!("{err:?}");
    };
    assert!(output == "t" || output == "master", "{output}");
    assert_eq!(*frame, 120_000);
    assert_eq!(source.as_deref(), Some(path.as_str()), "{err}");
    // A section holding the poisoned frame fails too, never plausible
    // audio; the one before it is clean.
    for (section, fails) in [("b", true), ("a", false)] {
        let result = prepared.render(
            &RenderRequest::section(section, SectionMode::Exact).checkpoints(Checkpoints::Off),
        );
        assert_eq!(result.is_err(), fails, "{section}");
    }
}

#[test]
fn mute_windows_cut_a_delay_return_at_exact_samples_without_moving_its_fader() {
    let dir = tempfile::tempdir().unwrap();
    let tone = vec![0.5; RATE as usize * 4];
    muz_kernels::write_wav_stereo(&dir.path().join("tone.wav"), RATE, &tone, &tone).unwrap();
    let source = r#"piece mute_probe
use "std/automation.mz" as auto
meter 4/4
tempo 120bpm
form a:1 b:1
tail 0s
part held : Mono { score { | a3~:w | a3:w | } }
track t = held -> sampler.zones([{path: "tone.wav", root: A3, lokey: C0, hikey: C8}]) -> wet
bus wet = [fx.delay(time = 0.25beats, mix = 1, feedback = 0)] -> master
automate wet.gain_db = curve([[0beats, -6dB], [8beats, -3dB]], "linear")
"#;
    let request = RenderRequest::full().buses(Selection::All);
    let control = prepare(&compile(dir.path(), "probe.mz", source))
        .render(&request)
        .unwrap();
    let muted = format!(
        "{source}
mute [wet] during auto.window(1beats, 2beats, ramp = 0beats, silent = true)
mute [wet] during window(3beats, 5beats, ramp = 0.25beats, silent = true)
mute [wet] during window(6beats, 7beats, ramp = 0beats, floor_db = -160dB)
"
    );
    let mut prepared = prepare(&compile(dir.path(), "probe.mz", &muted));
    let output = prepared.render(&request).unwrap();
    let section = prepared
        .render(&RenderRequest::section("b", SectionMode::Exact).checkpoints(Checkpoints::Off))
        .unwrap();
    assert_eq!(
        window(&section.master, 0, 96_000),
        window(&output.master, 96_000, 96_000)
    );
    let wet = &output.buses["wet"];
    let dry = &control.buses["wet"];
    for (actual, reference) in [(&wet.0, &dry.0), (&wet.1, &dry.1)] {
        assert!(reference[12_000..168_001].iter().all(|x| *x > 0.01));
        for i in 12_000..=168_000 {
            match i {
                24_000..48_000 | 78_000..=114_000 => {
                    assert_eq!(actual[i].to_bits(), 0, "frame {i}")
                }
                72_001..78_000 | 114_001..120_000 => {
                    assert!(actual[i] > 0. && actual[i] < reference[i], "frame {i}")
                }
                144_000..168_000 => {
                    assert!((actual[i] / reference[i] - 1e-8).abs() < 1e-12, "frame {i}")
                }
                _ => assert_eq!(actual[i], reference[i], "frame {i}"),
            }
        }
    }
}

/// Two bars per section at 120 bpm: a lead and a pad through a bus ducked by
/// the drums, a shared echo return, an automated send and a kit track.
const ENSEMBLE: &str = r#"piece ensemble
meter 4/4
tempo 120bpm
form a:2 b:2 c:1
tail 0.5s

part lead : Poly { score { | c4:q e4:q g4:h | c4:w | c4:h e4:h | g4:w | c4:w | } }
part pad : Poly { score { | c3:w | e3:w | g3:w | c3:w | c3:w | } }
part low : Poly { score { | c2:h c2:h | c2:w | c2:h c2:h | c2:w | c2:w | } }
part beat : Drums { drums { | kick: X . X . | snare: . X . X | * 5 } }

track lead_t = lead -> synth.studio() -> band @ -6dB, sends = { echo: -9dB }
track pad_t = pad -> synth.studio() -> band @ -9dB, sends = { echo: -6dB }
track low_t = low -> synth.studio() -> master @ -9dB
track beat_t = beat -> kit({
  kick: { source: synth.studio(), midi_note: 36, sends: { echo: -12dB } },
  snare: { source: synth.studio(), midi_note: 38 }
}) -> master @ -6dB

bus band = [fx.comp(threshold_db = -30dB, ratio = 6.0, sidechain = beat_t)] -> master @ -2dB
bus echo = [fx.reverb()] -> master @ -3dB

automate lead_t.send.echo in b: -12dB -> -3dB linear
automate low_t.gain_db in b: -9dB -> -3dB linear
"#;

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

fn render_narrowed(
    source: &CompiledWorkspace,
    request: &RenderRequest,
) -> (SessionTopology, RenderOutput) {
    let mut ws = source.clone();
    let topology = request.narrow(&mut ws).unwrap();
    let mut prepared =
        PreparedRender::prepare(&ws, topology.clone(), &PrepareOptions::default()).unwrap();
    (topology, prepared.render(request).unwrap())
}

fn track_ids(topology: &SessionTopology) -> Vec<&str> {
    topology
        .tracks
        .iter()
        .map(|t| t.track_id.as_str())
        .collect()
}

fn bus_ids(topology: &SessionTopology) -> Vec<&str> {
    let mut ids: Vec<_> = topology.buses.iter().map(|b| b.bus_id.as_str()).collect();
    ids.sort_unstable();
    ids
}

#[test]
fn a_capture_preview_prepares_only_what_feeds_its_stems_and_changes_none() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), "ensemble.mz", ENSEMBLE);
    let request = |stems: &[&str], buses: &[&str]| {
        RenderRequest::section("b", SectionMode::Preview)
            .stems(Selection::Only(ids(stems)))
            .buses(Selection::Only(ids(buses)))
            .stem_cache(StemCaching::Off)
    };
    let whole = prepare(&ws)
        .render(&request(&["lead_t", "beat_t"], &["band"]))
        .unwrap();

    let stems = request(&["lead_t"], &[]).only(RenderOnly::Captures);
    let (topology, output) = render_narrowed(&ws, &stems);
    assert_eq!(track_ids(&topology), ["lead_t"]);
    assert!(topology.buses.is_empty(), "{:?}", bus_ids(&topology));
    assert!(peak(&output.stems["lead_t"].0) > 1e-3);
    assert_eq!(output.stems["lead_t"], whole.stems["lead_t"]);

    // A kit track needs its pads; the bus needs its members and its key.
    let (topology, output) =
        render_narrowed(&ws, &request(&["beat_t"], &[]).only(RenderOnly::Captures));
    assert_eq!(
        track_ids(&topology),
        ["beat_t.kick", "beat_t.snare", "beat_t"]
    );
    assert_eq!(output.stems["beat_t"], whole.stems["beat_t"]);
    let (topology, output) =
        render_narrowed(&ws, &request(&[], &["band"]).only(RenderOnly::Captures));
    assert!(!track_ids(&topology).contains(&"low_t"));
    assert_eq!(bus_ids(&topology), ["band"]);
    assert_eq!(output.buses["band"], whole.buses["band"]);
}

#[test]
fn a_mix_of_named_tracks_keeps_their_buses_sends_and_sidechain_keys() {
    let dir = tempfile::tempdir().unwrap();
    let ws = compile(dir.path(), "ensemble.mz", ENSEMBLE);
    let of = |names: &[&str], ws: &CompiledWorkspace| {
        let request = RenderRequest::full()
            .only(RenderOnly::Tracks(ids(names)))
            .buses(Selection::All)
            .stem_cache(StemCaching::Off);
        render_narrowed(ws, &request)
    };
    let (topology, lead) = of(&["lead_t"], &ws);
    // The drums key the band's compressor; nothing else is prepared.
    assert_eq!(
        track_ids(&topology),
        ["lead_t", "beat_t.kick", "beat_t.snare", "beat_t"]
    );
    assert_eq!(bus_ids(&topology), ["band", "echo", "master"]);
    assert!(
        topology
            .automations
            .iter()
            .all(|a| { topology.devices.iter().any(|d| d.node_id == a.target_node) })
    );

    // The same piece with the other sources silent in the mix: the pad and
    // the bass gone, the drums only feeding the sidechain.
    let muted = ENSEMBLE
        .replace("track low_t = low", "track low_t = silent")
        .replace("track pad_t = pad", "track pad_t = silent")
        .replace("sends: { echo: -12dB }", "sends: {}")
        .replace(
            "}) -> master @ -6dB",
            "}) -> key @ -6dB\nbus key = [] -> master @ -200dB",
        )
        .replace(
            "track lead_t",
            "part silent : Poly { score { | r:w | r:w | r:w | r:w | r:w | } }\ntrack lead_t",
        );
    let expected = prepare(&compile(dir.path(), "muted.mz", &muted))
        .render(&RenderRequest::full().stem_cache(StemCaching::Off))
        .unwrap();
    let frames = lead.master.0.len().min(expected.master.0.len());
    let off = (0..frames)
        .map(|i| (lead.master.0[i] - expected.master.0[i]).abs())
        .fold(0.0_f32, f32::max);
    assert!(peak(&lead.master.0) > 1e-3 && peak(&lead.buses["echo"].0) > 1e-4);
    assert!(off < 1e-5, "differs from the muted mix by {off}");

    // Without the key the lead would not be ducked.
    let dry = ENSEMBLE.replace(", sidechain = beat_t", "");
    let (_, dry) = of(&["lead_t"], &compile(dir.path(), "dry.mz", &dry));
    assert_ne!(dry.master.0, lead.master.0);

    // One pad of a kit plays through the kit's own chain, alone.
    let (topology, kick) = of(&["beat_t.kick"], &ws);
    assert_eq!(track_ids(&topology), ["beat_t.kick", "beat_t"]);
    assert_eq!(bus_ids(&topology), ["echo", "master"]);
    assert!(peak(&kick.master.0) > 1e-3);
}

#[test]
fn narrowing_to_an_unknown_track_names_the_ones_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let mut ws = compile(dir.path(), "ensemble.mz", ENSEMBLE);
    let error = RenderRequest::full()
        .only(RenderOnly::Tracks(ids(&["band"])))
        .narrow(&mut ws)
        .unwrap_err();
    assert!(
        matches!(&error, RenderError::UnknownCapture { kind: "track", name, .. } if name == "band"),
        "{error}"
    );
}
