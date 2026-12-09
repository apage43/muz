use muz_kernels::{SampleZoneKernel, SfzKernel, audio_info, audio_onsets, write_wav_stereo};
use muz_rt::{AudioBlock, AudioKernel, SnapshotBlob};
use muz_types::*;
use std::{
    fs,
    path::{Path, PathBuf},
};
const RATE: u32 = 8000;
fn chunk(w: &mut Vec<u8>, tag: &[u8; 4], bytes: &[u8]) {
    w.extend(tag);
    w.extend((bytes.len() as u32).to_le_bytes());
    w.extend(bytes);
    if bytes.len() % 2 == 1 {
        w.push(0)
    }
}
fn recording(p: &Path, bits: u16, data: &[u8], extensible: bool, loops: Option<(u32, u32)>) {
    let mut w = b"RIFF\0\0\0\0WAVE".to_vec();
    chunk(&mut w, b"JUNK", &[1, 2, 3]);
    let mut fmt = vec![];
    fmt.extend((if extensible { 0xfffeu16 } else { 1 }).to_le_bytes());
    fmt.extend(1u16.to_le_bytes());
    fmt.extend(RATE.to_le_bytes());
    fmt.extend((RATE * u32::from(bits / 8)).to_le_bytes());
    fmt.extend((bits / 8).to_le_bytes());
    fmt.extend(bits.to_le_bytes());
    if extensible {
        fmt.extend(22u16.to_le_bytes());
        fmt.extend(bits.to_le_bytes());
        fmt.extend(0u32.to_le_bytes());
        fmt.extend([1, 0, 0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113]);
    }
    chunk(&mut w, b"fmt ", &fmt);
    chunk(&mut w, b"data", data);
    if let Some((a, b)) = loops {
        let mut smpl = [0u8; 60];
        smpl[12..16].copy_from_slice(&69u32.to_le_bytes());
        smpl[28] = 1;
        smpl[44..48].copy_from_slice(&a.to_le_bytes());
        smpl[48..52].copy_from_slice(&b.to_le_bytes());
        chunk(&mut w, b"smpl", &smpl)
    }
    let len = w.len() as u32 - 8;
    w[4..8].copy_from_slice(&len.to_le_bytes());
    fs::write(p, w).unwrap();
}
fn on(key: f64, slot: u16) -> GestureKind {
    GestureKind::NoteOn {
        voice_slot: slot,
        tone_id: DefId(slot.into()),
        voicing_id: DefId(0),
        pitch_midi: key,
        velocity: 1.,
    }
}
fn off(slot: u16) -> GestureKind {
    GestureKind::NoteOff {
        voice_slot: slot,
        tone_id: DefId(slot.into()),
        release_velocity: 0.,
    }
}
fn cc(cc: u8, value: f32) -> GestureKind {
    GestureKind::ControlChange { cc, value }
}
fn render(
    k: &mut dyn AudioKernel,
    start: u64,
    n: usize,
    events: &[(u32, GestureKind)],
) -> Vec<f32> {
    let mut out = vec![0.; n];
    let events = events
        .iter()
        .map(|&(sample_offset, kind)| GestureEvent {
            sample_offset,
            kind,
        })
        .collect::<Vec<_>>();
    let _ = k.process(
        TransportSlice {
            start_tick: ScoreTick(0),
            end_tick: ScoreTick(0),
            start_frame: start,
            frames: n as u32,
        },
        &events,
        &mut AudioBlock {
            inputs: &[],
            outputs: &mut [&mut out],
            sidechain: &[],
            frames: n,
        },
    );
    out
}
fn snapshot(k: &dyn AudioKernel) -> Vec<u8> {
    let mut v = vec![0; k.snapshot_byte_len()];
    assert_eq!(k.write_snapshot(RATE, &mut v).unwrap(), v.len());
    v
}
fn energy(y: &[f32]) -> f32 {
    assert!(y.iter().all(|v| v.is_finite()));
    y.iter().map(|v| v * v).sum()
}
#[test]
fn padded_extensible_pcm_and_embedded_loop() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("sample.wav");
    recording(&p, 24, &[0, 0, 64, 0], true, None);
    let info = audio_info(&p).unwrap();
    assert_eq!((info.frames, info.channels, info.sample_rate), (1, 1, RATE));
    assert_eq!(info.duration_s, 1. / RATE as f64);
    assert!((info.peak_db + 6.0206).abs() < 1e-4);
    assert_eq!(info.peak_db, info.rms_db);
    recording(&p, 8, &[128, 160, 192, 255], false, Some((1, 2)));
    let mut kernel = SfzKernel::from_text(
        NodeId(0),
        RATE,
        "<region> sample=sample.wav pitch_keycenter=sample",
        d.path(),
    )
    .unwrap();
    assert_eq!(
        render(&mut kernel, 0, 7, &[(0, on(69., 0))]),
        [0., 0.25, 0.5, 0.25, 0.5, 0.25, 0.5]
    );
    for (bits, data) in [(16, vec![0, 64]), (32, vec![0, 0, 0, 64])] {
        recording(&p, bits, &data, false, None);
        assert!((audio_info(&p).unwrap().peak_db + 6.0206).abs() < 1e-4)
    }
}
#[test]
fn includes_controls_curve_overrides_and_cycle() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("main.sfz");
    fs::create_dir(d.path().join("audio")).unwrap();
    recording(&d.path().join("audio/s.wav"), 8, &[192; 40], false, None);
    fs::write(&p,"#define $KEY c4\n<control> default_path=audio/ set_cc7=127 set_cc1=64 label_cc1=Layer gain\n#include \"map.inc\"\n<curve> curve_index=12 v000=0 v064=0.25 v127=1").unwrap();
    let mut opts = SfzProgramOptions::default();
    opts.defines.insert("KEY".into(), "bb3".into());
    opts.source_overlays.insert(
        "audio/map.inc".into(),
        "<master> KEY=$KEY amplitude_oncc1=100 amplitude_curvecc1=12 <region> sample=s.wav".into(),
    );
    let mut k = SfzKernel::from_path_with_options(NodeId(0), RATE, &p, Some(&opts)).unwrap();
    assert_eq!(k.controller_label(1), Some("Layer gain"));
    let y = render(
        &mut k,
        0,
        6,
        &[(0, on(60., 0)), (2, on(58., 1)), (4, cc(1, 1.))],
    );
    assert_eq!(y, [0., 0., 0.125, 0.125, 0.5, 0.5]);
    fs::write(&p, "#include \"main.sfz\"").unwrap();
    assert!(SfzKernel::from_path(NodeId(0), RATE, &p).is_err());
}
#[test]
fn switches_cc_fades_choke_and_release_decay() {
    let d = tempfile::tempdir().unwrap();
    recording(&d.path().join("n.wav"), 8, &[192; 8], false, None);
    let p = d.path().join("map.sfz");
    fs::write(&p,"<control> set_cc7=127 <global> sample=n.wav loop_mode=loop_continuous sw_lokey=12 sw_hikey=14 sw_default=12 amp_veltrack=0
 <group> key=60 sw_last=13 locc4=32 hicc4=96 off_by=2 off_time=0.001 off_mode=fast xf_cccurve=gain
 <region> xfin_locc4=32 xfin_hicc4=64 xfout_locc4=64 xfout_hicc4=96
 <group> key=62 group=2 <region> end=-1
 <group> key=64 <region> trigger=release_key rt_decay=20").unwrap();
    let mut k = SfzKernel::from_path(NodeId(0), RATE, &p).unwrap();
    let y = render(
        &mut k,
        0,
        24,
        &[
            (0, cc(4, 48. / 127.)),
            (0, on(60., 0)),
            (1, GestureKind::Keyswitch { key: 13 }),
            (1, cc(4, 0.)),
            (1, on(60., 1)),
            (2, cc(4, 48. / 127.)),
            (2, on(60., 2)),
            (4, cc(4, 64. / 127.)),
            (6, cc(4, 88. / 127.)),
            (8, on(62., 3)),
        ],
    );
    assert_eq!(&y[..8], &[0., 0., 0.25, 0.25, 0.5, 0.5, 0.125, 0.125]);
    assert_eq!(y[23], 0.);
    render(&mut k, 24, RATE as usize, &[(0, on(64., 0))]);
    let y = render(&mut k, 8024, 3, &[(0, off(0))]);
    assert!((y[0] - 0.05).abs() < 1e-6);
}
#[test]
fn filter_eq_and_modulation_snapshot() {
    let d = tempfile::tempdir().unwrap();
    let audio: Vec<_> = (0..55)
        .map(|i| if i % 3 == 0 { 1. } else { -0.25 })
        .collect();
    write_wav_stereo(&d.path().join("n.wav"), RATE, &audio, &audio).unwrap();
    let program = "<region> sample=n.wav loop_mode=loop_continuous cutoff=1200 fil_type=lpf_6p resonance=2 cutoff_oncc1=1200 eq1_freq=550 eq1_bw=1 eq1_gain=5 pitcheg_attack=0.01 pitcheg_depth=50 fileg_depth=700 fileg_attack=0.01 lfo01_freq=3 lfo01_pitch=45 ampeg_release=0.03";
    let mut k = SfzKernel::from_text(NodeId(0), RATE, program, d.path()).unwrap();
    let y = render(&mut k, 0, 24, &[(0, on(60., 0))]);
    assert!(y[0].abs() < 0.01 && energy(&y) > 0.01);
    let state = snapshot(&k);
    let events = [
        (0, cc(1, 0.8)),
        (4, GestureKind::PitchBend { semitones: 2. }),
        (8, off(0)),
    ];
    let y = render(&mut k, 24, 90, &events);
    k.reset(RATE);
    k.read_snapshot(RATE, &state).unwrap();
    assert_eq!(y, render(&mut k, 24, 90, &events));
}
#[test]
fn zone_pitch_reverse_choke_and_warp() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("s.wav");
    let a: Vec<_> = (0..1024).map(|i| i as f32 / 1024.).collect();
    write_wav_stereo(&p, RATE, &a, &a).unwrap();
    let z = SampleZoneSpec {
        path: p.to_str().unwrap().into(),
        root_midi: 60.5,
        offset_s: 0.01,
        end_s: Some(0.1),
        reverse: true,
        one_shot: true,
        choke_group: Some(1),
        ..Default::default()
    };
    let mute = SampleZoneSpec {
        lokey: 61,
        hikey: 61,
        gain_db: -120.,
        ..z.clone()
    };
    let mut k = SampleZoneKernel::new(
        NodeId(2),
        RATE,
        vec![
            SampleZoneSpec {
                hikey: 60,
                ..z.clone()
            },
            mute,
        ],
    )
    .unwrap();
    let y = render(
        &mut k,
        0,
        120,
        &[(0, on(59.5, 0)), (35, off(0)), (60, on(61., 1))],
    );
    let expected = (799. - 32. * 2f32.powf(-1. / 12.)) / 1024.;
    assert!((y[32] - expected).abs() < 1e-5);
    assert!(y[59] > 0.5 && y[118] < 1e-5);
    for mode in [WarpMode::BeatsWsola, WarpMode::Spectral, WarpMode::None] {
        let mut k = SampleZoneKernel::new(
            NodeId(3),
            RATE,
            vec![SampleZoneSpec {
                stretch: 2.,
                warp: mode,
                root_midi: 60.,
                reverse: false,
                ..z.clone()
            }],
        )
        .unwrap();
        let y = render(&mut k, 0, 900, &[(0, on(60., 0))]);
        assert!(energy(&y[750..850]) > 1.);
        let s = snapshot(&k);
        let y = render(&mut k, 900, 600, &[]);
        k.reset(RATE);
        k.read_snapshot(RATE, &s).unwrap();
        assert_eq!(y, render(&mut k, 900, 600, &[]));
        assert!(y[550..].iter().all(|v| *v == 0.));
    }
    let mut k = SampleZoneKernel::new(
        NodeId(4),
        RATE,
        vec![SampleZoneSpec {
            song_seconds: Some(1.),
            reverse: false,
            ..z
        }],
    )
    .unwrap();
    assert_eq!(render(&mut k, 7999, 3, &[]), [0., a[80], a[81]]);
}
#[test]
fn percussion_spectral_flux() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("hits.wav");
    let mut a = vec![0.; 8000];
    for start in [800, 2800, 6000] {
        for i in 0..200 {
            a[start + i] = (i as f32 * 1.3).sin() * (-0.03 * i as f32).exp();
        }
    }
    write_wav_stereo(&p, RATE, &a, &a).unwrap();
    assert_eq!(audio_info(&p).unwrap().channels, 2);
    let times = audio_onsets(&p, 0.3, 0.1).unwrap();
    assert_eq!(times.len(), 3, "{times:?}");
    for (t, expected) in times.iter().zip([0.1, 0.35, 0.75]) {
        assert!((t - expected).abs() < 0.065)
    }
}
fn files(root: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            files(&p, ext, out)
        } else if p.extension().is_some_and(|s| s.eq_ignore_ascii_case(ext)) {
            out.push(p)
        }
    }
}
/// Reads the sample packs installed on this machine, so it runs only when asked for:
/// `cargo test -p muz-kernels --test parity_sfz_sampler -- --ignored`. Every installed pack
/// must render, and at least one must be installed.
#[test]
#[ignore = "machine-dependent: renders the packs installed under $XDG_DATA_HOME/mz/packs"]
fn installed_programs_render() {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap();
    let mut rendered = 0;
    for (pack, preferred, switch, pitch) in [
        ("sonatina", "Viola Solo Pizzicato.sfz", 0, 60),
        ("virtuosity-drums", "03-kick-mic.sfz", 0, 36),
        ("unreal", "Legacy.sfz", 25, 60),
        ("karoryfer", "", 0, 48),
    ] {
        let root = data.join("mz/packs").join(pack);
        if !root.is_dir() {
            continue;
        }
        let mut programs = vec![];
        files(&root, "sfz", &mut programs);
        programs.sort();
        let path = if let Some(p) = programs
            .iter()
            .find(|p| p.file_name().is_some_and(|s| s == preferred))
            .or(programs.first())
        {
            p.clone()
        } else if pack == "karoryfer" {
            let mut waves = vec![];
            files(&root, "wav", &mut waves);
            assert!(!waves.is_empty(), "{pack} is installed with no samples");
            waves.sort();
            waves[0].parent().unwrap().into()
        } else {
            panic!("{pack} is installed with no .sfz program");
        };
        let mut k =
            SfzKernel::load(NodeId(1), RATE, &path).unwrap_or_else(|e| panic!("{pack}: {e}"));
        let mut sum = 0.;
        for key in [pitch, 36, 38, 48, 60, 72] {
            let y = render(
                &mut k,
                0,
                4096,
                &[
                    (0, GestureKind::Keyswitch { key: switch }),
                    (0, on(key.into(), 0)),
                ],
            );
            sum += energy(&y);
            if sum > 0. {
                break;
            }
        }
        assert!(sum > 0., "{pack}");
        rendered += 1;
    }
    assert!(
        rendered > 0,
        "no sample pack is installed under {}",
        data.join("mz/packs").display()
    );
}

