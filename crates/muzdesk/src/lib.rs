//! Native GPU studio companion (`mz desk`): live audio synthesis engine (`cpal`
//! + `NullSink` + `rtrb` + `PcmRingCursors`), `FormSpine` arrangement timeline,
//! interactive `muz-sketch` harmonic roll, signal-flow/channel-strip mixer dock,
//! level-matched A/B/X comparator, `.muzdesk` collaboration & CST/source inspector,
//! `muz-kb` virtual keyboard strip, and deterministic headless `--check-render` /
//! `--check-engine`.

pub mod clock;
pub mod collab_view;
pub mod engine;
pub mod headless;
pub mod keys;
pub mod lanes_view;
pub mod library;
pub mod mix;
pub mod mixer_view;
pub mod noodle;
pub mod player;
pub mod scenes;
pub mod sketch_view;
pub mod state;
pub mod switcher_view;
pub mod theme;
pub mod view;
pub mod watcher;

pub use headless::{
    EngineCheckReport, RenderBackend, RenderReport, count_dev_snd_fds, render_check_png,
    run_check_engine,
};
pub use state::{
    AbxSide, AbxState, ChangeCard, DeskLaunchOptions, DeskLayout, DeskPanels, DeskState, DockMode,
    RailTab, SourceTab,
};

use anyhow::Result;
use std::path::Path;

