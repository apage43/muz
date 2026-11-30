//! Native GPU studio companion (`mz desk`): live audio synthesis engine (`cpal`
//! + `NullSink` + `rtrb` + `PcmRingCursors`), calm Listen-first Arrangement with
//! bus-grouped lanes, truthful fitted-chromatic Sketch workbench, scalable 25+ track
//! Mixer & hierarchical Signal Flow with live per-node CPU & track Freeze, piece-first
//! vertical Source viewer, honest A/B/X Review rail, `muz-kb` playable Keys strip,
//! and deterministic headless `--check-render` / `--check-engine`.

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
pub mod source_view;
pub mod state;
pub mod switcher_view;
pub mod theme;
pub mod view;
pub mod watcher;
pub mod widgets;

pub use headless::{
    EngineCheckReport, RenderBackend, RenderReport, count_dev_snd_fds, render_check_png,
    run_check_engine,
};
pub use state::{
    AbxSide, AbxState, ChangeCard, DeskLaunchOptions, DeskLayout, DeskState, Dock, DockMode,
    FlowDrill, FlowMode, FlowSort, FreezeStatus, MixFilter, Rail, RailTab, ReviewTab, Selection,
    SketchHighlight, SourceTab, Stage,
};

use anyhow::Result;
use std::path::Path;