#[test]
fn independent_sequence_groups_and_controller_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    recording(&base.join("a.wav"), 8, &[160; 3], false, None);
    recording(&base.join("b.wav"), 8, &[192; 3], false, None);
    let program="<control> set_cc7=127 <global> amp_veltrack=0 seq_length=2
 <group> lokey=60 hikey=61 hicc1=63 <region> seq_position=1 sample=a.wav <region> seq_position=2 sample=b.wav
 <group> key=62 on_locc2=20 <region> seq_position=1 sample=b.wav <region> seq_position=2 sample=a.wav";
    let mut k =
        SfzKernel::from_text_with_options(NodeId(0), RATE, program, base, &Default::default())
            .unwrap();
    for (kind, expected) in [
        (on(60., 1), 0.25),
        (on(61., 2), 0.5),
        (cc(1, 1.), 0.),
        (on(60., 4), 0.),
        (cc(1, 0.), 0.),
        (on(61., 2), 0.25),
        (cc(2, 0.4), 0.5),
        (cc(2, 0.4), 0.),
        (cc(2, 0.5), 0.5),
    ] {
        let y = render(&mut k, 0, 3, &[(0, kind)]);
        assert_eq!(y, vec![expected; 3]);
    }
}

#[test]
fn polyphony_glide_expression_and_sustained_slot_reuse() {
    let d = tempfile::tempdir().unwrap();
    recording(&d.path().join("n.wav"), 8, &[160; 8], false, None);
    let mut k = SfzKernel::from_text(
        NodeId(0),
        RATE,
        "<region> sample=n.wav loop_mode=loop_continuous ampeg_release=0",
        d.path(),
    )
    .unwrap();
    let events = (0..256).map(|i| (0, on(60., i))).collect::<Vec<_>>();
    assert_eq!(render(&mut k, 0, 1, &events), [64.]);
    k.reset(RATE);
    let events = [
        (0, on(60., 2000)),
        (
            1,
            GestureKind::NoteGlide {
                voice_slot: 2000,
                voicing_id: DefId(0),
                tone_id: DefId(9000),
                predecessor_tone_id: DefId(2000),
                target_pitch_midi: 67.,
                glide_frames: 16,
                velocity: 1.,
            },
        ),
        (2, cc(64, 1.)),
        (
            3,
            GestureKind::NoteOff {
                voice_slot: 2000,
                tone_id: DefId(9000),
                release_velocity: 0.,
            },
        ),
        (4, on(60., 2000)),
        (
            5,
            GestureKind::VoiceExpression {
                voice_slot: 2000,
                param: ParamIdx(4),
                value: 0.5,
            },
        ),
        (8, cc(64, 0.)),
    ];
    let y = render(&mut k, 0, 14, &events);
    assert_eq!((y[1], y[4], y[6], y[13]), (0.25, 0.5, 0.375, 0.125));
}