/// Entry point invoked by `mz desk`.
///
/// - When `opts.check_render_out` is `Some`, renders headlessly into an offscreen
///   `wgpu` texture and writes the PNG (never opening a desktop window or audio device).
/// - When `opts.check_engine` is `true`, runs the headless `NullSink` live audio
///   verification suite (never opening a window or `/dev/snd`).
/// - Otherwise launches the interactive `rune` desktop window with `App::init` injecting
///   the resolved project state, live `DeskAudioEngine`, and debounced file watcher.
pub fn run_desk(opts: DeskLaunchOptions) -> Result<Option<RenderReport>> {
    if opts.check_engine {
        let _ = run_check_engine(&opts)?;
        return Ok(None);
    }

    let silent = opts.silent || opts.check_render_out.is_some();
    let state = DeskState::load_default_or_path(opts.project_path.as_deref().map(Path::new), silent);

    if opts.check_render_out.is_some() {
        let report = render_check_png(&state, &opts)?;
        return Ok(Some(report));
    }

    let (w, h) = opts.viewport;
    let init_state = state;
    let spec = rune::AppSpec::<DeskState> {
        setup: Some(state::setup),
        poll: Some(state::poll),
        on_key: Some(keys::on_key),
        families: ("Inter", "ui-monospace, Inter"),
        scenes: scenes::SCENES,
        ..rune::AppSpec::new(
            "mz desk",
            (w as f32, h as f32),
            DeskState::default_init,
            view::desk_view,
        )
    };
    rune::App::new(spec)
        .init(move || init_state)
        .on_close(|s, _| s.shutdown())
        .on_quit(|s, _| s.shutdown())
        .run();
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_proto::SketchCoordinateSpace;

    fn read_png_dimensions_and_variance(path: &Path) -> (u32, u32, usize) {
        let file = std::fs::File::open(path).expect("open rendered PNG");
        let decoder = png::Decoder::new(std::io::BufReader::new(file));
        let mut reader = decoder.read_info().expect("decode PNG header");
        let mut buf = vec![0u8; reader.output_buffer_size().expect("png output buffer size")];
        let info = reader.next_frame(&mut buf).expect("decode PNG frame");
        let mut distinct = std::collections::HashSet::new();
        for chunk in buf[..info.buffer_size()].chunks_exact(4).step_by(37) {
            distinct.insert([chunk[0], chunk[1], chunk[2]]);
        }
        (info.width, info.height, distinct.len())
    }

    #[test]
    fn headless_check_render_produces_valid_1680x980_and_1280x800_pngs_across_scenes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DeskState::demo_session(true);

        for (w, h, scene_name) in [
            (1680u32, 980u32, "default"),
            (1280u32, 800u32, "default"),
            (1680u32, 980u32, "playing-meters"),
            (1680u32, 980u32, "mix-view"),
            (1680u32, 980u32, "signal-flow"),
            (1680u32, 980u32, "sketch-keys"),
            (1680u32, 980u32, "review-abx"),
            (1680u32, 980u32, "source-view"),
            (1680u32, 980u32, "switcher"),
        ] {
            let out = tmp.path().join(format!("{scene_name}_{w}x{h}.png"));
            let opts = DeskLaunchOptions::check_render(out.to_string_lossy(), w, h)
                .with_scene(scene_name);
            let report = render_check_png(&state, &opts).expect("headless render succeeds");
            assert_eq!(report.width, w);
            assert_eq!(report.height, h);
            assert!(
                report.instance_count > 100,
                "rich Rune UI instance tree rendered for {scene_name}"
            );

            let (pw, ph, colors) = read_png_dimensions_and_variance(&out);
            assert_eq!((pw, ph), (w, h));
            assert!(
                colors >= 20,
                "rendered PNG {scene_name} at {w}x{h} should contain rich studio UI detail (saw {colors} colors)"
            );
        }
        assert_eq!(count_dev_snd_fds(), 0);
    }

    #[test]
    fn desk_state_compiles_real_default_piece_and_transitions_cleanly() {
        let mut state = DeskState::demo_session(true);
        assert_eq!(state.topology.piece_name, "centrifuge");
        assert!(!state.timeline_clips.is_empty(), "real PartScore clips populated");
        assert!(!state.strips.is_empty(), "real mixer strips populated");
        assert!(!state.sketch.notes.is_empty(), "real SketchRoll notes populated");
        assert_eq!(state.active_meter().beats, 4);

        state.switch_abx(AbxSide::X);
        assert_eq!(state.abx.active, AbxSide::X);
        assert_eq!(state.abx.status_text(), "Blind X");
        state.toggle_abx_reveal();
        assert_eq!(state.abx.status_text(), "X = B");

        state.switch_sketch_space(SketchCoordinateSpace::ScaleDegree);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::ScaleDegree);
        state.switch_sketch_space(SketchCoordinateSpace::Chromatic);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::Chromatic);

        state.toggle_mute(1);
        assert!(state.strips[1].mute);
        assert!(state.topology.tracks[1].mute);
    }

    #[test]
    fn loads_muzdesk_toml_collaboration_records_from_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let notes_dir = tmp.path().join(".muzdesk/notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        let note = muz_proto::NoteRecord {
            ulid: "01TESTNOTE0001".into(),
            base_revision: 42,
            section: Some("verse#1".into()),
            span: None,
            part_id: Some("bass".into()),
            body: "Tighten bass attack on bar 3.".into(),
            attached_changes: Vec::new(),
        };
        std::fs::write(
            notes_dir.join("01TESTNOTE0001.toml"),
            toml::to_string_pretty(&note).unwrap(),
        )
        .unwrap();

        let state = DeskState::load_project_dir(tmp.path(), true);
        assert_eq!(state.notes.len(), 1);
        assert_eq!(state.notes[0].ulid, "01TESTNOTE0001");
        assert_eq!(state.notes[0].body, "Tighten bass attack on bar 3.");
    }

    #[test]
    fn check_engine_silent_end_to_end_with_zero_audio_hardware_fds() {
        let opts = DeskLaunchOptions::check_engine(None);
        let report = run_check_engine(&opts).expect("check-engine silent must pass");
        assert_eq!(report.piece_name, "centrifuge");
        assert!(report.frames_advanced >= 2048);
        assert!(report.master_peak > 1e-4);
        assert!(report.max_strip_peak > 1e-4);
        assert!(report.loop_wrapped);
        assert!(report.paused_noodle_peak > 1e-4);
        assert!(report.cas_revision_after >= 2);
        assert!(report.abx_switched);
        assert_eq!(report.snd_fd_count, 0);
    }

    #[test]
    fn param_staging_note_saving_and_noodle_capture_work() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let piece_file = tmp.path().join("centrifuge_band.mz");
        std::fs::write(&piece_file, engine::EMBEDDED_CENTRIFUGE).unwrap();
        let mut st = DeskState::load_project_dir(&piece_file, true);

        // Save note to disk
        st.note_draft = rune::TextEdit::new("Tighten snare ghost notes in verse#1");
        st.save_note();
        assert_eq!(st.notes.len(), 1);

        // Stage a param override
        let prev_changes = st.changes.len();
        let strip_idx = st
            .strips
            .iter()
            .position(|s| !s.params.is_empty())
            .expect("strip with params");
        st.set_strip_param_norm(strip_idx, 0, 0.75, true);
        assert_eq!(st.changes.len(), prev_changes + 1);
        assert_eq!(st.changes[0].lens_grade, muz_types::LensKind::Iso);

        // Noodle capture into sketch
        let prev_notes = st.sketch.notes.len();
        st.handle_kb_event(muz_kb::KeyboardEvent::NoteOn {
            pitch: 64,
            velocity: 100,
        });
        st.handle_kb_event(muz_kb::KeyboardEvent::NoteOff { pitch: 64 });
        assert_eq!(st.noodle.captured.len(), 1);
        st.capture_noodle_into_sketch();
        assert_eq!(st.sketch.notes.len(), prev_notes + 1);
    }

    #[test]
    fn bus_aware_mix_routing_wav_wv_bounces_and_key_shortcuts_work() {
        let mut st = DeskState::demo_session(true);

        // 1. Bus mute silences child tracks routed through band_bus
        let bus_idx = st
            .strips
            .iter()
            .position(|s| s.is_bus && s.id == "band_bus")
            .expect("band_bus strip");
        st.toggle_mute(bus_idx);
        let ov = mix::compute_live_mix_overrides(&st.topology, &st.strips);
        for tr in &st.topology.tracks {
            if tr.output_bus == "band_bus" {
                let out_node = tr.insert_nodes.last().copied().or(tr.instrument_node).unwrap();
                assert!(!ov[&out_node].audible, "track {} should be silenced by muted band_bus", tr.track_id);
            }
        }
        st.toggle_mute(bus_idx);

        // 2. Keyboard shortcuts: Keys dock arms QWERTY, Space still plays while armed, Ctrl+K toggles switcher
        assert!(!st.qwerty_armed, "QWERTY starts disarmed in Listen-first landing view");
        st.toggle_keys();
        assert!(st.panels.keys && st.qwerty_armed);
        assert!(!st.playing);
        let mut tx = rune::Tx::default();
        let space_ev = rune::KeyEvent {
            key: rune::Key::Text(" ".into()),
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &space_ev, &mut tx));
        assert!(st.playing);

        let ctrl_k = rune::KeyEvent {
            key: rune::Key::Command('k'),
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        };
        assert!(keys::on_key(&mut st, &ctrl_k, &mut tx));
        assert!(st.library.picker.is_some());
        let esc = rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &esc, &mut tx));
        assert!(st.library.picker.is_none());

        // 3. BounceClip loads both .wav and .wv from disk and computes LUFS
        let tmp = tempfile::tempdir().unwrap();
        let wav_p = tmp.path().join("a.wav");
        let wv_p = tmp.path().join("b.wv");
        let samples: Vec<f32> = (0..24_000)
            .map(|i| 0.3 * (std::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin())
            .collect();
        muz_kernels::write_wav_stereo(&wav_p, 48_000, &samples, &samples).unwrap();
        muz_kernels::write_wavpack_stereo(&wv_p, 48_000, &samples, &samples).unwrap();
        let ca = player::BounceClip::load_file("A", &wav_p).expect("load wav");
        let cb = player::BounceClip::load_file("B", &wv_p).expect("load wv");
        assert_eq!(ca.frames.len(), 24_000);
        assert_eq!(cb.frames.len(), 24_000);
        assert!(ca.integrated_lufs.is_some());
        assert!(cb.integrated_lufs.is_some());
    }

    fn minimal_piece_src(name: &str) -> String {
        format!(
            r#"piece {name}

meter 4/4
tempo 120bpm
key C major
form intro:2

harmony intro = | Cmaj7 | G7 |

part lead_part in intro : Poly {{
  score {{
    | c4:q e4:q g4:q c5:q | g4:h b4:h |
  }}
}}

track lead = lead_part -> synth.studio() -> master @ -2.0dB
"#
        )
    }

    #[test]
    fn recursive_library_scan_discovers_nested_projects_and_skips_ignored_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("muz2-projects");
        let elec_a = projects.join("electronic/pulse_study");
        let studio_b = projects.join("studio/quartet_sketch");
        let deep_c = projects.join("studio/series/etude_song");
        let skipped_git = projects.join(".git/hidden_piece");
        let skipped_target = projects.join("target/build_piece");
        let skipped_out = projects.join("electronic/out/render_piece");
        let skipped_rev = elec_a.join("revisions/v1");
        let examples = tmp.path().join("examples");

        for d in [
            &elec_a,
            &studio_b,
            &deep_c,
            &skipped_git,
            &skipped_target,
            &skipped_out,
            &skipped_rev,
            &examples,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }

        // Recognize spine.mz, piece.mz, AND song.mz
        std::fs::write(elec_a.join("spine.mz"), minimal_piece_src("pulse_study")).unwrap();
        std::fs::write(studio_b.join("piece.mz"), minimal_piece_src("quartet_sketch")).unwrap();
        std::fs::write(deep_c.join("song.mz"), minimal_piece_src("etude_song")).unwrap();
        std::fs::write(skipped_rev.join("spine.mz"), minimal_piece_src("pulse_v1")).unwrap();
        std::fs::write(skipped_git.join("spine.mz"), minimal_piece_src("git_ignored")).unwrap();
        std::fs::write(skipped_target.join("piece.mz"), minimal_piece_src("target_ignored")).unwrap();
        std::fs::write(skipped_out.join("song.mz"), minimal_piece_src("out_ignored")).unwrap();
        std::fs::write(examples.join("sample_etude.mz"), minimal_piece_src("sample_etude")).unwrap();

        let lib = library::LibraryState::scan_with_roots(
            Some(&projects),
            None,
            &library::DeskConfig::default(),
            None,
            Some(tmp.path()),
        );

        let names: Vec<(&str, &str)> = lib
            .entries
            .iter()
            .map(|e| (e.category.as_str(), e.name.as_str()))
            .collect();

        assert!(
            names.contains(&("projects/electronic", "pulse_study")),
            "expected projects/electronic/pulse_study in {names:?}"
        );
        assert!(
            names.contains(&("projects/studio", "quartet_sketch")),
            "expected projects/studio/quartet_sketch in {names:?}"
        );
        assert!(
            names.contains(&("projects/studio/series", "etude_song")),
            "expected projects/studio/series/etude_song in {names:?}"
        );
        assert!(
            names.contains(&("examples", "sample_etude")),
            "expected examples/sample_etude in {names:?}"
        );
        assert!(
            !names.iter().any(|(_, n)| n.contains("ignored") || *n == "v1"),
            "ignored dirs and revisions must not appear as top-level pieces: {names:?}"
        );

        let pulse = lib.entries.iter().find(|e| e.name == "pulse_study").unwrap();
        assert_eq!(pulse.revisions.len(), 1, "revisions/v1 discovered on piece entry");
    }

    #[test]
    fn launching_on_multi_piece_library_dir_loads_most_recent_piece_and_opens_library() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("muz2-projects");
        let older_piece = projects.join("electronic/older_track");
        let newer_piece = projects.join("studio/newer_track");
        std::fs::create_dir_all(&older_piece).unwrap();
        std::fs::create_dir_all(&newer_piece).unwrap();

        std::fs::write(older_piece.join("spine.mz"), minimal_piece_src("older_track")).unwrap();
        // Ensure distinct mtime across filesystems with coarse timestamp resolution
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(newer_piece.join("song.mz"), minimal_piece_src("newer_track")).unwrap();

        let st = DeskState::load_with_env(
            Some(&projects),
            true,
            &library::DeskConfig::default(),
            None,
            Some(tmp.path()),
        );

        assert_eq!(
            st.topology.piece_name, "newer_track",
            "launching on multi-piece library dir must load most recently modified nested piece, not centrifuge fallback"
        );
        assert!(
            st.library.drawer_open,
            "Library drawer opens cleanly when explicitly launched on a multi-piece library dir"
        );
        assert_eq!(st.library.primary_root_label.as_deref(), Some("muz2-projects"));
        assert!(!st.panels.any_open(), "studio drawers stay collapsed in Listen-first mode");

        // Launching with NO path argument prefers desk.toml default_library
        let cfg = library::DeskConfig {
            default_library: Some(projects.to_string_lossy().into_owned()),
            libraries: Vec::new(),
        };
        let st_cfg = DeskState::load_with_env(None, true, &cfg, None, Some(tmp.path()));
        assert_eq!(st_cfg.topology.piece_name, "newer_track");
        assert!(!st_cfg.library.drawer_open, "no-arg launch starts with Library drawer collapsed");

        // Launching with NO path argument and no desk.toml prefers $MUZ_LIBRARY
        let st_env = DeskState::load_with_env(
            None,
            true,
            &library::DeskConfig::default(),
            Some(&projects.to_string_lossy()),
            Some(tmp.path()),
        );
        assert_eq!(st_env.topology.piece_name, "newer_track");
    }

    #[test]
    fn progressive_disclosure_defaults_and_panel_shortcuts_work() {
        let mut st = DeskState::demo_session(true);

        // Default landing state is calm Listen-first mode: all drawers off!
        assert!(!st.panels.mix);
        assert!(!st.panels.sketch);
        assert!(!st.panels.keys);
        assert!(!st.panels.source);
        assert!(!st.panels.review);
        assert!(!st.library.drawer_open);
        assert!(!st.qwerty_armed);

        let mut tx = rune::Tx::default();
        let press_text = |st: &mut DeskState, ch: &str, tx: &mut rune::Tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Text(ch.into()),
                mods: rune::Mods::default(),
            };
            assert!(keys::on_key(st, &ev, tx), "key `{ch}` should be handled");
        };

        // 2 -> Mix
        press_text(&mut st, "2", &mut tx);
        assert!(st.panels.mix);

        // 3 -> Sketch
        press_text(&mut st, "3", &mut tx);
        assert!(st.panels.sketch);

        // 5 -> Source
        press_text(&mut st, "5", &mut tx);
        assert!(st.panels.source);
        assert!(!st.panels.review);

        // 6 -> Review (switches right rail cleanly from Source to Review)
        press_text(&mut st, "6", &mut tx);
        assert!(st.panels.review);
        assert!(!st.panels.source);

        // Ctrl+B -> Library sidebar
        let ctrl_b = rune::KeyEvent {
            key: rune::Key::Command('b'),
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        };
        assert!(keys::on_key(&mut st, &ctrl_b, &mut tx));
        assert!(st.library.drawer_open);

        // 1 -> Return to calm Listen-only mode (collapses all studio drawers)
        press_text(&mut st, "1", &mut tx);
        assert!(!st.panels.any_open());
        assert!(!st.qwerty_armed);

        // 4 -> Keys dock (opens Keys and arms QWERTY)
        press_text(&mut st, "4", &mut tx);
        assert!(st.panels.keys);
        assert!(st.qwerty_armed);

        // L / [ / ] / Home work cleanly when QWERTY is disarmed
        st.toggle_keys();
        assert!(!st.panels.keys && !st.qwerty_armed);
        let was_looping = st.looping;
        press_text(&mut st, "l", &mut tx);
        assert_eq!(st.looping, !was_looping);
        press_text(&mut st, "]", &mut tx);
        let after_next = st.playhead_tick();
        assert!(after_next.0 > 0);
        let home_ev = rune::KeyEvent {
            key: rune::Key::Home,
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &home_ev, &mut tx));
        assert_eq!(st.playhead_tick().0, 0);
    }
}