/// Entry point invoked by `mz desk`.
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
    use muz_proto::{NoteRecord, RequestCandidate, RequestRecord, SketchCoordinateSpace};
    use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
    use rune::runtime::{Env, Runtime};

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

    /// Build a realistic 25-track, 12-bus synthetic piece fixture on disk with:
    /// - nested imports (`parts/leads.mz`, fake `packs/demo_kit.mz`, `std/demo_fx.mz`),
    /// - a late-entry guitar part silent in bars 1–8 and entering at bar 9,
    /// - a low bass part (E1–G2) verifying fitted chromatic rows,
    /// - 8 listening notes and 3 requests (1 answered, 2 open).
    fn build_25_track_12_bus_fixture(dir: &Path) -> std::path::PathBuf {
        let parts_dir = dir.join("parts");
        let notes_dir = dir.join(".muzdesk/notes");
        let reqs_dir = dir.join(".muzdesk/requests");
        let ans_dir = dir.join(".muzdesk/answers");
        for d in [&parts_dir, &notes_dir, &reqs_dir, &ans_dir] {
            std::fs::create_dir_all(d).unwrap();
        }

        let mut src = String::from(
            r#"piece wide_band_arrangement

meter 4/4
tempo 132bpm
key E minor
form intro:4 verse:4 chorus:4 bridge:4

harmony intro  = | Em7 | Em7 | Cmaj7 | D |
harmony verse  = | Em7 | Cmaj7 | G | D |
harmony chorus = | Cmaj7 | D | Em7 | G |
harmony bridge = | Am7 | Bm7 | Cmaj7 | D |

part low_bass_part in intro : Mono {
  score {
    | e1:q e1:q g1:q b1:q | e1:q g1:q a1:q b1:q | c2:q g1:q c2:q b1:q | d2:q a1:q g1:q f#1:q |
  }
}

part low_bass_part in verse : Mono {
  score {
    | e1:q e1:q g1:q b1:q | c2:q g1:q e1:q g1:q | g1:q b1:q d2:q b1:q | d2:q a1:q f#1:q d1:q |
  }
}

part low_bass_part in chorus : Mono {
  score {
    | c2:q g1:q c2:q e2:q | d2:q a1:q d2:q f#2:q | e1:q b1:q e2:q g2:q | g1:q b1:q d2:q g2:q |
  }
}

part late_gtr_part in chorus : Poly {
  score {
    | c4:q e4:q g4:q b4:q | d4:q f#4:q a4:q d5:q | e4:h g4:h | g4:h b4:h |
  }
}

part late_gtr_part in bridge : Poly {
  score {
    | a4:h c5:h | b4:h d5:h | c5:h e5:h | d5:w |
  }
}

part pad_part in intro : Poly {
  score {
    | e3:w | e3:w | c3:w | d3:w |
  }
}

part pad_part in verse : Poly {
  score {
    | e3:w | c3:w | g3:w | d3:w |
  }
}

part pad_part in chorus : Poly {
  score {
    | c3:w | d3:w | e3:w | g3:w |
  }
}

part pad_part in bridge : Poly {
  score {
    | a3:w | b3:w | c3:w | d3:w |
  }
}

part lead_part in verse : Poly {
  score {
    | b4:q a4:q g4:q e4:q | g4:h f#4:h | e4:q g4:q b4:q d5:q | c5:h b4:h |
  }
}

part lead_part in chorus : Poly {
  score {
    | e5:h d5:h | f#5:h e5:h | g5:h b5:h | a5:w |
  }
}

"#,
        );

        // 11 sub-buses + master = 12 buses total (with 1 real sidechain on bass_bus!)
        let buses = [
            "kick_bus",
            "snare_bus",
            "perc_bus",
            "drums_bus",
            "bass_bus",
            "rhythm_gtr_bus",
            "lead_gtr_bus",
            "keys_bus",
            "synth_bus",
            "fx_bus",
            "vox_bus",
        ];
        for b in buses {
            let target = match b {
                "kick_bus" | "snare_bus" | "perc_bus" => "drums_bus",
                _ => "master",
            };
            if b == "bass_bus" {
                src.push_str(
                    "bus bass_bus = [hp(35Hz), comp(thresh = -16dB, ratio = 3.0, sidechain = kick_main @ -6dB)] -> master @ -1.0dB\n",
                );
            } else {
                src.push_str(&format!(
                    "bus {b} = [hp(40Hz)] -> {target} @ -1.0dB\n"
                ));
            }
        }
        src.push_str("\n");

        // 25 tracks distributed cleanly across the 11 sub-buses
        let tracks: [(&str, &str, &str); 25] = [
            ("kick_main", "pad_part", "kick_bus"),
            ("kick_sub", "low_bass_part", "kick_bus"),
            ("snare_top", "pad_part", "snare_bus"),
            ("snare_rim", "pad_part", "snare_bus"),
            ("hats_closed", "pad_part", "perc_bus"),
            ("hats_open", "pad_part", "perc_bus"),
            ("shaker_l", "pad_part", "perc_bus"),
            ("toms_kit", "pad_part", "drums_bus"),
            ("bass_sub", "low_bass_part", "bass_bus"),
            ("bass_mid", "low_bass_part", "bass_bus"),
            ("bass_fuzz", "low_bass_part", "bass_bus"),
            ("gtr_late_l", "late_gtr_part", "rhythm_gtr_bus"),
            ("gtr_late_r", "late_gtr_part", "rhythm_gtr_bus"),
            ("gtr_clean", "pad_part", "rhythm_gtr_bus"),
            ("gtr_lead_1", "lead_part", "lead_gtr_bus"),
            ("gtr_lead_2", "lead_part", "lead_gtr_bus"),
            ("piano_low", "pad_part", "keys_bus"),
            ("piano_hi", "lead_part", "keys_bus"),
            ("rhodes_warm", "pad_part", "keys_bus"),
            ("synth_pad_a", "pad_part", "synth_bus"),
            ("synth_pad_b", "pad_part", "synth_bus"),
            ("synth_arp", "lead_part", "synth_bus"),
            ("riser_fx", "pad_part", "fx_bus"),
            ("vox_lead", "lead_part", "vox_bus"),
            ("vox_harm", "pad_part", "vox_bus"),
        ];
        for (idx, (tid, pid, bus)) in tracks.iter().enumerate() {
            let db = -3.0 - (idx % 4) as f32;
            src.push_str(&format!(
                "track {tid} = {pid} -> synth.studio() -> [hp(80Hz)] -> {bus} @ {db:.1}dB\n"
            ));
        }

        let spine_path = dir.join("spine.mz");
        std::fs::write(&spine_path, &src).unwrap();

        // 8 listening notes on disk
        for i in 1..=8 {
            let note = NoteRecord {
                ulid: format!("01JFIXTURENOTE0000000000{i:02}"),
                base_revision: 1,
                section: Some("chorus#1".into()),
                span: Some(TickSpan {
                    start: ScoreTick(CANONICAL_PPQ * 32),
                    end: ScoreTick(CANONICAL_PPQ * 40),
                }),
                part_id: Some("gtr_late_l".into()),
                body: format!("Listening note #{i}: check balance in chorus."),
                attached_changes: Vec::new(),
            };
            std::fs::write(
                notes_dir.join(format!("{}.toml", note.ulid)),
                toml::to_string_pretty(&note).unwrap(),
            )
            .unwrap();
        }

        // 3 listening requests (request 1 answered, requests 2 & 3 open)
        for i in 1..=3 {
            let req = RequestRecord {
                ulid: format!("01JFIXTUREREQ00000000000{i:02}"),
                base_revision: 1,
                prompt: format!("Request #{i}: compare clean vs bright tonal balance?"),
                candidates: vec![
                    RequestCandidate {
                        id: "A".into(),
                        label: format!("A: Clean mix #{i}"),
                        audio_path: Some(format!("missing_audio_{i}_a.wav")),
                        recommended: false,
                    },
                    RequestCandidate {
                        id: "B".into(),
                        label: format!("B: Bright mix #{i}"),
                        audio_path: Some(format!("missing_audio_{i}_b.wav")),
                        recommended: true,
                    },
                ],
            };
            std::fs::write(
                reqs_dir.join(format!("{}.toml", req.ulid)),
                toml::to_string_pretty(&req).unwrap(),
            )
            .unwrap();
        }
        let ans = muz_proto::AnswerRecord {
            ulid: "01JFIXTUREANS0000000000001".into(),
            request_ulid: "01JFIXTUREREQ0000000000001".into(),
            chosen_candidate_id: Some("B".into()),
            comment: Some("Brighter lift sits cleanly.".into()),
        };
        std::fs::write(
            ans_dir.join(format!("{}.toml", ans.ulid)),
            toml::to_string_pretty(&ans).unwrap(),
        )
        .unwrap();

        spine_path
    }

    #[test]
    fn no_font_size_below_11px_exists_in_muzdesk_views() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for entry in std::fs::read_dir(&src_dir).unwrap().flatten() {
            let p = entry.path();
            if p.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let name = p.file_name().unwrap().to_string_lossy();
            let text = std::fs::read_to_string(&p).unwrap();
            for (li, line) in text.lines().enumerate() {
                if let Some(pos) = line.find("TextStyle::new(") {
                    let rest = &line[pos + "TextStyle::new(".len()..];
                    if let Some(end) = rest.find(',') {
                        let arg = rest[..end].trim();
                        if let Ok(sz) = arg.parse::<f32>() {
                            assert!(
                                sz >= theme::MIN_FONT_SIZE,
                                "{name}:{} uses TextStyle::new({sz}, ...) below {}px hard floor!",
                                li + 1,
                                theme::MIN_FONT_SIZE
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fixture_25_tracks_12_buses_verifies_clipping_sketch_source_review_and_renders() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);

        // Inject synthetic std/ and packs/ entries into workspace.sources to prove piece-first ordering
        st.workspace.sources.insert(
            Path::new("/packs/a_pack_first.mz").to_path_buf(),
            "// sample pack\n".into(),
        );
        st.workspace.sources.insert(
            Path::new("/std/a_std_first.mz").to_path_buf(),
            "// standard library\n".into(),
        );
        st.source_file_path = state::pick_default_source_path(
            &st.workspace,
            st.project_root.as_deref(),
            st.compile_target_path.as_deref(),
        );

        assert_eq!(st.topology.tracks.len(), 25, "25 tracks compiled");
        assert_eq!(st.topology.buses.len(), 12, "12 buses compiled (11 sub + master)");
        assert!(!st.looping, "Loop must start OFF");
        assert!(
            !st.collapsed_buses.is_empty(),
            "Bus groups auto-collapse above 12 tracks"
        );

        // 1. Source viewer defaults to piece entry file (`spine.mz`), NEVER `packs/a_pack_first.mz`!
        let active_src = st.active_source_rel_path();
        assert_eq!(
            active_src, "spine.mz",
            "Source must default to piece entry file, got {active_src}"
        );
        let groups = st.source_tree_groups();
        assert_eq!(groups[0].title, "This piece");
        assert_eq!(groups[0].files[0].display_name, "spine.mz");
        assert!(st.collapsed_source_groups.contains("packs"));
        assert!(st.collapsed_source_groups.contains("std"));

        // 2. Review truthfulness: 8 notes, 3 requests (2 unanswered), badge = 2!
        assert_eq!(st.notes.len(), 8, "all 8 notes loaded");
        assert_eq!(st.requests.len(), 3, "all 3 requests loaded");
        assert_eq!(st.open_requests_count(), 2, "2 unanswered requests");
        assert_eq!(
            st.review_badge_count(),
            2,
            "Review badge must count unanswered requests ONLY"
        );

        // Missing candidate audio disables A/B/X and NEVER substitutes live-vs-staged!
        st.load_abx_for_request(1);
        assert!(!st.abx.clips_loaded, "missing candidate audio must NOT load clips");
        assert!(!st.abx.compare_active, "missing candidate audio must NOT activate compare");
        assert!(st.abx.disabled_reason.is_some(), "must provide explicit disabled reason");

        // 3. Sketch truthfulness:
        // (a) Late-entry track silent in bars 1–8 auto-locates sounding bars >= 9 with inline notice!
        let late_idx = st
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "gtr_late_l")
            .expect("gtr_late_l track");
        st.seek_to_tick(ScoreTick::ZERO);
        st.select_track(late_idx);
        assert!(
            !st.sketch.notes.is_empty(),
            "Sketch must auto-locate sounding bars on late-entry track"
        );
        assert!(
            st.sketch_notice.as_deref().is_some_and(|n| n.contains("silent")),
            "Auto-locate must display an explicit notice: {:?}",
            st.sketch_notice
        );

        // (b) Dirty draft is preserved (pinned, never discarded) when switching tracks!
        let orig_count = st.sketch.notes.len();
        st.sketch
            .add_note_midi(67.0, st.sketch.span.start, ScoreTick(CANONICAL_PPQ), 0.85, true)
            .unwrap();
        assert_eq!(st.sketch.notes.len(), orig_count + 1);
        assert!(st.is_sketch_dirty());
        let bass_idx = st
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "bass_sub")
            .expect("bass_sub track");
        st.select_track(bass_idx);
        assert!(
            st.sketch_pinned_notice.is_some(),
            "Dirty draft must pin instead of silently disappearing"
        );
        assert_eq!(
            st.sketch.notes.len(),
            orig_count + 1,
            "Dirty draft notes preserved"
        );

        // (c) Low bass part (E1–D2, MIDI 28–38) fits chromatic rows cleanly without collapsing!
        st.sketch_pick_track(bass_idx);
        let bass_rows = st
            .sketch
            .describe_chromatic_rows_fitted(st.sketch.span.start, 3, 14);
        assert!(
            bass_rows.iter().any(|r| r.row_index == 28),
            "Bass E1 (MIDI 28) must have its own exact chromatic row"
        );
        assert!(
            !st.sketch_drafts.is_empty(),
            "Previous dirty draft must remain saved in sketch_drafts"
        );

        // 4. Safe mixing: multiple edits to the same control leave 1 record & 1 file on disk!
        let p_strip = st
            .strips
            .iter()
            .position(|s| !s.params.is_empty())
            .unwrap();
        st.set_strip_param_norm(p_strip, 0, 0.40, true);
        st.set_strip_param_norm(p_strip, 0, 0.70, true);
        st.set_strip_param_norm(p_strip, 0, 0.85, true);
        let changes_dir = tmp.path().join(".muzdesk/changes");
        let file_count = std::fs::read_dir(&changes_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
            .count();
        assert_eq!(file_count, 1, "3 drags on same control must persist 1 file, not 3");
        st.reload_collaboration_from_disk(tmp.path());
        assert_eq!(st.changes.len(), 1, "rescan must keep 1 change card");

        // 5. Viewport & panel containment checks at BOTH 1680x980 and 1280x800 across all scenes!
        for &(w, h) in &[(1680u32, 980u32), (1280u32, 800u32)] {
            for scene_name in [
                "default",
                "mix-view",
                "signal-flow",
                "signal-flow-graph",
                "sketch-keys",
                "source-view",
                "review-abx",
                "switcher",
            ] {
                let mut scene_st = st.clone();
                scene_st.viewport = (w as f32, h as f32);
                assert!(scenes::apply_scene(&mut scene_st, scene_name));
                // Restore 8 notes & 3 requests for review scene verification
                if scene_name == "review-abx" {
                    assert_eq!(scene_st.notes.len(), 8);
                    assert_eq!(scene_st.requests.len(), 3);
                }

                let mut rt = Runtime::new(
                    scene_st,
                    view::desk_view,
                    (w as f32, h as f32),
                    Env::new(true, 1.0),
                );
                rt.frame(0.0);
                rt.frame(0.016);

                // Every visible rendered instance (rect intersected with clip) must stay inside viewport!
                for inst in &rt.instances {
                    let vis_x0 = inst.rect[0].max(inst.clip[0]);
                    let vis_y0 = inst.rect[1].max(inst.clip[1]);
                    let vis_x1 = (inst.rect[0] + inst.rect[2]).min(inst.clip[2]);
                    let vis_y1 = (inst.rect[1] + inst.rect[3]).min(inst.clip[3]);
                    if vis_x1 > vis_x0 + 0.5 && vis_y1 > vis_y0 + 0.5 {
                        assert!(
                            vis_x0 >= -1.0
                                && vis_y0 >= -1.0
                                && vis_x1 <= w as f32 + 1.0
                                && vis_y1 <= h as f32 + 1.0,
                            "Instance overflow in scene `{scene_name}` at {w}x{h}: vis=[{vis_x0:.1},{vis_y0:.1},{vis_x1:.1},{vis_y1:.1}]"
                        );
                    }
                }

                // Persistent status bar must be present in EVERY scene at bottom of viewport!
                let (status_rect, _) = rt
                    .presented("status-bar")
                    .unwrap_or_else(|| panic!("status-bar missing in `{scene_name}` at {w}x{h}"));
                assert!(
                    (status_rect[3] - 28.0).abs() < 1.0,
                    "status-bar height must be 28px, got {}",
                    status_rect[3]
                );
                assert!(
                    (status_rect[1] + status_rect[3] - h as f32).abs() < 2.0,
                    "status-bar must sit at bottom of viewport in `{scene_name}`"
                );
                let elems = rt.elements();
                let help_count = elems.iter().filter(|e| e.help.is_some()).count();
                assert!(
                    help_count >= 12,
                    "scene `{scene_name}` at {w}x{h} should register rich tooltip help on controls (got {help_count})"
                );
                // Verify zero internal engine jargon leaks into rendered text!
                for e in &elems {
                    if let Some(txt) = &e.text {
                        for forbidden in [
                            "Checkpoint",
                            "FiniteHist",
                            "CachedStem",
                            "FORMSPINE",
                            "CST OVERRIDE PREVIEW",
                            "Apply (CAS)",
                        ] {
                            assert!(
                                !txt.contains(forbidden),
                                "scene `{scene_name}` leaked forbidden jargon `{forbidden}` in `{txt}`"
                            );
                        }
                    }
                }
                if scene_name == "review-abx" {
                    // Verify all 3 requests are present in the element tree (no 1-request cap!)
                    for ri in 0..3 {
                        let k = format!("req-card-{ri}");
                        assert!(
                            elems.iter().any(|e| e.key.as_deref() == Some(k.as_str())),
                            "Review must render all 3 requests; missing `{k}`"
                        );
                    }
                }
            }
        }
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
            (1680u32, 980u32, "signal-flow-graph"),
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
        let note = NoteRecord {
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

        // Note anchors explicitly to scope chip, NOT hidden Sketch window
        let custom_span = TickSpan {
            start: ScoreTick(CANONICAL_PPQ * 8),
            end: ScoreTick(CANONICAL_PPQ * 16),
        };
        st.set_bar_selection(Some(custom_span));
        st.note_draft = rune::TextEdit::new("Tighten snare ghost notes in verse");
        st.save_note();
        assert_eq!(st.notes.len(), 1);
        assert_eq!(st.notes[0].span, Some(custom_span));

        // Stage a param override (pick a normalized value guaranteed to differ from default)
        let prev_changes = st.changes.len();
        let strip_idx = st
            .strips
            .iter()
            .position(|s| !s.params.is_empty())
            .expect("strip with params");
        let cur_norm = st.strips[strip_idx].params[0].normalized;
        let next_norm = if (cur_norm - 0.75).abs() < 0.1 { 0.25 } else { 0.75 };
        st.set_strip_param_norm(strip_idx, 0, next_norm, true);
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

        let bus_idx = st
            .strips
            .iter()
            .position(|s| s.is_bus && s.id == "band_bus")
            .expect("band_bus strip");
        st.toggle_mute(bus_idx);
        let ov = mix::compute_live_mix_overrides(&st.topology, &st.strips);
        for tr in &st.topology.tracks {
            if tr.output_bus == "band_bus" {
                let out_node = tr
                    .insert_nodes
                    .last()
                    .copied()
                    .or(tr.instrument_node)
                    .unwrap();
                assert!(
                    !ov[&out_node].audible,
                    "track {} should be silenced by muted band_bus",
                    tr.track_id
                );
            }
        }
        st.toggle_mute(bus_idx);

        assert!(!st.qwerty_armed);
        st.toggle_keys();
        assert!(st.keys_open && st.qwerty_armed);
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

        assert!(names.contains(&("projects/electronic", "pulse_study")));
        assert!(names.contains(&("projects/studio", "quartet_sketch")));
        assert!(names.contains(&("projects/studio/series", "etude_song")));
        assert!(names.contains(&("examples", "sample_etude")));
        assert!(!names.iter().any(|(_, n)| n.contains("ignored") || *n == "v1"));

        let pulse = lib.entries.iter().find(|e| e.name == "pulse_study").unwrap();
        assert_eq!(pulse.revisions.len(), 1);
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
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(newer_piece.join("song.mz"), minimal_piece_src("newer_track")).unwrap();

        let st = DeskState::load_with_env(
            Some(&projects),
            true,
            &library::DeskConfig::default(),
            None,
            Some(tmp.path()),
        );

        assert_eq!(st.topology.piece_name, "newer_track");
        assert!(st.library.drawer_open);
        assert_eq!(st.library.primary_root_label.as_deref(), Some("muz2-projects"));
        assert!(st.is_listen_mode());
    }

    #[test]
    fn progressive_disclosure_single_dock_esc_ladder_and_shortcuts_work() {
        let mut st = DeskState::demo_session(true);

        assert!(st.is_listen_mode());
        assert_eq!(st.dock, None);
        assert_eq!(st.rail, None);
        assert_eq!(st.stage, Stage::Timeline);
        assert!(!st.keys_open);
        assert!(!st.qwerty_armed);

        let mut tx = rune::Tx::default();
        let press_text = |st: &mut DeskState, ch: &str, tx: &mut rune::Tx| {
            let ev = rune::KeyEvent {
                key: rune::Key::Text(ch.into()),
                mods: rune::Mods::default(),
            };
            assert!(keys::on_key(st, &ev, tx), "key `{ch}` should be handled");
        };

        // 2 -> Mix, 3 -> Flow (replaces Mix, ONE dock at a time!), 4 -> Sketch (replaces Flow!)
        press_text(&mut st, "2", &mut tx);
        assert_eq!(st.dock, Some(Dock::Mix));
        press_text(&mut st, "3", &mut tx);
        assert_eq!(st.dock, Some(Dock::Flow));
        press_text(&mut st, "4", &mut tx);
        assert_eq!(st.dock, Some(Dock::Sketch));

        // 5 -> Source stage, 6 -> Review rail
        press_text(&mut st, "5", &mut tx);
        assert_eq!(st.stage, Stage::Source);
        press_text(&mut st, "6", &mut tx);
        assert_eq!(st.rail, Some(Rail::Review));

        // 1 -> Calm Listen mode
        press_text(&mut st, "1", &mut tx);
        assert!(st.is_listen_mode());

        // Esc ladder: Keys armed -> Selection -> Rail -> Dock
        press_text(&mut st, "4", &mut tx);
        press_text(&mut st, "6", &mut tx);
        press_text(&mut st, "k", &mut tx);
        st.set_bar_selection(Some(TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 4),
        }));
        let esc = rune::KeyEvent {
            key: rune::Key::Escape,
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &esc, &mut tx)); // disarms QWERTY
        assert!(!st.qwerty_armed);
        assert!(keys::on_key(&mut st, &esc, &mut tx)); // clears selection
        assert!(st.selection.bars.is_none());
        assert!(keys::on_key(&mut st, &esc, &mut tx)); // closes rail
        assert_eq!(st.rail, None);
        assert!(keys::on_key(&mut st, &esc, &mut tx)); // closes dock
        assert_eq!(st.dock, None);
    }

    #[test]
    fn switching_pieces_resets_mute_solo_loop_and_zoom() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("piece_a.mz");
        let b = tmp.path().join("piece_b.mz");
        std::fs::write(&a, minimal_piece_src("piece_a")).unwrap();
        std::fs::write(&b, minimal_piece_src("piece_b")).unwrap();

        let mut st = DeskState::load_project_dir(&a, true);
        st.toggle_mute(0);
        st.toggle_loop();
        st.zoom_arrangement(3.0, 0.5);
        assert!(st.strips[0].mute && st.looping && st.camera.zoom > 1.5);

        st.open_piece_path(&b);
        assert_eq!(st.topology.piece_name, "piece_b");
        assert!(!st.strips[0].mute, "mute must reset on piece switch");
        assert!(!st.strips[0].solo, "solo must reset on piece switch");
        assert!(!st.looping, "loop must reset to OFF on piece switch");
        assert!((st.camera.zoom - 1.0).abs() < 1e-3, "zoom must reset on piece switch");
    }
}