#[test]
fn prepared_warps_preserve_stereo_tone_pitch() {
    let tone = (0..4096)
        .map(|i| {
            let x = (std::f32::consts::TAU * 250. * i as f32 / RATE as f32).sin();
            [x, -x]
        })
        .collect::<Vec<_>>();
    for warp in [
        muz_kernels::warp::wsola_stretch,
        muz_kernels::warp::spectral_stretch,
    ] {
        let y = warp(&tone, RATE.into(), 1.5);
        assert_eq!(y.len(), 6144);
        let body = &y[1024..5120];
        let crossings = body
            .windows(2)
            .filter(|p| p[0][0] <= 0. && p[1][0] > 0.)
            .count();
        assert!((126..=130).contains(&crossings), "{crossings}");
        assert!(body.iter().all(|p| (p[0] + p[1]).abs() < 1e-4));
    }
}

#[test]
fn stereo_flac_levels() {
    // Four signed stereo PCM frames (+0.5, -0.5) encoded as a lossless constant subframe pair.
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("s.flac");
    fs::write(
        &p,
        [
            102, 76, 97, 67, 128, 0, 0, 34, 16, 0, 16, 0, 0, 0, 0, 0, 0, 0, 1, 244, 2, 240, 0, 0,
            0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 248, 100, 24, 0, 3, 72, 3,
            0, 5, 84, 12, 0, 31, 240, 228, 238,
        ],
    )
    .unwrap();
    let info = audio_info(&p).unwrap();
    assert_eq!((info.channels, info.frames, info.sample_rate), (2, 4, RATE));
    assert!((info.peak_db + 6.0206).abs() < 1e-4);
    assert_eq!(info.peak_db, info.rms_db);
}
