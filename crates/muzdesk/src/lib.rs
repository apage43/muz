//! Native GPU studio companion (`mz desk`): live audio synthesis engine (`cpal` +
//! `NullSink` + `rtrb` + `PcmRingCursors`), calm Listen-first Arrangement with
//! bus-grouped lanes, truthful fitted-chromatic Sketch workbench, scalable 25+ track
//! Mixer & hierarchical Signal Flow with live per-node CPU & track Freeze, piece-first
//! vertical Source viewer, honest A/B/X Review rail, `muz-kb` playable Keys strip,
//! and deterministic headless `--check-render` / `--check-engine`.

mod audio_cache;
pub mod audition;
pub mod clock;
pub mod collab;
pub mod collab_view;
pub mod daemon_link;
pub mod desk_worker;
pub mod engine;
pub mod headless;
pub mod keys;
pub mod lanes_view;
pub mod library;
pub mod library_tree;
pub mod midi_input;
pub mod mix;
pub mod mixer_view;
pub mod noodle;
pub mod player;
pub mod rt_sched;
pub mod scenes;
pub mod sketch_view;
pub mod source_view;
pub mod state;
pub mod switcher_view;
pub mod theme;
pub mod view;
pub mod vocals;
pub mod watcher;
pub mod widgets;

pub use headless::{
    EngineCheckReport, RenderBackend, RenderReport, count_dev_snd_fds, render_check_png,
    run_check_engine,
};
pub use muz_kb::{MidiConnect, MidiInputOptions};
pub use state::{
    AbxSide, AbxState, ActiveSourceLocation, BounceRecord, BounceScope, BounceStatus, ChangeCard,
    DeskGateMetric, DeskGatesReport, DeskLaunchOptions, DeskLayout, DeskState, Dock, DrumBand,
    FlowDrill, FlowMode, FlowSort, FreezeRejectReason, FreezeStatus, FreezeTarget, FrozenStrip,
    MixFilter, PlaybackSourceMode, Rail, ReviewTab, ScoreSpan, Selection, SketchHighlight,
    SourceTab, Stage, TimelineGeometry,
};

use anyhow::Result;
use std::path::Path;

/// Entry point invoked by `mz desk`.
pub fn run_desk(opts: DeskLaunchOptions) -> Result<Option<RenderReport>> {
    let silent = opts.silent || opts.check_render_out.is_some() || opts.check_engine;
    if opts.midi_input.is_some() && silent {
        anyhow::bail!(
            "hardware MIDI input needs a live session; it is off with --silent, --check-render and --check-engine"
        );
    }
    if opts.check_engine {
        let _ = run_check_engine(&opts)?;
        return Ok(None);
    }
    if opts.check_render_out.is_some() {
        let state =
            DeskState::load_default_or_path(opts.project_path.as_deref().map(Path::new), silent);
        let report = render_check_png(&state, &opts)?;
        return Ok(Some(report));
    }

    let mut state =
        DeskState::load_shell_for_interactive(opts.project_path.as_deref().map(Path::new), silent);
    state.services.midi_input_request = opts.midi_input.clone();
    // Attaching happens when the runtime starts (`state::setup`), off the UI thread.
    let daemon = daemon_link::DaemonLinkConfig::for_desk();
    state.services.daemon_config = Some(if opts.daemon {
        daemon
    } else {
        daemon.detached()
    });
    let (w, h) = opts.viewport;
    let init_state = state;
    let spec = rune::AppSpec::<DeskState> {
        min_size: Some((800.0, 560.0)),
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
#[allow(non_snake_case)]
mod D_desk_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_live_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod D_desk_verify_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_desk_tests;

#[cfg(test)]
#[allow(non_snake_case)]
mod W_desk_verify_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use muz_proto::{NoteRecord, RequestCandidate, RequestRecord, SketchCoordinateSpace};
    use muz_types::{CANONICAL_PPQ, ScoreTick, TickSpan};
    use rune::runtime::{Env, Runtime};

    /// A decoded check-render image and the measurements the render test asserts on.
    struct RenderedPng {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    }

    impl RenderedPng {
        fn read(path: &Path) -> Self {
            let file = std::fs::File::open(path).expect("open rendered PNG");
            let decoder = png::Decoder::new(std::io::BufReader::new(file));
            let mut reader = decoder.read_info().expect("decode PNG header");
            let mut buf = vec![0u8; reader.output_buffer_size().expect("png output buffer size")];
            let info = reader.next_frame(&mut buf).expect("decode PNG frame");
            assert_eq!(info.color_type, png::ColorType::Rgba);
            buf.truncate(info.buffer_size());
            Self {
                width: info.width,
                height: info.height,
                rgba: buf,
            }
        }

        fn pixels(&self) -> impl Iterator<Item = [u8; 4]> + '_ {
            self.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| [c[0], c[1], c[2], c[3]])
        }

        fn pixel_count(&self) -> usize {
            self.rgba.len() / 4
        }

        /// Share of the frame taken by its single most common colour.
        fn dominant_colour_share(&self) -> f64 {
            let mut counts = std::collections::HashMap::<[u8; 4], usize>::new();
            for px in self.pixels() {
                *counts.entry(px).or_default() += 1;
            }
            counts.values().copied().max().unwrap_or(0) as f64 / self.pixel_count() as f64
        }

        /// Share of pixels bright enough to be text or meter ink on the dark theme.
        fn bright_share(&self) -> f64 {
            let bright = self
                .pixels()
                .filter(|p| u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) > 3 * 150)
                .count();
            bright as f64 / self.pixel_count() as f64
        }

        /// Share of pixels that differ from `other` (same size).
        fn differing_share(&self, other: &Self) -> f64 {
            assert_eq!((self.width, self.height), (other.width, other.height));
            let differing = self
                .pixels()
                .zip(other.pixels())
                .filter(|(a, b)| a != b)
                .count();
            differing as f64 / self.pixel_count() as f64
        }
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
                src.push_str(&format!("bus {b} = [hp(40Hz)] -> {target} @ -1.0dB\n"));
            }
        }
        src.push('\n');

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
                blind: false,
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

        // Inject synthetic std/ and packs/ entries into workspace.source.files to prove piece-first ordering
        st.document.workspace.set_source(
            Path::new("/packs/a_pack_first.mz").to_path_buf(),
            "// sample pack\n".into(),
        );
        st.document.workspace.set_source(
            Path::new("/std/a_std_first.mz").to_path_buf(),
            "// standard library\n".into(),
        );
        st.shell.source_file_path = state::pick_default_source_path(
            &st.document.workspace,
            st.document.project_root.as_deref(),
            st.document.compile_target_path.as_deref(),
        );

        assert_eq!(st.document.topology.tracks.len(), 25, "25 tracks compiled");
        assert_eq!(
            st.document.topology.buses.len(),
            12,
            "12 buses compiled (11 sub + master)"
        );
        assert!(!st.transport.looping, "Loop must start OFF");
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
        assert!(st.shell.collapsed_source_groups.contains("packs"));
        assert!(st.shell.collapsed_source_groups.contains("std"));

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
        assert!(
            !st.abx.clips_loaded(),
            "missing candidate audio must NOT load clips"
        );
        assert!(
            !st.abx.compare_active,
            "missing candidate audio must NOT activate compare"
        );
        assert!(
            st.abx.disabled_reason.is_some(),
            "must provide explicit disabled reason"
        );

        // 3. Sketch truthfulness:
        // (a) Late-entry track silent in bars 1–8 auto-locates sounding bars >= 9 with inline notice!
        let late_idx = st
            .document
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
            st.sketch_view
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("silent")),
            "Auto-locate must display an explicit notice: {:?}",
            st.sketch_view.notice
        );

        // (b) Dirty draft is preserved (pinned, never discarded) when switching tracks!
        let orig_count = st.sketch.notes.len();
        st.sketch
            .add_note_midi(
                67.0,
                st.sketch.span.start,
                ScoreTick(CANONICAL_PPQ),
                0.85,
                true,
            )
            .unwrap();
        assert_eq!(st.sketch.notes.len(), orig_count + 1);
        assert!(st.is_sketch_dirty());
        let bass_idx = st
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "bass_sub")
            .expect("bass_sub track");
        st.select_track(bass_idx);
        assert!(
            st.sketch_view.pinned_notice.is_some(),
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

        // 4. Safe mixing: repeated edits to the same control leave 1 pending record holding
        //    the last value (earlier records are superseded in the store, not overwritten).
        let p_strip = st.strips.iter().position(|s| !s.params.is_empty()).unwrap();
        st.set_strip_param_norm(p_strip, 0, 0.40, true);
        st.set_strip_param_norm(p_strip, 0, 0.70, true);
        st.set_strip_param_norm(p_strip, 0, 0.85, true);
        let last_value = st.strips[p_strip].params[0].value;
        let pending = muz_workspace::CollaborationStore::open(tmp.path())
            .unwrap()
            .list_pending_changes()
            .unwrap();
        assert_eq!(
            pending.len(),
            1,
            "3 drags on same control must leave 1 pending record"
        );
        st.reload_collaboration_from_disk(tmp.path());
        assert_eq!(st.edits.changes.len(), 1, "rescan must keep 1 change card");
        assert_eq!(st.edits.changes[0].record, pending[0]);
        match &pending[0].mutations[..] {
            [muz_proto::ChangeMutation::Param(op)] => assert_eq!(op.to_value, last_value),
            other => panic!("expected one param mutation, got {other:?}"),
        }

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

                // Verify UNCLIPPED element bounds against parent clip rects for non-scrolling chrome
                // (never masked by pre-intersecting with clip!).
                let elems = rt.elements();
                for key in [
                    "top-bar",
                    "status-bar",
                    "toggle-mix",
                    "toggle-flow",
                    "toggle-sketch",
                    "toggle-keys",
                    "toggle-source",
                    "toggle-review",
                    "status-cpu-readout",
                    "status-engine-btn",
                    "status-shortcuts",
                ] {
                    let el = elems
                        .iter()
                        .find(|e| e.key.as_deref() == Some(key))
                        .unwrap_or_else(|| {
                            panic!("chrome control `{key}` missing in `{scene_name}` at {w}x{h}")
                        });
                    let r = el.rect;
                    let v = el.visible;
                    assert!(
                        r[0] >= -1.0
                            && r[1] >= -1.0
                            && r[0] + r[2] <= w as f32 + 1.0
                            && r[1] + r[3] <= h as f32 + 1.0,
                        "unclipped chrome `{key}` overflowed viewport in `{scene_name}` at {w}x{h}: rect={r:?}"
                    );
                    assert!(
                        (v[2] - r[2]).abs() <= 1.5 && (v[3] - r[3]).abs() <= 1.5,
                        "chrome `{key}` was clipped by parent in `{scene_name}` at {w}x{h}: rect={r:?} visible={v:?}"
                    );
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
        let render = |scene_name: &str, w: u32, h: u32, tag: &str| -> RenderedPng {
            let out = tmp.path().join(format!("{scene_name}_{w}x{h}{tag}.png"));
            let opts =
                DeskLaunchOptions::check_render(out.to_string_lossy(), w, h).with_scene(scene_name);
            let report = render_check_png(&state, &opts).expect("headless render succeeds");
            assert_eq!(report.backend, RenderBackend::WgpuRune);
            assert_eq!((report.width, report.height), (w, h));
            assert_eq!(report.scene, scene_name);
            assert_eq!(report.out_path, out);
            assert!(
                report.instance_count > 100,
                "rich Rune UI instance tree rendered for {scene_name}"
            );
            let png = RenderedPng::read(&out);
            assert_eq!((png.width, png.height), (w, h));
            png
        };

        let default_scene = render("default", 1680, 980, "");
        let mut frames = vec![("default", default_scene)];
        for scene_name in [
            "playing-meters",
            "mix-view",
            "signal-flow",
            "signal-flow-graph",
            "sketch-keys",
            "review-abx",
            "source-view",
            "switcher",
        ] {
            frames.push((scene_name, render(scene_name, 1680, 980, "")));
        }
        frames.push(("default", render("default", 1280, 800, "")));

        for (scene_name, png) in &frames {
            // The frame is really painted: fully opaque, no single colour owns it, and it
            // carries light ink (labels, meters, notes) on the dark surfaces.
            assert!(
                png.pixels().all(|p| p[3] == 255),
                "{scene_name}: every pixel is opaque"
            );
            let dominant = png.dominant_colour_share();
            assert!(
                dominant < 0.85,
                "{scene_name}: one colour covers {:.0}% of the frame",
                dominant * 100.0
            );
            let bright = png.bright_share();
            assert!(
                bright > 0.001,
                "{scene_name}: only {:.3}% of the frame is light ink",
                bright * 100.0
            );
        }

        // The requested scene is what was drawn: each differs visibly from the default
        // scene and from every other scene at the same size.
        let full_size: Vec<&(&str, RenderedPng)> =
            frames.iter().filter(|(_, png)| png.width == 1680).collect();
        for (i, (name_a, a)) in full_size.iter().enumerate() {
            for (name_b, b) in &full_size[i + 1..] {
                let differing = a.differing_share(b);
                assert!(
                    differing > 0.002,
                    "scenes {name_a} and {name_b} differ in only {:.3}% of pixels",
                    differing * 100.0
                );
            }
        }

        // Same state, same scene, same picture (the blind A/B/X scene included).
        for scene_name in ["default", "review-abx"] {
            let again = render(scene_name, 1680, 980, "_again");
            let first = &frames
                .iter()
                .find(|(n, p)| *n == scene_name && p.width == 1680)
                .unwrap()
                .1;
            assert_eq!(
                first.differing_share(&again),
                0.0,
                "{scene_name} renders identically twice"
            );
        }

        // An unknown scene is an error, not the default picture.
        let out = tmp.path().join("unknown.png");
        std::fs::write(&out, b"stale image from an earlier run").unwrap();
        let opts = DeskLaunchOptions::check_render(out.to_string_lossy(), 640, 400)
            .with_scene("no-such-scene");
        assert!(render_check_png(&state, &opts).is_err());
        assert!(!out.exists());

        assert_eq!(count_dev_snd_fds(), 0);
    }

    #[test]
    fn desk_state_compiles_real_default_piece_and_transitions_cleanly() {
        let mut state = DeskState::demo_session(true);
        assert_eq!(state.document.topology.piece_name, "centrifuge");
        assert!(
            !state.timeline_clips.is_empty(),
            "real PartScore clips populated"
        );
        assert!(!state.strips.is_empty(), "real mixer strips populated");
        assert!(
            !state.sketch.notes.is_empty(),
            "real SketchRoll notes populated"
        );
        assert_eq!(state.active_meter().beats, 4);

        state.switch_abx(AbxSide::X);
        assert_eq!(state.abx.active, AbxSide::X);
        assert_eq!(state.abx.status_text(), "Blind X");
        state.toggle_abx_reveal();
        let x_was = if state.abx.hidden_x_is_b {
            "X = B"
        } else {
            "X = A"
        };
        assert_eq!(state.abx.status_text(), x_was);

        state.switch_sketch_space(SketchCoordinateSpace::ScaleDegree);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::ScaleDegree);
        state.switch_sketch_space(SketchCoordinateSpace::Chromatic);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::Chromatic);

        state.toggle_mute(1);
        assert!(state.strips[1].mute);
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
        st.review.note_draft = rune::TextEdit::new("Tighten snare ghost notes in verse");
        st.save_note();
        assert_eq!(st.notes.len(), 1);
        assert_eq!(st.notes[0].span, Some(custom_span));

        // Stage a param override (pick a normalized value guaranteed to differ from default)
        let prev_changes = st.edits.changes.len();
        let strip_idx = st
            .strips
            .iter()
            .position(|s| !s.params.is_empty())
            .expect("strip with params");
        let cur_norm = st.strips[strip_idx].params[0].normalized;
        let next_norm = if (cur_norm - 0.75).abs() < 0.1 {
            0.25
        } else {
            0.75
        };
        st.set_strip_param_norm(strip_idx, 0, next_norm, true);
        assert_eq!(st.edits.changes.len(), prev_changes + 1);
        assert_eq!(st.edits.changes[0].lens_grade, muz_types::LensKind::Iso);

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
        let ov = mix::compute_live_mix_state(&st.document.topology, &st.strips).overrides;
        for tr in &st.document.topology.tracks {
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
        assert!(st.shell.keys_open && st.qwerty_armed);
        assert!(!st.transport.playing);
        let mut tx = rune::Tx::default();
        let space_ev = rune::KeyEvent {
            key: rune::Key::Text(" ".into()),
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &space_ev, &mut tx));
        assert!(st.transport.playing);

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
        std::fs::write(
            studio_b.join("piece.mz"),
            minimal_piece_src("quartet_sketch"),
        )
        .unwrap();
        std::fs::write(deep_c.join("song.mz"), minimal_piece_src("etude_song")).unwrap();
        std::fs::write(skipped_rev.join("spine.mz"), minimal_piece_src("pulse_v1")).unwrap();
        std::fs::write(
            skipped_git.join("spine.mz"),
            minimal_piece_src("git_ignored"),
        )
        .unwrap();
        std::fs::write(
            skipped_target.join("piece.mz"),
            minimal_piece_src("target_ignored"),
        )
        .unwrap();
        std::fs::write(
            skipped_out.join("song.mz"),
            minimal_piece_src("out_ignored"),
        )
        .unwrap();
        std::fs::write(
            examples.join("sample_etude.mz"),
            minimal_piece_src("sample_etude"),
        )
        .unwrap();

        let (lib, _) = library::LibraryQuery {
            explicit: Some(projects.clone()),
            config: library::DeskConfig::default(),
            env_library: None,
            cwd: Some(tmp.path().to_owned()),
        }
        .scan();

        let names: Vec<(&str, &str)> = lib
            .entries
            .iter()
            .map(|e| (e.category.as_str(), e.name.as_str()))
            .collect();

        assert!(names.contains(&("projects/electronic", "pulse_study")));
        assert!(names.contains(&("projects/studio", "quartet_sketch")));
        assert!(names.contains(&("projects/studio/series", "etude_song")));
        assert!(names.contains(&("examples", "sample_etude.mz")));
        assert!(!names.iter().any(|(_, n)| n.contains("ignored")));
        assert!(
            lib.entries
                .iter()
                .any(|e| e.path == skipped_rev && e.archived)
        );
    }

    #[test]
    fn launching_on_multi_piece_library_dir_loads_most_recent_piece_and_opens_library() {
        let tmp = tempfile::tempdir().unwrap();
        let projects = tmp.path().join("muz2-projects");
        let older_piece = projects.join("electronic/older_track");
        let newer_piece = projects.join("studio/newer_track");
        std::fs::create_dir_all(&older_piece).unwrap();
        std::fs::create_dir_all(&newer_piece).unwrap();

        std::fs::write(
            older_piece.join("spine.mz"),
            minimal_piece_src("older_track"),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(
            newer_piece.join("song.mz"),
            minimal_piece_src("newer_track"),
        )
        .unwrap();

        let st = DeskState::load_with_env(
            Some(&projects),
            true,
            &library::DeskConfig::default(),
            None,
            Some(tmp.path()),
        );

        assert_eq!(st.document.topology.piece_name, "newer_track");
        assert!(st.library.drawer_open);
        assert_eq!(
            st.library.primary_root_label.as_deref(),
            Some("muz2-projects")
        );
        assert!(st.is_listen_mode());
    }

    #[test]
    fn progressive_disclosure_single_dock_esc_ladder_and_shortcuts_work() {
        let mut st = DeskState::demo_session(true);

        assert!(st.is_listen_mode());
        assert_eq!(st.shell.dock, None);
        assert_eq!(st.shell.rail, None);
        assert_eq!(st.shell.stage, Stage::Timeline);
        assert!(!st.shell.keys_open);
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
        assert_eq!(st.shell.dock, Some(Dock::Mix));
        press_text(&mut st, "3", &mut tx);
        assert_eq!(st.shell.dock, Some(Dock::Flow));
        press_text(&mut st, "4", &mut tx);
        assert_eq!(st.shell.dock, Some(Dock::Sketch));

        // 5 -> Source stage, 6 -> Review rail
        press_text(&mut st, "5", &mut tx);
        assert_eq!(st.shell.stage, Stage::Source);
        press_text(&mut st, "6", &mut tx);
        assert_eq!(st.shell.rail, Some(Rail::Review));

        // 1 -> Calm Listen mode
        press_text(&mut st, "1", &mut tx);
        assert!(st.is_listen_mode());

        // Esc ladder capped cleanly at clearing selection (never closes rail, dock, or Library)
        press_text(&mut st, "4", &mut tx);
        press_text(&mut st, "6", &mut tx);
        press_text(&mut st, "k", &mut tx);
        st.library.drawer_open = true;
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
        // Repeated Esc stops here and keeps rail, dock, and Library drawer intact
        assert!(keys::on_key(&mut st, &esc, &mut tx));
        assert_eq!(st.shell.rail, Some(state::Rail::Review));
        assert_eq!(st.shell.dock, Some(state::Dock::Sketch));
        assert!(st.library.drawer_open);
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
        assert!(st.strips[0].mute && st.transport.looping && st.camera.zoom > 1.5);

        st.open_piece_path_sync(&b);
        assert_eq!(st.document.topology.piece_name, "piece_b");
        assert!(!st.strips[0].mute, "mute must reset on piece switch");
        assert!(!st.strips[0].solo, "solo must reset on piece switch");
        assert!(
            !st.transport.looping,
            "loop must reset to OFF on piece switch"
        );
        assert!(
            (st.camera.zoom - 1.0).abs() < 1e-3,
            "zoom must reset on piece switch"
        );
    }

    #[test]
    fn cursor_and_playhead_anchored_zoom_stay_pixel_locked() {
        let mut st = DeskState::demo_session(true);
        st.viewport = (1680.0, 980.0);

        // Start zoomed in mid-song so clamping at 0 / end doesn't distort anchor invariance
        st.zoom_arrangement(4.0, 0.5);
        let g0 = st.timeline_geometry();
        assert!(!g0.is_fit());
        let cursor_local_x = g0.width * 0.37;
        let cursor_x = g0.origin_x + cursor_local_x;
        let anchor_beat = g0.x_to_beat(cursor_local_x);

        // Zoom in 3 steps then back out 3 exact inverse steps -> anchor_beat stays pixel-locked!
        for _ in 0..3 {
            st.zoom_arrangement_at_x(1.25, cursor_x, g0.origin_x);
            let g = st.timeline_geometry();
            let x_now = g.beat_to_x(anchor_beat);
            assert!(
                (x_now - cursor_local_x).abs() < 0.5,
                "zoom-in drifted anchor beat: expected {cursor_local_x:.2}px, got {x_now:.2}px"
            );
        }
        for _ in 0..3 {
            st.zoom_arrangement_at_x(0.8, cursor_x, g0.origin_x);
            let g = st.timeline_geometry();
            let x_now = g.beat_to_x(anchor_beat);
            assert!(
                (x_now - cursor_local_x).abs() < 0.5,
                "zoom-out drifted anchor beat: expected {cursor_local_x:.2}px, got {x_now:.2}px"
            );
            assert!(
                g.scroll_beat > 0.0,
                "zooming out while still zoomed must NEVER jump scroll_beat back to 0.0"
            );
        }

        // Keyboard zoom (`+`/`-`) anchors strictly to playhead when playhead is visible
        let visible_mid_tick = ScoreTick(
            ((st.timeline_geometry().scroll_beat + st.timeline_geometry().visible_beats() * 0.30)
                * CANONICAL_PPQ as f64) as i64,
        );
        st.seek_to_tick(visible_mid_tick);
        let ph_beat = st.playhead_beat();
        let ph_x_before = st.timeline_geometry().beat_to_x(ph_beat);
        st.zoom_arrangement_keyboard(1.25);
        let ph_x_after = st.timeline_geometry().beat_to_x(ph_beat);
        assert!(
            (ph_x_after - ph_x_before).abs() < 0.5,
            "keyboard zoom must keep visible playhead pixel-locked ({ph_x_before:.2} vs {ph_x_after:.2})"
        );
        st.zoom_arrangement_keyboard(0.8);
        let ph_x_back = st.timeline_geometry().beat_to_x(ph_beat);
        assert!(
            (ph_x_back - ph_x_before).abs() < 0.5,
            "keyboard zoom-out must restore playhead pixel X ({ph_x_before:.2} vs {ph_x_back:.2})"
        );

        // When playhead is off-screen, keyboard zoom anchors to viewport center!
        st.seek_to_tick(ScoreTick::ZERO);
        let g_pre = st.timeline_geometry();
        if g_pre.beat_to_x(0.0) < 0.0 {
            let center_x = g_pre.width * 0.5;
            let center_beat = g_pre.x_to_beat(center_x);
            st.zoom_arrangement_keyboard(1.25);
            let center_x_after = st.timeline_geometry().beat_to_x(center_beat);
            assert!(
                (center_x_after - center_x).abs() < 0.5,
                "off-screen playhead keyboard zoom must lock viewport center"
            );
        }
    }

    #[test]
    fn follow_playhead_auto_scrolls_pauses_on_manual_scroll_and_toggles_via_f() {
        let mut st = DeskState::demo_session(true);
        st.viewport = (1680.0, 980.0);
        assert!(
            st.transport.follow_playhead,
            "Follow playhead defaults to ON"
        );

        // Toggle via `F` keyboard shortcut
        let mut tx = rune::Tx::default();
        let f_key = rune::KeyEvent {
            key: rune::Key::Text("f".into()),
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &f_key, &mut tx));
        assert!(!st.transport.follow_playhead, "F toggles Follow off");
        assert!(keys::on_key(&mut st, &f_key, &mut tx));
        assert!(st.transport.follow_playhead, "F toggles Follow back on");

        // Zoom in 4x at bar 1 and play: advancing playhead past 85% edge triggers clean page-turn
        st.seek_to_tick(ScoreTick::ZERO);
        st.zoom_arrangement(4.0, 0.0);
        st.transport.playing = true;
        let g0 = st.timeline_geometry();
        assert!((g0.scroll_beat - 0.0).abs() < 1e-3);
        let past_edge_beat = g0.visible_beats() * 0.90;
        st.telemetry.current_tick = (past_edge_beat * CANONICAL_PPQ as f64) as i64;
        assert!(
            st.update_follow_playhead(),
            "Follow must auto-scroll when playhead crosses 85% viewport edge"
        );
        let g1 = st.timeline_geometry();
        assert!(g1.scroll_beat > 0.0, "scroll_beat advanced cleanly");
        let ph_x = g1.beat_to_x(st.playhead_beat());
        assert!(
            ph_x >= g1.width * 0.10 && ph_x <= g1.width * 0.25,
            "page-turn should place playhead near ~15% from left edge (got {:.1}%)",
            (ph_x / g1.width) * 100.0
        );

        // Manual horizontal scroll during playback automatically pauses Follow!
        st.pan_arrangement(80.0, g1.width);
        assert!(
            !st.transport.follow_playhead,
            "manual horizontal scroll while playing must pause Follow so viewport isn't yanked back"
        );
        // Advancing playhead further does NOT yank viewport while paused
        let scroll_manual = st.camera.scroll_beat;
        st.telemetry.current_tick =
            ((scroll_manual + g1.visible_beats() * 0.95) * CANONICAL_PPQ as f64) as i64;
        assert!(!st.update_follow_playhead());
        assert!((st.camera.scroll_beat - scroll_manual).abs() < 1e-6);

        // Pressing Home resumes Follow cleanly and jumps back to bar 1
        st.jump_home();
        assert!(
            st.transport.follow_playhead,
            "Home should resume auto-paused Follow"
        );
        assert!((st.camera.scroll_beat - 0.0).abs() < 1e-6);
    }

    #[test]
    fn drum_detection_stratifies_bands_and_dense_melodic_lanes_never_truncate() {
        let mut st = DeskState::demo_session(true);
        let kit_idx = st
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "kit")
            .expect("centrifuge kit track");
        assert!(st.is_drum_track(kit_idx), "kit track detected as drums");
        let gtr_idx = st
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "gtr")
            .expect("centrifuge gtr track");
        assert!(
            !st.is_drum_track(gtr_idx),
            "gtr track is melodic, not drums"
        );

        let kit_bands: std::collections::HashSet<DrumBand> = st
            .timeline_clips
            .iter()
            .filter(|c| c.track_index == kit_idx)
            .filter_map(|c| c.drum_band)
            .collect();
        assert!(
            kit_bands.contains(&DrumBand::Low),
            "kick hits mapped to Low band"
        );
        assert!(
            kit_bands.contains(&DrumBand::Mid),
            "snare hits mapped to Mid band"
        );
        assert!(
            kit_bands.contains(&DrumBand::High),
            "hat hits mapped to High band"
        );

        // Verify vertical lane height zoom steps cleanly across Compact / Medium / Tall
        st.lane_zoom_level = 0;
        assert_eq!(st.lane_track_height(), 34.0);
        st.step_lane_zoom(1);
        assert_eq!(st.lane_track_height(), 52.0);
        st.step_lane_zoom(1);
        assert_eq!(st.lane_track_height(), 80.0);

        // Verify a 1,000-note dense melodic track spanning 160 bars (640 beats) NEVER truncates!
        let total_beats = 640.0;
        let geom = state::ArrangementCamera::default().geometry(total_beats, 0.0, 1200.0);
        let mut dense_clips = Vec::with_capacity(1000);
        for i in 0..1000usize {
            let beat = (i as f64 / 1000.0) * (total_beats - 0.5);
            dense_clips.push(state::TimelineClip {
                track_index: 0,
                start: ScoreTick((beat * CANONICAL_PPQ as f64) as i64),
                dur: ScoreTick(CANONICAL_PPQ / 2),
                pitch_norm: 0.2 + ((i % 5) as f32) * 0.15,
                midi: 48.0 + (i % 12) as f32,
                velocity: 0.8,
                drum_band: None,
                contour_idx: None,
            });
        }
        let bars = lanes_view::collect_melodic_lane_bars(dense_clips.iter(), 1, geom, 52.0);
        assert!(!bars.is_empty());
        assert!(
            bars.iter().any(|b| b.x0 < 20.0),
            "bar 1 must render melodic bars"
        );
        assert!(
            bars.iter().any(|b| b.x1 > 1170.0),
            "bar 160 must render melodic bars (ZERO 180-note truncation!)"
        );
    }

    #[test]
    fn flow_graph_layout_computes_routed_edges_and_arrowheads_for_piece_and_drilled_views() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);
        st.shell.dock = Some(Dock::Flow);
        st.shell.flow_mode = FlowMode::Graph;
        st.shell.flow_drill = FlowDrill::Piece;

        let layout = mixer_view::compute_flow_graph_layout(&st);
        assert!(
            layout.columns.len() >= 4,
            "multi-hop buses (kick_bus -> drums_bus -> master) should produce >= 4 columns, got {}",
            layout.columns.len()
        );
        assert!(
            !layout.edges.is_empty(),
            "piece graph must compute real routed edges"
        );
        assert!(
            layout
                .edges
                .iter()
                .any(|e| e.kind == mixer_view::FlowEdgeKind::Main),
            "piece graph must contain Main routing arrows"
        );
        assert!(
            layout
                .edges
                .iter()
                .any(|e| e.kind == mixer_view::FlowEdgeKind::Sidechain),
            "piece graph must contain amber Sidechain arrow for bass_bus"
        );

        for edge in &layout.edges {
            let src = &layout.nodes[edge.from_idx];
            let dst = &layout.nodes[edge.to_idx];
            assert!(
                (edge.start[0] - (src.rect[0] + src.rect[2])).abs() < 1.0,
                "edge start X must sit on source right output port"
            );
            assert!(
                (edge.end[0] - dst.rect[0]).abs() < 1.0,
                "edge end X must sit on target left input port"
            );
            assert!(edge.waypoints.len() >= 2);
            assert!(
                edge.arrowhead[0][0] > edge.arrowhead[1][0]
                    && edge.arrowhead[0][0] > edge.arrowhead[2][0],
                "arrowhead tip must point right into target port"
            );
        }

        // Selecting a bus highlights its upstream + downstream path and dims unrelated edges!
        let bass_bus_nid = st
            .strips
            .iter()
            .find(|s| s.is_bus && s.id == "bass_bus")
            .unwrap()
            .node_id;
        st.selection.device = Some(bass_bus_nid);
        let hi_layout = mixer_view::compute_flow_graph_layout(&st);
        assert!(hi_layout.edges.iter().any(|e| e.highlighted));
        assert!(hi_layout.edges.iter().any(|e| e.dimmed));

        // Drilled-in Bus view (`Open >`)
        st.shell.flow_drill = FlowDrill::Bus("drums_bus".into());
        let bus_layout = mixer_view::compute_flow_graph_layout(&st);
        assert!(
            !bus_layout.edges.is_empty(),
            "drilled-in Bus view must compute routed track/sub-bus -> bus -> output edges"
        );

        // Drilled-in Track chain view
        st.shell.flow_drill = FlowDrill::Track(0);
        let trk_layout = mixer_view::compute_flow_graph_layout(&st);
        assert!(
            !trk_layout.edges.is_empty(),
            "drilled-in Track view must connect instrument -> inserts -> output bus"
        );
    }

    #[test]
    fn open_piece_path_compiles_asynchronously_without_blocking_ui_thread() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("piece_async_a.mz");
        let b = tmp.path().join("piece_async_b.mz");
        let broken = tmp.path().join("broken_piece.mz");
        std::fs::write(&a, minimal_piece_src("piece_async_a")).unwrap();
        std::fs::write(&b, minimal_piece_src("piece_async_b")).unwrap();
        std::fs::write(
            &broken,
            "piece broken_piece\nthis is not valid syntax @@@\n",
        )
        .unwrap();

        let mut st = DeskState::load_project_dir(&a, true);
        assert_eq!(st.document.topology.piece_name, "piece_async_a");

        // Trigger async piece open — must return immediately (< 25ms) without freezing UI thread!
        let t0 = std::time::Instant::now();
        st.open_piece_path(&b);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(25),
            "open_piece_path must return immediately on UI thread (took {elapsed:?})"
        );
        assert!(
            st.loading_piece_label.is_some(),
            "loading_piece_label must be set while background compile runs"
        );

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while st.loading_piece_label.is_some() && std::time::Instant::now() < deadline {
            st.poll_background_jobs();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(st.loading_piece_label.is_none());
        assert_eq!(st.document.topology.piece_name, "piece_async_b");

        // Opening a broken file must keep the previous working piece live and show error banner!
        st.open_piece_path(&broken);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while st.loading_piece_label.is_some() && std::time::Instant::now() < deadline2 {
            st.poll_background_jobs();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            st.document.topology.piece_name, "piece_async_b",
            "compile failure must keep previous working piece live"
        );
        assert!(
            st.error_banner.is_some(),
            "compile failure must display error banner"
        );
    }

    #[test]
    fn pickup_meter_changes_and_local_beats_match_the_roll() {
        let tmp = tempfile::tempdir().unwrap();
        let piece = tmp.path().join("piece.mz");
        std::fs::write(
            &piece,
            include_str!("../../muz-score/tests/data/transport.mz"),
        )
        .unwrap();
        let mut st = DeskState::load_project_dir(&piece, true);
        assert!(st.error_banner.is_none(), "{:?}", st.error_banner);
        let eighth = CANONICAL_PPQ / 2;
        assert_eq!(st.total_bars(), 4);
        for (number, (start, end)) in [(0, 1), (1, 9), (9, 12), (12, 20)].into_iter().enumerate() {
            let number = number as u32;
            let span = TickSpan {
                start: ScoreTick(start * eighth),
                end: ScoreTick(end * eighth),
            };
            assert_eq!(st.span_for_bars(number, number), span);
            assert_eq!(st.bars_covering(span), (number, number));
            st.sketch_set_bar_range(number, number);
            assert_eq!(st.sketch.span, span);
            assert_eq!(
                st.document.bars.nearest_boundary(ScoreTick(span.end.0 - 1)),
                span.end
            );
            let entry = st.document.bars.at(span.start).unwrap();
            for (i, beat) in entry.bar.beats().enumerate() {
                for tick in [beat.start, ScoreTick(beat.end.0 - 1)] {
                    assert_eq!(
                        st.format_tick_bar_beat_short(tick),
                        format!("{number:02}:{}", i + 1)
                    );
                }
            }
        }
        st.seek_to_tick(ScoreTick(9 * eighth));
        assert_eq!(st.active_meter().unit, 8);
        assert_eq!(st.playhead_bar_beat(), "02:1.0");
        st.step_bars(1);
        assert_eq!(st.playhead_tick(), ScoreTick(12 * eighth));
        assert_eq!(st.active_meter().unit, 4);
        st.sketch_set_bar_range(1, 2);
        let mut roll = st.sketch.clone();
        roll.part_id = "poly".into();
        let local = roll.visible_bars();
        assert_eq!(
            local
                .iter()
                .map(|b| b.bar.beats().count())
                .collect::<Vec<_>>(),
            [5, 5, 1]
        );
        assert_eq!(local[2].bar.end, roll.span.end);
    }

    #[test]
    fn sketch_loads_arbitrary_bar_ranges_section_full_piece_and_selection_verbatim() {
        let tmp = tempfile::tempdir().unwrap();
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);
        st.viewport = (1680.0, 980.0);
        assert_eq!(st.total_bars(), 16);

        // Pick a track with notes throughout the piece
        let bass_idx = st
            .document
            .topology
            .tracks
            .iter()
            .position(|t| t.track_id == "bass_sub")
            .unwrap();
        st.sketch_pick_track(bass_idx);

        // 1-bar range verbatim
        st.sketch_set_bar_range(3, 3);
        assert_eq!(st.bars_covering(st.sketch.span), (3, 3));

        // 3-bar arbitrary range verbatim (never clamped to 2/4/8!)
        st.sketch_set_bar_range(2, 4);
        assert_eq!(st.bars_covering(st.sketch.span), (2, 4));

        // 11-bar arbitrary range verbatim (never clamped to 8!)
        st.sketch_set_bar_range(2, 12);
        assert_eq!(st.bars_covering(st.sketch.span), (2, 12));

        // Independent start & end bar nudging
        st.sketch_nudge_start_bar(1);
        assert_eq!(st.bars_covering(st.sketch.span), (3, 12));
        st.sketch_nudge_end_bar(2);
        assert_eq!(st.bars_covering(st.sketch.span), (3, 14));

        // Active Section scope
        st.seek_to_section(1); // verse (bars 5..=8)
        st.sketch_load_active_section();
        assert_eq!(st.bars_covering(st.sketch.span), (5, 8));

        // Full piece scope (`All` -> bars 1..=16)
        st.sketch_load_full_piece();
        assert_eq!(st.bars_covering(st.sketch.span), (1, 16));
        assert_eq!(st.sketch.span, st.sketch_full_piece_span());

        // Dragging an arbitrary 6-bar selection on Arrangement pulls that exact range verbatim!
        let sel_6 = st.span_for_bars(4, 9);
        st.set_bar_selection(Some(sel_6));
        assert_eq!(st.bars_covering(st.sketch.span), (4, 9));
        assert_eq!(st.sketch.span, sel_6);

        // Sketch horizontal camera zooms & resets cleanly
        st.zoom_sketch_center(2.0);
        assert!(!st.sketch_geometry().is_fit());
        st.reset_sketch_zoom();
        assert!(st.sketch_geometry().is_fit());
    }

    #[test]
    fn per_lane_height_overrides_resize_individually_and_global_zoom_unifies() {
        let mut st = DeskState::demo_session(true);
        let t0 = st.document.topology.tracks[0].track_id.clone();
        let t1 = st.document.topology.tracks[1].track_id.clone();
        let def_h = st.lane_track_height();

        assert_eq!(st.lane_height_for(&t0, def_h), def_h);
        assert_eq!(st.lane_height_for(&t1, def_h), def_h);

        // Resizing one track leaves sibling untouched and clamps to 28..=180px
        st.set_lane_height(t0.clone(), 124.0);
        assert_eq!(st.lane_height_for(&t0, def_h), 124.0);
        assert_eq!(st.lane_height_for(&t1, def_h), def_h);

        st.set_lane_height(t0.clone(), 10.0);
        assert_eq!(st.lane_height_for(&t0, def_h), 28.0);
        st.set_lane_height(t0.clone(), 500.0);
        assert_eq!(st.lane_height_for(&t0, def_h), 180.0);

        // Double-click reset restores just that track
        st.reset_lane_height(&t0);
        assert_eq!(st.lane_height_for(&t0, def_h), def_h);

        // Global H+/H- (`step_lane_zoom`) clears individual overrides for unified vertical density
        st.set_lane_height(t0.clone(), 110.0);
        assert!(!st.lane_heights.is_empty());
        st.step_lane_zoom(1);
        assert!(st.lane_heights.is_empty());
        assert_eq!(
            st.lane_height_for(&t0, st.lane_track_height()),
            st.lane_track_height()
        );
    }

    #[test]
    fn folder_grouping_skips_single_track_and_master_and_uses_slim_expanded_headers() {
        let src = r#"piece acoustic_14_test

meter 4/4
tempo 96bpm
key D major
form intro:4 chorus:4

harmony intro  = | Dmaj9 | Dmaj9 | Gmaj9 | Gmaj9 |
harmony chorus = | Dmaj9 | Gmaj9 | Bm7 | A |

part rhythm_part in intro : Poly {
  score {
    | d3:w | d3:w | g3:w | g3:w |
  }
}

part rhythm_part in chorus : Poly {
  score {
    | d3:h f#3:h | g3:h b3:h | b3:h d4:h | a3:w |
  }
}

part low_part in chorus : Mono {
  score {
    | d2:w | g1:w | b1:w | a1:w |
  }
}

bus drums_bus = [hp(35Hz)] -> master @ -1.0dB
bus guitar_bus = [hp(80Hz)] -> master @ -1.0dB
bus bass_bus = [hp(30Hz)] -> master @ -1.0dB

track kick = low_part -> synth.studio() -> drums_bus @ -2.0dB
track snare = rhythm_part -> synth.studio() -> drums_bus @ -2.0dB
track hat = rhythm_part -> synth.studio() -> drums_bus @ -4.0dB
track gtr_l = rhythm_part -> synth.studio() -> guitar_bus @ -3.0dB
track gtr_r = rhythm_part -> synth.studio() -> guitar_bus @ -3.0dB
track bass = low_part -> synth.studio() -> bass_bus @ -2.0dB
track cello = low_part -> synth.studio() -> master @ -3.0dB
track saw = rhythm_part -> synth.studio() -> master @ -4.0dB
"#;
        let ws = muz_score::compile_source_str("acoustic_14_test.mz", src).unwrap();
        let mut st = DeskState::from_compiled_workspace(ws, None, None, true, "ok".into());
        st.viewport = (1680.0, 980.0);
        st.collapsed_buses.clear(); // Expand all folders

        let groups = st.bus_groups();
        let drums = groups.iter().find(|g| g.bus_id == "drums_bus").unwrap();
        let guitar = groups.iter().find(|g| g.bus_id == "guitar_bus").unwrap();
        let bass = groups.iter().find(|g| g.bus_id == "bass_bus").unwrap();
        let master = groups.iter().find(|g| g.bus_id == "master").unwrap();

        assert!(
            drums.is_collapsible_folder(),
            "multi-track drums_bus is a folder"
        );
        assert!(
            guitar.is_collapsible_folder(),
            "multi-track guitar_bus is a folder"
        );
        assert!(
            !bass.is_collapsible_folder(),
            "1-track bass_bus must NOT create a folder"
        );
        assert!(
            !master.is_collapsible_folder(),
            "direct-to-master tracks must NOT create a folder"
        );

        let mut rt = Runtime::new(st, view::desk_view, (1680.0, 980.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let elems = rt.elements();
        assert!(
            !elems
                .iter()
                .any(|e| e.key.as_deref() == Some("bus-grp-row-bass_bus")),
            "1-track bass_bus must not render a duplicate folder header"
        );
        assert!(
            !elems
                .iter()
                .any(|e| e.key.as_deref() == Some("bus-grp-row-master")),
            "master tracks must not render under a Master folder header"
        );
        let (drums_rect, _) = rt
            .presented("bus-grp-row-drums_bus")
            .expect("expanded drums_bus folder row rendered");
        assert!(
            (drums_rect[3] - lanes_view::EXPANDED_FOLDER_H).abs() < 1.0,
            "expanded multi-track folder must use slim 28px header, got {:.1}px",
            drums_rect[3]
        );
    }

    #[test]
    fn live_chord_grid_activates_automatically_on_26_bar_piece_at_fit_zoom() {
        let bar = CANONICAL_PPQ * 4;
        // 26-bar piece at Fit zoom on 1400px timeline: ~53.8px/bar (with one half-bar passing chord!)
        let geom_26 = state::ArrangementCamera::default().geometry(26.0 * 4.0, 0.0, 1400.0);
        let mut chords_26: Vec<(ScoreTick, ScoreTick, &str)> = Vec::new();
        // Bars 5..26 (bars 1..4 are an intro lead-in)
        for b in 4..26i64 {
            if b == 12 {
                // Half-bar passing chords should NOT kill the entire chord grid!
                chords_26.push((ScoreTick(b * bar), ScoreTick(b * bar + bar / 2), "Bm7"));
                chords_26.push((ScoreTick(b * bar + bar / 2), ScoreTick((b + 1) * bar), "A"));
            } else {
                chords_26.push((ScoreTick(b * bar), ScoreTick((b + 1) * bar), "Dmaj9"));
            }
        }
        assert!(
            lanes_view::should_show_chord_grid(&chords_26, geom_26),
            "26-bar piece at Fit zoom must activate live Chord Grid automatically"
        );

        // Very long 120-bar piece at Fit zoom (~11.6px/chord) stays in compact readout until zoomed in
        let geom_120 = state::ArrangementCamera::default().geometry(120.0 * 4.0, 0.0, 1400.0);
        let chords_120: Vec<(ScoreTick, ScoreTick, &str)> = (4..120i64)
            .map(|b| (ScoreTick(b * bar), ScoreTick((b + 1) * bar), "Dmaj9"))
            .collect();
        assert!(
            !lanes_view::should_show_chord_grid(&chords_120, geom_120),
            "120-bar piece at Fit zoom must stay in compact summary (< 34px/chord)"
        );
    }

    #[test]
    fn per_track_auto_fitted_pitch_contours_fill_lane_for_low_bass_and_cello() {
        let src = r#"piece low_register_contours

meter 4/4
tempo 100bpm
key D major
form main:4

harmony main = | Dmaj9 | Gmaj9 | Bm7 | A |

part bass_part in main : Mono {
  score {
    | d1:w | g1:w | b1:w | d2:w |
  }
}

part pedal_part in main : Mono {
  score {
    | d2:w | d2:w | d2:w | d2:w |
  }
}

track bass = bass_part -> synth.studio() -> master @ -2.0dB
track pedal = pedal_part -> synth.studio() -> master @ -2.0dB
"#;
        let ws = muz_score::compile_source_str("low_register_contours.mz", src).unwrap();
        let st = DeskState::from_compiled_workspace(ws, None, None, true, "ok".into());

        let bass_norms: Vec<f32> = st
            .timeline_clips
            .iter()
            .filter(|c| c.track_index == 0)
            .map(|c| c.pitch_norm)
            .collect();
        let min_n = bass_norms.iter().copied().fold(f32::INFINITY, f32::min);
        let max_n = bass_norms.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(
            (0.08..=0.25).contains(&min_n) && (0.75..=0.92).contains(&max_n),
            "low bass contour (D1..D2) must fill lane height gracefully, got [{min_n:.2}..{max_n:.2}]"
        );

        let pedal_norms: Vec<f32> = st
            .timeline_clips
            .iter()
            .filter(|c| c.track_index == 1)
            .map(|c| c.pitch_norm)
            .collect();
        for p in pedal_norms {
            assert!(
                (p - 0.5).abs() < 0.02,
                "single-note pedal tone must sit centered at 0.50, got {p:.3}"
            );
        }
    }

    #[test]
    fn source_view_lexer_cache_key_jump_to_source_follow_playback_and_tabs_work() {
        use source_view::{
            MzTokenKind, find_section_line_in_source, source_view_version, tokenize_mz_line,
        };

        // 1. Token-level lexer covers keywords, builtins, units, strings, inline comments, operators, indent, UTF-8
        let samples = [
            "  track bass = bass_part -> osc(240Hz) -> master @ -3.5dB // warm low end — café",
            "tempo 174bpm",
            "let msg = \"escaped \\\"quote\\\"\" // trailing",
            "bus room_fx = [delay_line(12.5ms), filter(65%)] -> master @ 0.5beats",
            "harmony chorus = | Dmaj9 => Gmaj9 |",
        ];
        for line in samples {
            let toks = tokenize_mz_line(line);
            let rebuilt: String = toks.iter().map(|(s, _)| *s).collect();
            assert_eq!(rebuilt, line, "lexer must preserve every byte verbatim");
        }
        let t0 = tokenize_mz_line(samples[0]);
        assert_eq!(t0[0], ("  ", MzTokenKind::Whitespace));
        assert!(t0.contains(&("track", MzTokenKind::Keyword)));
        assert!(t0.contains(&("osc", MzTokenKind::Builtin)));
        assert!(t0.contains(&("240Hz", MzTokenKind::Number)));
        assert!(t0.contains(&("->", MzTokenKind::Operator)));
        assert!(t0.contains(&("@", MzTokenKind::Operator)));
        assert!(t0.contains(&("-3.5dB", MzTokenKind::Number)));
        assert!(
            t0.iter()
                .any(|(s, k)| *k == MzTokenKind::Comment && s.starts_with("// warm"))
        );

        let t1 = tokenize_mz_line(samples[1]);
        assert!(t1.contains(&("tempo", MzTokenKind::Keyword)));
        assert!(t1.contains(&("174bpm", MzTokenKind::Number)));

        let t2 = tokenize_mz_line(samples[2]);
        assert!(t2.contains(&("\"escaped \\\"quote\\\"\"", MzTokenKind::String)));
        assert!(t2.contains(&("// trailing", MzTokenKind::Comment)));

        let t3 = tokenize_mz_line(samples[3]);
        assert!(t3.contains(&("delay_line", MzTokenKind::Builtin)));
        assert!(t3.contains(&("12.5ms", MzTokenKind::Number)));
        assert!(t3.contains(&("65%", MzTokenKind::Number)));
        assert!(t3.contains(&("0.5beats", MzTokenKind::Number)));

        let t4 = tokenize_mz_line(samples[4]);
        assert!(t4.contains(&("|", MzTokenKind::Operator)));
        assert!(t4.contains(&("=>", MzTokenKind::Operator)));

        // 2. Cache version key MUST NOT collide on same-length filenames (`bass.mz` vs `song.mz`),
        //    and MUST bust on source_generation and content_w changes!
        let v_bass = source_view_version(
            Some(Path::new("/proj/bass.mz")),
            40,
            1,
            1,
            800.0,
            None,
            None,
            0,
        );
        let v_song = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            1,
            800.0,
            None,
            None,
            0,
        );
        assert_ne!(
            v_bass, v_song,
            "same-length paths must hash to distinct versions"
        );
        let v_gen = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            2,
            800.0,
            None,
            None,
            0,
        );
        assert_ne!(
            v_song, v_gen,
            "bumping source_generation must bust virtual_rows version"
        );
        let v_width = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            1,
            1024.0,
            None,
            None,
            0,
        );
        assert_ne!(
            v_song, v_width,
            "resizing content_w must bust virtual_rows version"
        );
        let v_focus = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            1,
            800.0,
            Some(5),
            None,
            0,
        );
        assert_ne!(
            v_song, v_focus,
            "changing focus_line must bust virtual_rows version"
        );
        let v_play = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            1,
            800.0,
            None,
            Some(12),
            0,
        );
        assert_ne!(
            v_song, v_play,
            "changing playback_line must bust virtual_rows version"
        );
        let v_prov = source_view_version(
            Some(Path::new("/proj/song.mz")),
            40,
            1,
            1,
            800.0,
            None,
            None,
            1,
        );
        assert_ne!(
            v_song, v_prov,
            "bumping provenance_version must bust virtual_rows version"
        );

        // 3. jump_to_source resolves exact file & line for tracks, buses, and patches (word-boundary safe!)
        let tmp = tempfile::tempdir().unwrap();
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);
        let patch_path = tmp.path().join("patches.mz");
        st.document.workspace.set_source(
            patch_path.clone(),
            "// custom patches\npatch warm_cello {\n  osc(220Hz)\n}\n".into(),
        );
        st.document
            .workspace
            .set_source(Path::new("/std/fx.mz").to_path_buf(), "// std\n".into());
        st.document.workspace.set_source(
            Path::new("/packs/kit.mz").to_path_buf(),
            "// packs\n".into(),
        );

        st.jump_to_source_for_id("bass_sub", &mut rune::Tx::default());
        assert_eq!(st.shell.stage, Stage::Source);
        assert_eq!(st.shell.source_tab, SourceTab::Source);
        assert_eq!(
            st.shell.source_file_path.as_deref(),
            Some(spine_path.as_path())
        );
        let bass_line = st.shell.source_focus_line.expect("bass_sub focus line");
        let spine_src = st.document.workspace.source.files[&spine_path].clone();
        assert!(
            spine_src
                .lines()
                .nth(bass_line)
                .unwrap()
                .starts_with("track bass_sub")
        );

        st.jump_to_source_for_id("bass_bus", &mut rune::Tx::default());
        let bus_line = st.shell.source_focus_line.expect("bass_bus focus line");
        assert!(
            spine_src
                .lines()
                .nth(bus_line)
                .unwrap()
                .starts_with("bus bass_bus")
        );

        st.jump_to_source_for_id("warm_cello", &mut rune::Tx::default());
        assert_eq!(
            st.shell.source_file_path.as_deref(),
            Some(patch_path.as_path())
        );
        assert_eq!(st.shell.source_focus_line, Some(1));

        // 4. Follow playback tracks active section line across sections
        st.select_source_file(spine_path.clone());
        st.shell.source_follow_playhead = true;
        st.seek_to_section(0); // intro
        let l_intro = st.active_source_playback_line().expect("intro line");
        assert!(
            spine_src
                .lines()
                .nth(l_intro)
                .unwrap()
                .contains("harmony intro")
        );
        st.seek_to_section(2); // chorus
        let l_chorus = st.active_source_playback_line().expect("chorus line");
        assert!(
            spine_src
                .lines()
                .nth(l_chorus)
                .unwrap()
                .contains("harmony chorus")
        );
        assert_ne!(l_intro, l_chorus);
        assert_eq!(
            find_section_line_in_source(&spine_src, "bridge#1"),
            Some(
                spine_src
                    .lines()
                    .position(|l| l.starts_with("harmony bridge"))
                    .unwrap()
            )
        );

        // 5. File tree grouping, collapse/expand, and `.mz files` <-> `Source changes` tabs
        let groups = st.source_tree_groups();
        let group_ids: Vec<&str> = groups.iter().map(|g| g.id).collect();
        assert!(group_ids.contains(&"piece"));
        assert!(group_ids.contains(&"std"));
        assert!(group_ids.contains(&"packs"));
        assert!(st.shell.collapsed_source_groups.contains("std"));
        st.toggle_source_group("std");
        assert!(!st.shell.collapsed_source_groups.contains("std"));
        st.toggle_source_group("std");
        assert!(st.shell.collapsed_source_groups.contains("std"));
        st.shell.source_tab = SourceTab::Changes;
        assert_eq!(st.shell.source_tab, SourceTab::Changes);
        st.shell.source_tab = SourceTab::Source;
        assert_eq!(st.shell.source_tab, SourceTab::Source);
    }

    #[test]
    fn jump_to_source_scrolls_the_focused_line_into_view() {
        // A module long enough that its last declaration starts far below the first screen.
        let tmp = tempfile::tempdir().expect("tempdir");
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);
        st.viewport = (1680.0, 980.0);
        let deep_line = 400usize;
        let mut deep_src = "// filler\n".repeat(deep_line);
        deep_src.push_str("patch deep_pad {\n  osc(110Hz)\n}\n");
        deep_src.push_str(&"// tail\n".repeat(200));
        st.document
            .workspace
            .set_source(tmp.path().join("deep.mz"), deep_src);

        let mut rt = Runtime::new(st, view::desk_view, (1680.0, 980.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let assert_line_in_view = |rt: &Runtime<DeskState>, line: usize| {
            let (vp, _) = rt
                .presented(source_view::SOURCE_SCROLL_KEY)
                .expect("source viewport must be presented");
            let (row, _) = rt
                .presented(&source_view::source_line_key(line))
                .unwrap_or_else(|| panic!("line {line} must be presented"));
            let (vp_top, vp_bot) = (vp[1], vp[1] + vp[3]);
            let (row_top, row_bot) = (row[1], row[1] + row[3]);
            assert!(
                row_top >= vp_top && row_bot <= vp_bot,
                "line {line} at {row_top:.1}..{row_bot:.1} must sit inside the viewport {vp_top:.1}..{vp_bot:.1}"
            );
            // Centred, so there is context above it, not pinned to an edge.
            let mid = (row_top + row_bot) * 0.5;
            assert!(
                (mid - (vp_top + vp_bot) * 0.5).abs() <= theme::CODE_ROW_H * 1.5,
                "line {line} centre {mid:.1} must be near the viewport centre {:.1}",
                (vp_top + vp_bot) * 0.5
            );
        };

        // Following a link from another stage opens the file and scrolls down to the line.
        rt.update(|s, tx| s.jump_to_source_for_id("deep_pad", tx));
        for _ in 0..40 {
            rt.frame(0.016);
        }
        assert_eq!(rt.state.shell.source_focus_line, Some(deep_line));
        assert_line_in_view(&rt, deep_line);

        // A second link into the same file, far above, scrolls back up to it.
        let early_line = 120usize;
        let mut src =
            rt.state.document.workspace.source.files[&tmp.path().join("deep.mz")].to_string();
        src.replace_range(
            src.match_indices('\n').nth(early_line - 1).unwrap().0 + 1
                ..src.match_indices('\n').nth(early_line).unwrap().0,
            "patch early_pad {}",
        );
        rt.state
            .document
            .workspace
            .set_source(tmp.path().join("deep.mz"), src);
        rt.update(|s, tx| s.jump_to_source_for_id("early_pad", tx));
        for _ in 0..40 {
            rt.frame(0.016);
        }
        assert_eq!(rt.state.shell.source_focus_line, Some(early_line));
        assert_line_in_view(&rt, early_line);
    }

    #[test]
    fn arrangement_lanes_scroll_vertically_on_plain_and_diagonal_wheel() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let spine_path = build_25_track_12_bus_fixture(tmp.path());
        let mut st = DeskState::load_project_dir(&spine_path, true);
        st.viewport = (1680.0, 980.0);
        // Expand ALL bus groups so 25 tracks overflow the Arrangement viewport vertically!
        st.collapsed_buses.clear();
        st.lane_zoom_level = 1; // 52px tracks

        let mut rt = Runtime::new(st, view::desk_view, (1680.0, 980.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let (scroll_box, _) = rt
            .presented("arr-lanes-scroll")
            .expect("arr-lanes-scroll must be presented");
        let (lane0_before_rect, _) = rt
            .presented("lane-row-0")
            .expect("lane-row-0 must be presented");
        let lane0_before = lane0_before_rect[1];

        // Point inside the timeline lanes area (NOT the header!) so on_wheel fires first
        let cx = scroll_box[0] + scroll_box[2] * 0.55;
        let cy = scroll_box[1] + scroll_box[3] * 0.50;

        // 1. Plain vertical wheel scroll down (negative dy moves content UP)
        rt.wheel(cx, cy, -180.0);
        rt.frame(0.032);
        rt.frame(0.048);

        let (lane0_after_rect, _) = rt
            .presented("lane-row-0")
            .expect("lane-row-0 after plain wheel");
        let lane0_after = lane0_after_rect[1];
        assert!(
            lane0_after < lane0_before - 20.0,
            "plain vertical wheel over Arrangement lanes must scroll lanes upward: before={lane0_before:.1}, after={lane0_after:.1}"
        );

        // 2. Slightly diagonal trackpad vertical scroll (dx=4, dy=-140) must NOT be hijacked as horizontal pan
        let scroll_beats_before = rt.state.camera.scroll_beat;
        rt.wheel_xy(cx, cy, 4.0, -140.0);
        rt.frame(0.064);
        rt.frame(0.080);

        let (lane0_diag_rect, _) = rt
            .presented("lane-row-0")
            .expect("lane-row-0 after diagonal wheel");
        let lane0_diag = lane0_diag_rect[1];
        assert!(
            lane0_diag < lane0_after - 10.0,
            "slightly diagonal vertical trackpad scroll must continue scrolling vertically: prev={lane0_after:.1}, diag={lane0_diag:.1}"
        );
        assert!(
            (rt.state.camera.scroll_beat - scroll_beats_before).abs() < 1e-4,
            "slightly diagonal vertical scroll must not pan horizontally"
        );
    }

    #[test]
    fn automation_lanes_extract_evaluate_toggle_and_render_curves() {
        let src = r#"piece auto_curve_check

meter 4/4
tempo 120bpm
key D major
form main:4

harmony main = | Dmaj9 | Gmaj9 | Bm7 | A |

part lead_part in main : Mono {
  score {
    | d4:w@cc(64, 1.0)@bend(+2st) | g4:w@cc(64, 0.0) | f#4:w | e4:w |
  }
  with vibrato(rate = 5.5Hz, depth = 35c, delay = 150ms), pedal(gap = 30ms)
}

part pad_part in main : Poly {
  score {
    | d3:w | g3:w | b3:w | a3:w |
  }
}

bus pad_bus = -> master @ 0.0dB
track lead = lead_part -> synth.studio() -> master @ -2.0dB
track pad = pad_part -> synth.studio() -> pad_bus @ -4.0dB

automate pad_bus.gain in main [bars 1..5]: -8dB -> 0dB smooth
automate lead.gain in main [bars 1..3]: -6dB -> -1dB
"#;
        let ws = muz_score::compile_source_str("auto_curve_check.mz", src).unwrap();
        let mut st = DeskState::from_compiled_workspace(ws, None, None, true, "ok".into());

        // 1. Parameter automation extracted for both track and bus, plus CC64 & Pitch Bend
        let pad_bus_lanes = st.automation_lanes_for_bus("pad_bus");
        assert!(
            !pad_bus_lanes.is_empty(),
            "pad_bus gain automation must be indexed on pad_bus"
        );
        let lead_lanes = st.automation_lanes_for_track("lead");
        assert!(
            lead_lanes.len() >= 2,
            "lead track must index gain automation + pedal/bend curves, got {}",
            lead_lanes.len()
        );

        // 2. Inspector automated-parameter indicator matches compiled automation
        let lead_auto = lead_lanes
            .iter()
            .find(|l| matches!(l.kind, state::AutoLaneKind::Param { .. }))
            .expect("lead param automation lane");
        if let state::AutoLaneKind::Param {
            target_node,
            param_idx,
            ..
        } = lead_auto.kind
        {
            assert!(st.is_param_automated(target_node, param_idx));
        }

        // 3. Exact interpolation evaluation: Hermite smoothstep vs Linear vs Step
        let bar = CANONICAL_PPQ * 4;
        let smooth_lane = state::AutomationLane {
            owner: state::AutoOwner::Track("lead".into()),
            kind: state::AutoLaneKind::Param {
                domain: Default::default(),
                target_node: muz_types::NodeId(1),
                param_idx: muz_types::ParamIdx(0),
            },
            label: "Cutoff".into(),
            scale: muz_types::ParamScale::Linear {
                min: 0.0,
                max: 100.0,
            },
            bipolar: false,
            default_value: 0.0,
            min_val: 0.0,
            max_val: 100.0,
            points: vec![
                state::AutoPoint {
                    tick: ScoreTick(0),
                    value: 0.0,
                    interp_to_next: state::AutoInterp::Smooth,
                },
                state::AutoPoint {
                    tick: ScoreTick(bar),
                    value: 100.0,
                    interp_to_next: state::AutoInterp::Linear,
                },
                state::AutoPoint {
                    tick: ScoreTick(bar * 2),
                    value: 20.0,
                    interp_to_next: state::AutoInterp::Step,
                },
                state::AutoPoint {
                    tick: ScoreTick(bar * 3),
                    value: 80.0,
                    interp_to_next: state::AutoInterp::Linear,
                },
            ],
        };
        // Smoothstep at u=0.25 -> u*u*(3 - 2u) = 0.0625 * 2.5 = 0.15625 -> 15.625
        let v_smooth_q = smooth_lane.evaluate(ScoreTick(bar / 4));
        assert!(
            (v_smooth_q - 15.625).abs() < 0.05,
            "Hermite smoothstep at u=0.25 must be 15.625, got {v_smooth_q:.3}"
        );
        // Linear at midpoint of [bar..2*bar] (100 -> 20) -> 60.0
        let v_lin_mid = smooth_lane.evaluate(ScoreTick(bar + bar / 2));
        assert!(
            (v_lin_mid - 60.0).abs() < 0.05,
            "Linear midpoint must be 60.0, got {v_lin_mid:.3}"
        );
        // Step inside [2*bar..3*bar) holds 20.0 until 3*bar
        let v_step = smooth_lane.evaluate(ScoreTick(bar * 2 + bar / 2));
        assert!(
            (v_step - 20.0).abs() < 0.05,
            "Step segment must hold 20.0, got {v_step:.3}"
        );

        // 4. Global `Auto` toggle (`A` shortcut) & per-owner `~N` toggle
        assert!(!st.show_all_automation);
        let owner = state::AutoOwner::Track("lead".into());
        assert!(!st.is_owner_automation_open(&owner));
        st.toggle_owner_automation(owner.clone());
        assert!(st.is_owner_automation_open(&owner));
        st.toggle_owner_automation(owner.clone());
        assert!(!st.is_owner_automation_open(&owner));

        // Pressing `A` outside Review rail toggles global automation
        let mut tx = rune::Tx::default();
        let a_ev = rune::KeyEvent {
            key: rune::Key::Text("a".into()),
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &a_ev, &mut tx));
        assert!(st.show_all_automation);
        assert!(st.is_owner_automation_open(&owner));

        // 5. GPU curve shape renders cleanly for both unipolar and bipolar curves
        let geom = st.camera.geometry(16.0, 0.0, 1000.0);
        let shape =
            lanes_view::build_automation_curve_shape(&smooth_lane, geom, 34.0, theme::accent());
        let _ = shape;

        // 6. Scene `auto-lanes` activates cleanly in Runtime without panicking
        let mut rt_st = st.clone();
        rt_st.viewport = (1680.0, 980.0);
        assert!(scenes::apply_scene(&mut rt_st, "auto-lanes"));
        assert!(rt_st.show_all_automation);
        let mut rt = Runtime::new(rt_st, view::desk_view, (1680.0, 980.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("arr-toggle-auto").is_some());
    }

    #[test]
    fn performed_note_contour_bends_wobbles_and_swells() {
        let at = ScoreTick(CANONICAL_PPQ * 4);
        let dur = ScoreTick(CANONICAL_PPQ * 4); // 4-beat sustained note (2.0s at 120bpm)

        // 1. Plain note with zero pitch/vibrato/slur/swell metadata returns None (fast flat rect!)
        assert!(
            state::sample_note_contour(at, dur, 2.0, None, None, None, &[]).is_none(),
            "plain uninflected notes must return None for fast flat-bar rendering"
        );

        // 2. Performed note with vibrato + slur glide + bend + expression swell + brightness
        let mut meta = muz_score::TonePerformanceMeta {
            bend_semitones: Some(1.5),
            ..Default::default()
        };
        meta.express.insert(
            "expression".into(),
            muz_score::ExpressCurve::Piecewise(vec![(0.0, 0.25), (0.5, 0.95), (1.0, 0.35)]),
        );
        meta.express.insert(
            "brightness".into(),
            muz_score::ExpressCurve::Piecewise(vec![(0.0, 0.2), (0.6, 0.9), (1.0, 0.4)]),
        );
        let pts = state::sample_note_contour(
            at,
            dur,
            2.0,
            Some(&meta),
            Some((5.5, 0.45, 0.25)), // 5.5 Hz, ±0.45 st vibrato after 0.25s delay
            Some((-3.0, 0.20)),      // slur up 3 semitones over first 20%
            &[(ScoreTick(at.0 + dur.0 / 2), 1.0)],
        )
        .expect("performed note must sample a multi-point contour");

        assert!(
            pts.len() >= 10,
            "contoured note must have >= 10 sample points, got {}",
            pts.len()
        );
        // Starts at -1.5 st (-3.0st slur entry + 1.5st bend) and climbs above +1st due to bend + vibrato
        assert!(
            pts.first().unwrap().pitch_offset_st <= -1.4,
            "slur entry must start below target pitch: {:?}",
            pts.first()
        );
        let max_pitch = pts
            .iter()
            .map(|p| p.pitch_offset_st)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            max_pitch > 1.0,
            "bend + vibrato must reach above +1.0 semitones, got {max_pitch:.2}"
        );
        // Thickness modulates clearly with expression swell (thin -> thick -> thin)
        let min_thick = pts
            .iter()
            .map(|p| p.thickness)
            .fold(f32::INFINITY, f32::min);
        let max_thick = pts
            .iter()
            .map(|p| p.thickness)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            min_thick < 0.75 && max_thick > 1.25,
            "expression swell must modulate ribbon thickness clearly: [{min_thick:.2}..{max_thick:.2}]"
        );
        // Brightness varies away from neutral 0.5
        let max_bright = pts
            .iter()
            .map(|p| p.brightness)
            .fold(f32::NEG_INFINITY, f32::max);
        assert!(
            max_bright > 0.75,
            "brightness contour must exceed 0.75, got {max_bright:.2}"
        );

        // 3. GPU-vector trapezoid ribbon helper populates Shape cleanly without panicking
        let shape = lanes_view::push_contoured_note_ribbon(
            rune::Shape::new(),
            &pts,
            40.0,
            340.0,
            40.0,
            10.0,
            3.5,
            2.0,
            78.0,
            theme::track(0),
            0.9,
        );
        let _ = shape;
    }

    #[test]
    fn sketch_box_select_marquee_and_replay_buffer_manipulation_work() {
        let src = r#"
piece sketch_marquee_noodle_test
tempo 120bpm
meter 4/4
form main:2
part lead in main : Poly {
  score {
    | C4:q E4:q G4:q C5:q | D4:q F4:q A4:q D5:q |
  }
}
track lead = lead -> synth.studio() -> master
"#;
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("sketch_marquee_noodle_test.mz");
        std::fs::write(&src_path, src).unwrap();
        let mut st = DeskState::load_default_or_path(Some(&src_path), true);
        st.shell.dock = Some(state::Dock::Sketch);
        st.sketch_load_full_piece();
        assert_eq!(st.sketch.notes.len(), 8);

        // 1. Box-select marquee selects ONLY the notes inside the dragged time + pitch box
        let grid_w = 800.0_f32; // 8 beats => 100 px/beat
        let row_h = 20.0_f32;
        let rows = st
            .sketch
            .describe_chromatic_rows_fitted(st.sketch.span.start, 3, 14);
        let row_midis: Vec<f64> = rows.iter().map(|r| r.midi_hint).collect();
        let y_for_midi = |m: f64| -> f32 {
            let ri = row_midis
                .iter()
                .position(|&rm| (rm - m).abs() < 0.5)
                .expect("midi row");
            ri as f32 * row_h + row_h * 0.5
        };

        // Drag box covering beats 0.0..2.5 and pitches C4 (60)..G4 (67) -> hits C4, E4, G4 (3 notes)
        let x0 = 5.0_f32;
        let x1 = 250.0_f32;
        let y_hi = y_for_midi(67.0);
        let y_lo = y_for_midi(60.0);
        st.sketch_view.marquee_base.clear();
        let sel_count = st.apply_sketch_marquee(x0, y_hi, x1, y_lo, grid_w, row_h, 0.0, &row_midis);
        assert_eq!(sel_count, 3, "box-select should select C4, E4, G4");

        // Shift+marquee preserves base selection and adds D5 (74) in bar 2
        st.sketch_view.marquee_base = st.sketch.selected_ids();
        let y_d5 = y_for_midi(74.0);
        let add_count = st.apply_sketch_marquee(
            690.0,
            y_d5 - 4.0,
            790.0,
            y_d5 + 4.0,
            grid_w,
            row_h,
            0.0,
            &row_midis,
        );
        assert_eq!(
            add_count, 4,
            "Shift+marquee should preserve prior 3 notes + add D5"
        );

        // Dragging selected moves ALL 4 box-selected notes up by +2 semitones together!
        let moved = st.sketch.drag_selected(0, 2, false);
        assert_eq!(moved, 4);

        // Escape clears Sketch selection before closing Sketch dock!
        assert!(st.handle_escape_step());
        assert_eq!(st.sketch.selected_count(), 0);
        assert_eq!(st.shell.dock, Some(state::Dock::Sketch));

        // 2. Score-mute toggle tracks by name cleanly
        assert!(!st.is_selected_track_score_muted());
        st.toggle_selected_track_score_mute();
        assert!(st.is_selected_track_score_muted());

        // 3. Replay buffer capture, visualization bounds, selection, quantize, transpose, trim, subset-to-sketch, clear
        let nid = st.selected_instrument_node().unwrap();
        let q = CANONICAL_PPQ;
        st.noodle.note_on(None, nid, 60, 100, ScoreTick(10_000));
        st.noodle.note_off(None, nid, 60, ScoreTick(q + 12_000));
        st.noodle.note_on(None, nid, 64, 110, ScoreTick(q + 5_000));
        st.noodle.note_off(None, nid, 64, ScoreTick(2 * q));
        st.noodle.note_on(None, nid, 67, 120, ScoreTick(2 * q));
        st.noodle.note_off(None, nid, 67, ScoreTick(3 * q));
        assert_eq!(st.noodle.captured.len(), 3);

        let (p_lo, p_hi) = st.noodle.visual_pitch_bounds();
        assert!(p_lo <= 58 && p_hi >= 69);

        // Quantize to 1/4 beat (CANONICAL_PPQ / 4)
        st.quantize_noodle_buffer();
        assert_eq!(st.noodle.captured[0].start_tick.0 % (q / 4), 0);

        // Select first 2 notes by tick range, transpose only selected +12 semitones
        let rsel = st
            .noodle
            .select_in_tick_range(ScoreTick(0), ScoreTick(q + q / 2), false);
        assert_eq!(rsel, 2);
        st.transpose_noodle_buffer(12);
        assert_eq!(st.noodle.captured[0].pitch_midi, 72);
        assert_eq!(st.noodle.captured[1].pitch_midi, 76);
        assert_eq!(
            st.noodle.captured[2].pitch_midi, 67,
            "unselected note must stay unchanged"
        );

        // Replay payload uses selected subset (2 notes)
        assert_eq!(st.noodle.replay_payload().len(), 2);

        // Send selected subset to Sketch -> commits 2 notes and keeps the 1 unselected note in buffer!
        let before_sketch = st.sketch.notes.len();
        st.capture_noodle_into_sketch();
        assert_eq!(st.sketch.notes.len(), before_sketch + 2);
        assert_eq!(st.noodle.captured.len(), 1);

        // Clear empties buffer completely
        st.clear_noodle_buffer();
        assert!(st.noodle.is_empty());

        // Render upgraded Keys + Replay Buffer + Sketch UI in Runtime and verify all controls present
        st.shell.keys_open = true;
        st.viewport = (1280.0, 800.0);
        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("kb-replay-roll").is_some());
        assert!(rt.presented("kb-mute-score-btn").is_none());
        assert!(rt.presented("compact-song-map-panel").is_some());
        assert!(rt.presented("dock-splitter").is_none());
        assert!(rt.presented("sketch-max-btn").is_none());
        assert!(rt.presented("sketch-mute-score-btn").is_some());
        assert!(rt.presented("sketch-canvas").is_some());
        assert!(rt.presented("lane-score-mute-0").is_none());
        rt.state.toggle_sketch();
        rt.invalidate();
        rt.frame(0.032);
        assert!(rt.presented("kb-mute-score-btn").is_some());
    }

    #[test]
    fn interactive_shell_opens_instantly_and_compiles_initial_piece_asynchronously() {
        let tmp = tempfile::tempdir().unwrap();
        let src_path = tmp.path().join("async_startup.mz");
        std::fs::write(
            &src_path,
            r#"
piece async_startup_piece
tempo 124bpm
meter 4/4
form main:4
part lead in main : Poly { score { | C4:w | E4:w | G4:w | C5:w | } }
track lead = lead -> synth.studio() -> master
"#,
        )
        .unwrap();

        let mut st = DeskState::load_shell_for_interactive(Some(&src_path), true);
        assert!(st.pending_initial_target.is_some());
        assert!(st.loading_piece_label.is_some());
        assert!(st.services.engine.is_none());

        st.start_runtime(None, true);
        assert!(st.pending_initial_target.is_none());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if st.poll_background_jobs() && st.loading_piece_label.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(st.document.topology.piece_name, "async_startup_piece");
        assert!(st.loading_piece_label.is_none());
        assert!(
            st.services.engine.is_some(),
            "engine must start once initial compile lands"
        );
        st.shutdown();
    }

    #[test]
    fn replay_buffer_right_edge_held_and_captured_notes_never_panic_on_clamp() {
        let mut st = DeskState::demo_session(true);
        st.shell.keys_open = true;
        st.viewport = (1280.0, 800.0);
        let nid = st.selected_instrument_node().expect("instrument node");
        let q = CANONICAL_PPQ;

        // Simulate noodling 16 bars into a piece with a captured note and a live held note right
        // at the far right edge of the Replay Buffer (previously triggered `f32::clamp` min > max).
        let base_tick = ScoreTick(16 * 4 * q);
        st.seek_to_tick(ScoreTick(base_tick.0 + q / 2));
        st.noodle.note_on(None, nid, 60, 100, base_tick);
        st.noodle
            .note_off(None, nid, 60, ScoreTick(base_tick.0 + q / 16));
        st.noodle
            .note_on(None, nid, 64, 110, ScoreTick(base_tick.0 + q / 2));

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("kb-replay-roll").is_some());

        // Also stress-test narrow compact layout with a single right-edge held note
        rt.state.noodle.captured.clear();
        rt.state.seek_to_tick(ScoreTick(base_tick.0 + q / 2 + 10));
        rt.state.viewport = (820.0, 620.0);
        rt.frame(0.032);
        rt.frame(0.048);
        assert!(rt.presented("kb-replay-roll").is_some());
    }

    #[test]
    fn piece_switch_pauses_old_piece_queues_play_and_shows_loading_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let piece_a = tmp.path().join("piece_a.mz");
        let piece_b = tmp.path().join("piece_b.mz");
        std::fs::write(
            &piece_a,
            "piece alpha_song\ntempo 120bpm\nmeter 4/4\nform main:4\npart lead in main : Poly { score { | C4:w | D4:w | E4:w | G4:w | } }\ntrack lead = lead -> synth.studio() -> master\n",
        )
        .unwrap();
        std::fs::write(
            &piece_b,
            "piece beta_song\ntempo 132bpm\nmeter 4/4\nform main:4\npart lead in main : Poly { score { | A4:w | G4:w | E4:w | C4:w | } }\ntrack lead = lead -> synth.studio() -> master\n",
        )
        .unwrap();

        let mut st = DeskState::load_project_dir(&piece_a, true);
        st.transport.playing = true;
        st.open_piece_path(&piece_b);

        // Immediately paused old piece and entered switching state
        assert!(
            !st.transport.playing,
            "opening a new piece must immediately pause the old piece"
        );
        assert!(
            st.is_piece_loading(),
            "piece must report loading during compile"
        );

        // Pressing Play / Space while switching queues playback instead of resuming the old piece
        st.toggle_play();
        assert!(
            !st.transport.playing,
            "pressing Play during piece switch must NOT resume playing the old piece"
        );
        assert!(
            st.transport.play_when_ready,
            "pressing Play during piece switch must queue auto-play when ready"
        );

        // Switching scrim & banner must render cleanly in the Arrangement stage
        let mut rt = Runtime::new(st, view::desk_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("piece-loading-overlay").is_some());
        assert!(rt.presented("piece-loading-banner").is_some());

        // Wait for async compilation of piece_b to complete -> auto-starts playback!
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if rt.state.poll_background_jobs() && !rt.state.is_piece_loading() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(rt.state.document.topology.piece_name, "beta_song");
        assert!(
            rt.state.transport.playing,
            "queued play_when_ready must auto-start playback once the new piece is ready"
        );
        assert!(!rt.state.transport.play_when_ready);
        rt.state.shutdown();
    }

    #[test]
    fn sketch_protects_holds_until_this_window_is_explicitly_trimmed() {
        use muz_types::{CANONICAL_PPQ as Q, TickSpan};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("holds.mz");
        std::fs::write(
            &path,
            "piece holds
tempo 120bpm
meter 4/4
form main:2
part held in main : Poly { score { | c4:w | d4:w | } }
track held = held -> synth.studio() -> master
",
        )
        .unwrap();
        let mut st = DeskState::load_project_dir(&path, true);
        st.shell.dock = Some(Dock::Sketch);
        st.shell.keys_open = true;
        st.qwerty_armed = true;
        st.sketch_set_span(TickSpan {
            start: ScoreTick(Q),
            end: ScoreTick(8 * Q),
        });
        assert_eq!(st.sketch.incoming_sustains.len(), 1);
        assert!(st.sketch.to_score_override_op().is_err());
        st.viewport = (1280., 720.);
        let mut rt = Runtime::new(st, view::desk_view, (1280., 720.), Env::new(true, 1.0));
        rt.frame(0.);
        rt.frame(0.016);
        for key in [
            "sketch-policy-btn",
            "sketch-mute-score-btn",
            "toggle-qwerty-keys",
        ] {
            assert_unclipped_control(&rt.elements(), key, 1280., 720., "combined");
        }
        rt.state.toggle_boundary_policy();
        assert!(rt.state.sketch.to_score_override_op().is_ok());
        rt.state.sketch_set_span(TickSpan {
            start: ScoreTick(2 * Q),
            end: ScoreTick(8 * Q),
        });
        assert!(rt.state.sketch.to_score_override_op().is_err());
    }

    #[test]
    fn vocal_tracks_display_lyrics_inline_top_bar_sketch_and_clickable_inspector_phrases() {
        let tmp = tempfile::tempdir().unwrap();
        let vocal_piece = tmp.path().join("vocal_parity.mz");
        std::fs::write(
            &vocal_piece,
            r#"
piece vocal_parity_test
tempo 120bpm
meter 4/4
form main:4
part lead_vox in main : Vocal(voice = "alto", mode = Melody) {
    score { | c4:q d4:q e4:q g4:q | a4:h r:h | c5:q b4:q a4:h | g4:w | }
    lyrics "wa- ter falls ~ | high | sha- dows fade | home"
}
part harm_vox in main : Vocal(voice = "soprano", mode = Melody) {
    score { | e4:h g4:h | c5:h r:h | e4:h d4:h | c4:w | }
    lyrics "ah ~ | ooh | ah ~ | ooh"
}
track lead_vox = lead_vox -> vocal.synth() -> master
track harm_vox = harm_vox -> vocal.synth() -> master
"#,
        )
        .unwrap();

        let mut st = DeskState::load_project_dir(&vocal_piece, true);
        assert!(st.vocals.has_vocals());
        assert!(st.vocals.has_lyrics());
        assert_eq!(st.vocals.tracks.len(), 2);

        let lead = st.vocals.track_by_index(0).expect("lead vocal track");
        assert_eq!(lead.voice, "alto");
        assert!(
            lead.syllables.iter().any(|s| s.text == "wa-"),
            "hyphenated syllable text should be preserved: {:?}",
            lead.syllables
        );
        assert!(
            lead.phrases.len() >= 2,
            "half-note rest (1.0s > 0.5s breath gap) must split breath-delimited phrases: {:?}",
            lead.phrases
        );
        assert!(
            lead.phrases[0].sung_text.contains("water falls"),
            "sung() must join hyphenated syllables in phrase display: {:?}",
            lead.phrases[0].sung_text
        );

        // Lead-over-harmony priority at tick 0 -> picks lead_vox's phrase
        let line0 = st
            .vocals
            .line_at(ScoreTick::ZERO)
            .expect("live lyric line at tick 0");
        assert!(line0.starts_with("♪ water falls"), "got: {line0}");

        // Seeking to phrase 2 updates playhead and live lyric text
        let p1_tick = lead.phrases[1].start_tick;
        st.seek_to_tick(p1_tick);
        let line1 = st
            .vocals
            .line_at(p1_tick)
            .expect("live lyric line at phrase 2");
        assert!(line1.contains("shadows fade"), "got: {line1}");

        // Render full UI with Inspector open and verify top-bar lyric, lane badge, and clickable phrases
        st.select_track(0);
        st.shell.rail = Some(state::Rail::Inspector);
        st.viewport = (1680.0, 980.0);
        let mut rt = Runtime::new(st, view::desk_view, (1680.0, 980.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented("top-live-lyric").is_some());
        assert!(rt.presented("lane-vocal-badge-0").is_some());
        assert!(rt.presented("insp-vocal-card-0").is_some());
        assert!(rt.presented("insp-vocal-phrase-0-0").is_some());
        assert!(rt.presented("insp-vocal-phrase-0-1").is_some());

        assert_eq!(rt.presented("lane-row-0").unwrap().0[3], 180.0);
        assert_eq!(rt.presented("lane-row-1").unwrap().0[3], 180.0);
        let boxes: Vec<_> = (0..8)
            .map(|i| rt.presented(&format!("voc-syllable-0-{i}")).unwrap().0)
            .collect();
        for (i, [x, y, w, h]) in boxes.iter().copied().enumerate() {
            for [a, b, c, d] in boxes.iter().copied().skip(i + 1) {
                assert!(x + w <= a || a + c <= x || y + h <= b || b + d <= y);
            }
        }
        rt.state.set_lane_height("lead_vox", 34.0);
        rt.invalidate();
        for _ in 0..60 {
            rt.frame(0.016);
        }
        assert_eq!(rt.presented("lane-row-0").unwrap().0[3], 34.0);
        assert_eq!(rt.presented("lane-row-1").unwrap().0[3], 180.0);

        // Also verify embedded `examples/centrifuge_band.mz` extracts its vocal track cleanly
        let demo = DeskState::demo_session(true);
        assert!(
            demo.vocals.has_vocals() && demo.vocals.has_lyrics(),
            "embedded centrifuge_band.mz should surface its vocal track and lyrics"
        );
    }

    /// Assert that element `key` is mounted, sits inside `(vw, vh)`, and its unclipped `rect`
    /// is not clipped by any ancestor (`visible` matches `rect` within `1.5px`).
    fn assert_unclipped_control(
        elems: &[rune::runtime::ElementInfo],
        key: &str,
        vw: f32,
        vh: f32,
        ctx: &str,
    ) {
        let el = elems
            .iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("control `{key}` missing ({ctx})"));
        let r = el.rect;
        let v = el.visible;
        assert!(
            r[2] > 1.0 && r[3] > 1.0,
            "control `{key}` collapsed to zero size ({ctx}): rect={r:?}"
        );
        assert!(
            r[0] >= -1.0 && r[1] >= -1.0 && r[0] + r[2] <= vw + 1.0 && r[1] + r[3] <= vh + 1.0,
            "control `{key}` overflowed viewport {vw}x{vh} ({ctx}): rect={r:?}"
        );
        assert!(
            (v[0] - r[0]).abs() <= 1.5
                && (v[1] - r[1]).abs() <= 1.5
                && (v[2] - r[2]).abs() <= 1.5
                && (v[3] - r[3]).abs() <= 1.5,
            "control `{key}` clipped by parent ({ctx}): rect={r:?} visible={v:?}"
        );
    }

    #[test]
    fn phase2_zero_clipping_and_exact_layout_budget_across_viewports() {
        // 1. Verify exact mathematical containment invariants of `DeskLayout::compute`
        //    across all viewport sizes (including 640x480 headless floor) and panel combos.
        for &(vw, vh) in &[
            (640.0f32, 480.0f32),
            (800.0, 560.0),
            (800.0, 600.0),
            (1024.0, 720.0),
            (1280.0, 800.0),
            (1420.0, 860.0),
            (1440.0, 900.0),
            (1920.0, 1080.0),
        ] {
            for drawer in [false, true] {
                for dock in [None, Some(Dock::Mix), Some(Dock::Flow), Some(Dock::Sketch)] {
                    for rail in [None, Some(Rail::Review), Some(Rail::Inspector)] {
                        for keys_open in [false, true] {
                            let l = DeskLayout::compute(
                                (vw, vh),
                                drawer,
                                None,
                                Stage::Timeline,
                                dock,
                                rail,
                                keys_open,
                                0.46,
                                false,
                            );
                            let h_gaps = f32::from(l.drawer_w > 0.0) + f32::from(l.right_w > 0.0);
                            let h_total =
                                l.drawer_w + l.center_w + l.right_w + 2.0 * l.pad + h_gaps * l.gap;
                            assert!(
                                h_total <= l.vw + 0.5,
                                "horizontal budget exceeded at {vw}x{vh} (drawer={drawer}, rail={rail:?}): {h_total} > {}",
                                l.vw
                            );
                            let keys_gap = if keys_open { l.gap } else { 0.0 };
                            let v_total = l.stage_h + l.splitter_h + l.dock_h + keys_gap + l.keys_h;
                            assert!(
                                v_total <= l.body_h + 0.5,
                                "vertical budget exceeded at {vw}x{vh} (dock={dock:?}, keys={keys_open}): {v_total} > {}",
                                l.body_h
                            );
                            assert!(
                                l.bar_h + l.status_h + 2.0 * l.pad + l.body_h <= l.vh + 0.5,
                                "window vertical budget exceeded at {vw}x{vh}"
                            );
                            if vw < 860.0 && drawer && rail.is_some() {
                                assert_eq!(
                                    l.drawer_w, 0.0,
                                    "below 860px with both Library and rail open, Library must yield"
                                );
                            }
                        }
                    }
                }
            }
        }

        // 2. Worst-case UI state across 800x600, 1024x720, 1280x800, 1440x900, 1920x1080:
        //    Library + Review (A/B/X active) + Mix (unsaved edits) + Keys (captured replay notes)
        //    + vocal lyrics + compile diagnostics + pending update!
        let mut base = DeskState::demo_session(true);
        // Stage an unsaved mix edit so inline Save/Reset actions appear in Mix header
        if !base.strips.is_empty() {
            base.set_strip_gain_db(0, -4.5, false);
        }
        scenes::apply_scene(&mut base, "review-abx");
        base.library.drawer_open = true;
        base.shell.dock = Some(Dock::Mix);
        base.shell.keys_open = true;
        // Populate captured replay notes in Keys so replay controls & Send to Sketch are active
        let nid = base
            .strips
            .first()
            .map(|s| s.node_id)
            .unwrap_or(muz_types::NodeId(0));
        base.noodle.note_on(None, nid, 60, 108, ScoreTick(0));
        base.noodle
            .note_off(None, nid, 60, ScoreTick(CANONICAL_PPQ));
        base.noodle
            .note_on(None, nid, 64, 108, ScoreTick(CANONICAL_PPQ));
        base.noodle
            .note_off(None, nid, 64, ScoreTick(CANONICAL_PPQ * 2));
        // Add a compile diagnostic AND pending workspace update + vocal synth chip simultaneously
        base.compile_diagnostics.push(muz_types::Diagnostic::new(
            muz_types::DiagCode::E0102,
            "piece.mz",
            muz_types::ByteSpan { start: 0, end: 5 },
            "unexpected token",
        ));
        let mut vocals = crate::vocals::VocalProgress::new(&base.vocals);
        vocals.total = 327;
        vocals.ready = 198;
        vocals.elapsed = 742;
        base.vocal_progress = Some(vocals);
        base.register_bg_job(state::BgJobKind::Vocals, String::new());
        base.document.pending_workspace = Some(Box::new(state::PreparedSource::prepare(
            base.document.workspace.clone(),
        )));
        base.transport.playback_source_mode = state::PlaybackSourceMode::Bounce;
        base.gates_report = Some(state::DeskGatesReport {
            source_generation: base.document.source_generation,
            passed: 2,
            failed: 1,
            warnings: 0,
            unverified: 0,
            metrics: vec![],
        });
        base.suggest_bounce_prompt = true;

        base.document.topology.piece_name = "extended_orchestral_chamber_sketch_revision_12".into();

        for &(vw, vh) in &[
            (800.0f32, 600.0f32),
            (1024.0, 720.0),
            (1280.0, 800.0),
            (1420.0, 860.0),
            (1440.0, 900.0),
            (1520.0, 900.0),
            (1640.0, 920.0),
            (1920.0, 1080.0),
        ] {
            let ctx = format!("worst-case Mix+Keys+Review+Library @ {vw}x{vh}");
            let mut st = base.clone();
            st.viewport = (vw, vh);
            st.sync_live_bindings();
            let mut rt = Runtime::new(st, view::desk_view, (vw, vh), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(0.016);
            let elems = rt.elements();

            for key in [
                "top-vocal-synth",
                "status-cancel-job",
                "toggle-mix",
                "toggle-flow",
                "toggle-sketch",
                "toggle-keys",
                "toggle-source",
                "toggle-review",
                "status-bar",
                "status-cpu-readout",
                "status-bounce-badge",
                "status-engine-btn",
                "status-gates-btn",
                "status-diagnostics-btn",
                "status-shortcuts",
                "underrun-bounce-prompt",
                "underrun-use-bounce",
                "underrun-dismiss",
                "abx-A",
                "abx-B",
                "abx-X",
                "abx-reveal",
                "abx-back-live",
                "mix-src-auto",
                "mix-src-live",
                "mix-src-bounce",
                "mix-apply-all",
                "mix-discard-all",
                "mixer-close-btn",
                "strip-M-0",
                "strip-S-0",
                "kb-capture-btn",
                "kb-close-btn",
            ] {
                assert_unclipped_control(&elems, key, vw, vh, &ctx);
            }

            // Switch dock to Sketch at the same viewport (with Review + Library + Keys open!)
            let sketch_ctx = format!("worst-case Sketch+Keys+Review+Library @ {vw}x{vh}");
            rt.state.shell.dock = Some(Dock::Sketch);
            rt.state.reload_sketch_for_target(false);
            rt.state.sync_live_bindings();
            rt.invalidate();
            rt.frame(0.016);
            let sketch_elems = rt.elements();
            for key in [
                "toggle-source",
                "toggle-review",
                "sketch-stage",
                "sketch-zoom-in",
                "sketch-close-btn",
                "abx-back-live",
                "kb-close-btn",
            ] {
                assert_unclipped_control(&sketch_elems, key, vw, vh, &sketch_ctx);
            }

            // Verify Arrangement header zoom controls never clip when Arrangement is visible
            let arr_ctx = format!("Arrangement+Review+Library @ {vw}x{vh}");
            rt.state.shell.dock = None;
            rt.state.shell.keys_open = false;
            rt.state.sync_live_bindings();
            rt.invalidate();
            rt.frame(0.016);
            let arr_elems = rt.elements();
            for key in [
                "arr-zoom-out",
                "arr-zoom-reset",
                "arr-zoom-in",
                "abx-back-live",
            ] {
                assert_unclipped_control(&arr_elems, key, vw, vh, &arr_ctx);
            }

            // Verify Flow dock header & Source stage header never clip their close buttons
            let flow_ctx = format!("Flow+Review+Library @ {vw}x{vh}");
            rt.state.shell.dock = Some(Dock::Flow);
            rt.state.sync_live_bindings();
            rt.invalidate();
            rt.frame(0.016);
            assert_unclipped_control(&rt.elements(), "flow-close-btn", vw, vh, &flow_ctx);

            let src_ctx = format!("Source+Review+Library @ {vw}x{vh}");
            rt.state.shell.stage = Stage::Source;
            rt.state.sync_live_bindings();
            rt.invalidate();
            rt.frame(0.016);
            assert_unclipped_control(&rt.elements(), "source-close-btn", vw, vh, &src_ctx);
        }
    }

    #[test]
    fn phase2_virtual_rows_repaint_on_flow_mutations_and_same_line_source_edit() {
        // 1. FlowMode::List must repaint mounted rows immediately on M/S, selection, Freeze, and CPU changes!
        let mut st = DeskState::demo_session(true);
        scenes::apply_scene(&mut st, "signal-flow");
        st.viewport = (1440.0, 900.0);
        let track0_id = st.strips[0].id.clone();
        let track0_nid = st.strips[0].node_id;
        let track0_chain = st.strips[0].chain_nodes[0];

        let mut rt = Runtime::new(st, view::desk_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let mute_fill_before = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("fl-M-0"))
            .expect("fl-M-0 mounted")
            .fill;
        let solo_fill_before = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("fl-S-0"))
            .expect("fl-S-0 mounted")
            .fill;

        // Toggle Mute -> fill must repaint immediately
        rt.state.toggle_mute(0);
        rt.invalidate();
        rt.frame(0.016);
        let mute_fill_after = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("fl-M-0"))
            .expect("fl-M-0 mounted after mute")
            .fill;
        assert_ne!(
            mute_fill_before, mute_fill_after,
            "Flow List M toggle must repaint immediately"
        );

        // Toggle Solo -> fill must repaint immediately
        rt.state.toggle_solo(0);
        rt.invalidate();
        rt.frame(0.016);
        let solo_fill_after = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("fl-S-0"))
            .expect("fl-S-0 mounted after solo")
            .fill;
        assert_ne!(
            solo_fill_before, solo_fill_after,
            "Flow List S toggle must repaint immediately"
        );

        // Change Freeze state to Queued -> Freezing(42) -> Frozen -> OutOfDate -> Failed and verify text repaints!
        for (status, expected_txt) in [
            (FreezeStatus::Queued, "Queued"),
            (FreezeStatus::Freezing(42), "Freezing 42%"),
            (FreezeStatus::Frozen, "Frozen"),
            (FreezeStatus::OutOfDate, "Out of date"),
            (FreezeStatus::Failed("err".into()), "Failed"),
        ] {
            rt.state.freeze_states.insert(track0_id.clone(), status);
            rt.invalidate();
            rt.frame(0.016);
            assert!(
                rt.elements()
                    .iter()
                    .any(|e| e.text.as_deref() == Some(expected_txt)),
                "Flow List must repaint Freeze state `{expected_txt}` immediately"
            );
        }

        // Update CPU measurement -> rendered CPU % text must repaint immediately
        rt.state.node_cpu_pct.insert(track0_chain, 27.4);
        rt.state.selection.device = Some(track0_nid);
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains("27.4%"))),
            "Flow List must repaint CPU percentage immediately"
        );

        // 2. Stage::Source must repaint mounted lines on a same-line-count edit that bumps source_generation!
        rt.state.shell.stage = Stage::Source;
        rt.state.shell.source_tab = SourceTab::Source;
        let active_path = rt
            .state
            .active_source_entry()
            .map(|(p, _)| p.clone())
            .expect("active source file");
        let original = rt.state.document.workspace.source.files[&active_path].clone();
        let line_count = original.lines().count();
        rt.invalidate();
        rt.frame(0.016);

        let edited = format!(
            "// PHASE2_UNIQUE_MARKER_777\n{}",
            original.lines().skip(1).collect::<Vec<_>>().join("\n")
        );
        assert_eq!(
            edited.lines().count(),
            line_count,
            "test requires same line count"
        );
        rt.state.document.workspace.set_source(active_path, edited);
        rt.state.document.source_generation = rt.state.document.source_generation.wrapping_add(1);
        rt.invalidate();
        rt.frame(0.016);

        assert!(
            rt.elements().iter().any(|e| {
                e.text
                    .as_deref()
                    .is_some_and(|t| t.contains("PHASE2_UNIQUE_MARKER_777"))
            }),
            "Stage::Source must repaint mounted virtual rows on same-line-count source_generation bump"
        );
    }

    #[test]
    fn phase2_livebar_meters_stay_inside_wells_at_full_scale() {
        for &(vw, vh) in &[(1280.0f32, 800.0f32), (1680.0, 980.0)] {
            let mut st = DeskState::demo_session(true);
            scenes::apply_scene(&mut st, "mix-view");
            st.viewport = (vw, vh);
            // Drive peak = 1.0 (and hot 1.4) across master and every strip!
            st.telemetry.master_peak_l = 1.0;
            st.telemetry.master_peak_r = 1.4;
            for i in 0..st.telemetry.strip_peak_l.len() {
                st.telemetry.strip_peak_l[i] = 1.0;
                st.telemetry.strip_peak_r[i] = 1.4;
            }
            st.sync_live_bindings();
            let l = st.layout();

            // Exact alignment between LiveBar live rect values and DeskLayout dimensions
            assert!(
                (st.live.lane_l[0].rect.get()[2] - l.lane_meter_w).abs() < 0.01,
                "lane meter fill width ({}) must exactly match DeskLayout.lane_meter_w ({})",
                st.live.lane_l[0].rect.get()[2],
                l.lane_meter_w
            );
            assert!(
                (st.live.strip_l[0].rect.get()[3] - l.fader_h).abs() < 0.01,
                "strip meter fill height ({}) must exactly match DeskLayout.fader_h ({})",
                st.live.strip_l[0].rect.get()[3],
                l.fader_h
            );
            assert!(
                (st.live.master_l.rect.get()[3] - l.fader_h).abs() < 0.01,
                "master meter fill height ({}) must exactly match DeskLayout.fader_h ({})",
                st.live.master_l.rect.get()[3],
                l.fader_h
            );
            assert!(
                (st.live.master_bar_l.rect.get()[2] - l.top_master_w).abs() < 0.01,
                "top master meter fill width must match DeskLayout.top_master_w"
            );

            // Render in headless Rune and verify rendered meter fills sit strictly inside their parent wells
            let mut rt = Runtime::new(st, view::desk_view, (vw, vh), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(0.016);
            let elems = rt.elements();

            // Every element inside a strip-fader / meter well must have rect <= parent rect
            for (idx, el) in elems.iter().enumerate() {
                if let Some(pidx) = el.parent
                    && let Some(parent) = elems.get(pidx)
                {
                    let is_h_well = (parent.rect[2] - l.lane_meter_w).abs() < 0.5
                        && (parent.rect[3] - 4.0).abs() < 0.5;
                    let is_v_well = (parent.rect[2] - 6.0).abs() < 0.5
                        && (parent.rect[3] - l.fader_h).abs() < 0.5;
                    if is_h_well || is_v_well {
                        assert!(
                            el.rect[0] >= parent.rect[0] - 0.5
                                && el.rect[1] >= parent.rect[1] - 0.5
                                && el.rect[0] + el.rect[2] <= parent.rect[0] + parent.rect[2] + 0.5
                                && el.rect[1] + el.rect[3] <= parent.rect[1] + parent.rect[3] + 0.5,
                            "meter fill #{idx} overflowed well at {vw}x{vh}: child={:?} parent={:?}",
                            el.rect,
                            parent.rect
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn phase2_gapless_cue_diagnostics_popover_broken_rows_sketch_draft_and_no_arg_scan() {
        // 1. No-arg launch (`load_shell_for_interactive(None, true)`) must render "Scanning library…"
        //    and NEVER blank "Switching to " or "Compiling …".
        let mut no_arg = DeskState::load_shell_for_interactive(None, true);
        no_arg.library.drawer_open = true;
        no_arg.viewport = (1280.0, 800.0);
        no_arg.sync_live_bindings();
        let mut rt_scan = Runtime::new(
            no_arg,
            view::desk_view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        rt_scan.frame(0.0);
        rt_scan.frame(0.016);
        let scan_elems = rt_scan.elements();
        assert!(
            scan_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("Scanning library…")),
            "no-arg launch must show `Scanning library…`"
        );
        for e in &scan_elems {
            if let Some(txt) = &e.text {
                assert!(
                    txt != "Switching to "
                        && txt != "Compiling …"
                        && txt != "No .mz pieces discovered.",
                    "no-arg scanning launch rendered forbidden placeholder `{txt}`"
                );
            }
        }

        // 2. Diagnostics popover: multiple diagnostics with code + file:line, plus bg_job_errors,
        //    and clicking jumps Stage::Source straight to the diagnostic's line.
        let mut st = DeskState::demo_session(true);
        st.viewport = (1280.0, 800.0);
        let active_path = st
            .active_source_entry()
            .map(|(p, _)| p.clone())
            .expect("active source path");
        let src_text = st.document.workspace.source.files[&active_path].clone();
        // Find byte offset of line 3 (0-based line 2)
        let line3_offset = src_text
            .match_indices('\n')
            .nth(1)
            .map(|(i, _)| (i + 1) as u32)
            .unwrap_or(0);
        st.compile_diagnostics = vec![
            muz_types::Diagnostic::new(
                muz_types::DiagCode::E0102,
                active_path.to_string_lossy(),
                muz_types::ByteSpan { start: 0, end: 4 },
                "first syntax error",
            ),
            muz_types::Diagnostic::new(
                muz_types::DiagCode::E0201,
                active_path.to_string_lossy(),
                muz_types::ByteSpan {
                    start: line3_offset,
                    end: line3_offset + 4,
                },
                "second semantic error on line 3",
            ),
        ];
        st.bg_job_errors.push(state::BgJobError {
            job: None,
            kind: state::BgJobKind::Bounce,
            message: "render pass cancelled".into(),
            cause: None,
        });
        st.shell.show_diagnostics_popover = true;
        st.sync_live_bindings();

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        let diag_elems = rt.elements();
        assert!(rt.presented("status-diagnostics-btn").is_some());
        assert!(rt.presented("diagnostics-popover").is_some());
        assert!(rt.presented("diag-item-0").is_some());
        assert!(rt.presented("diag-item-1").is_some());
        assert!(rt.presented("bg-err-item-0").is_some());
        assert!(
            diag_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("E0102"))
        );
        assert!(
            diag_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("E0201"))
        );
        assert!(
            diag_elems
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.ends_with(":3"))),
            "diagnostic location must display file:3"
        );
        assert!(
            diag_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("second semantic error on line 3"))
        );

        // Clicking diag-item-1 jumps Stage::Source to line 3 (0-based 2) and closes popover
        let (cx, cy) = rt.find("diag-item-1").expect("diag-item-1 clickable");
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.016);
        assert_eq!(rt.state.shell.stage, Stage::Source);
        assert_eq!(rt.state.shell.source_focus_line, Some(2));
        assert!(!rt.state.shell.show_diagnostics_popover);

        // Dismiss background job error
        rt.state.dismiss_bg_job_error(0);
        assert!(rt.state.bg_job_errors.is_empty());

        // 3. Engine popover opens from status bar and dismisses cleanly on Escape
        rt.state.shell.show_engine_popover = true;
        rt.invalidate();
        rt.frame(0.016);
        assert!(rt.presented("engine-popover").is_some());
        assert!(rt.presented("engine-output").is_some());
        assert!(rt.presented("engine-document").is_some());
        assert!(rt.presented("status-auto-reload").is_some());
        assert!(rt.presented("status-perfect-seek").is_some());
        assert!(rt.state.handle_escape_step());
        assert!(!rt.state.shell.show_engine_popover);

        // 4. Gapless compatible switch shows non-blocking pill (NO dimming overlay!) in both
        //    Stage::Source and Stage::Timeline, and Cancel clears it cleanly.
        rt.state.pending_switch_target = Some(std::path::PathBuf::from("/tmp/alt_mix.mz"));
        rt.state.loading_piece_label = Some("alt_mix.mz".into());
        rt.state.is_compatible_switch = true;
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.presented("piece-gapless-pill").is_some(),
            "gapless switch must show non-blocking pill in Stage::Source"
        );
        assert!(
            rt.presented("piece-loading-overlay").is_none(),
            "gapless switch must NOT dim Stage::Source"
        );
        rt.state.shell.stage = Stage::Timeline;
        rt.invalidate();
        rt.frame(0.016);
        assert!(rt.presented("piece-gapless-pill").is_some());
        assert!(rt.presented("piece-loading-overlay").is_none());
        assert!(rt.presented("loading-cancel-btn").is_some());

        // Incompatible switch shows width-capped card (<= 480px) + Cancel in BOTH stages
        rt.state.is_compatible_switch = false;
        rt.invalidate();
        rt.frame(0.016);
        let (card_rect, _) = rt
            .presented("piece-loading-banner")
            .expect("full switch card in Timeline");
        assert!(
            card_rect[2] <= 482.0,
            "loading card must be width-capped <= 480px, got {}",
            card_rect[2]
        );
        rt.state.shell.stage = Stage::Source;
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.presented("piece-loading-overlay").is_some(),
            "unified loading overlay must render in Stage::Source too"
        );
        rt.state.cancel_piece_switch();
        assert!(!rt.state.is_piece_loading());
        assert!(rt.state.pending_switch_target.is_none());

        // 5. Sketch kept-draft notice surfaces kept_draft_target cleanly
        rt.state.shell.stage = Stage::Timeline;
        rt.state.shell.dock = Some(Dock::Sketch);
        rt.state.sketch_view.pinned_notice = None;
        rt.state.sketch_view.kept_draft_target =
            Some(std::path::PathBuf::from("/proj/draft_take.mz"));
        rt.invalidate();
        rt.frame(0.016);
        assert!(rt.presented("sketch-kept-draft-banner").is_some());
        assert!(rt.presented("sketch-jump-kept-draft").is_some());
        assert!(rt.presented("sketch-dismiss-kept-draft").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Unsaved draft kept on draft_take.mz"))
        );

        // 6. Broken library rows render error badge & tooltip cleanly
        let broken_path = std::path::PathBuf::from("/proj/broken_etude.mz");
        let broken_entry = library::LibraryEntry {
            name: "broken_etude.mz".into(),
            path: broken_path.clone(),
            root: std::path::PathBuf::from("/proj"),
            category: "proj".into(),
            is_dir: false,
            archived: false,
            open_requests: 0,
            modified: std::time::UNIX_EPOCH,
            health: library::EntryHealth::Broken("unexpected token at line 4".into()),
        };
        let index = library::LibraryIndex {
            entries: vec![broken_entry],
            folders: Vec::new(),
            watched_dirs: std::collections::BTreeMap::new(),
        };
        rt.state.library.install(index, Some(Path::new("/proj")));
        rt.state.library.drawer_open = true;
        rt.invalidate();
        rt.frame(0.016);
        let lib_elems = rt.elements();
        assert!(
            lib_elems.iter().any(|e| e
                .help
                .as_deref()
                .is_some_and(|h| h.contains("Broken:") && h.contains("unexpected token"))),
            "broken library row must surface error tooltip"
        );
        assert!(
            lib_elems.iter().any(|e| e.text.as_deref() == Some("err")),
            "broken library row must show red error indicator tag"
        );
    }

    #[test]
    fn phase3_keyboard_consistency_abx_gate_esc_cap_ctrl_backtick_and_qwerty_toggle() {
        let mut st = DeskState::demo_session(true);
        let mut tx = rune::Tx::default();

        // 1. With Rail::Review open on Notes/Edits and NO ABX clips loaded, `A` must toggle
        //    automation curves rather than hijacking into ABX switching!
        st.shell.rail = Some(Rail::Review);
        st.shell.review_tab = state::ReviewTab::Notes;
        st.abx.compare_active = false;
        st.abx = Default::default();
        st.abx.active = AbxSide::B;
        assert!(!st.show_all_automation);
        let a_ev = rune::KeyEvent {
            key: rune::Key::Text("a".into()),
            mods: rune::Mods::default(),
        };
        assert!(keys::on_key(&mut st, &a_ev, &mut tx));
        assert!(
            st.show_all_automation,
            "`A` must toggle automation when Review is open without ABX clips"
        );
        assert_eq!(
            st.abx.active,
            AbxSide::B,
            "`A` must NOT switch ABX side when no ABX clips are loaded"
        );

        // Once ABX clips are loaded, `A`/`B`/`X` switch ABX candidates cleanly
        st.abx.scene_pair();
        assert!(keys::on_key(&mut st, &a_ev, &mut tx));
        assert_eq!(st.abx.active, AbxSide::A);
        assert!(
            st.show_all_automation,
            "automation toggle must stay untouched while ABX clips are loaded"
        );

        // 2. Repeated Esc caps at clearing selection (NEVER closing Library drawer, dock, or rail)
        st.library.drawer_open = true;
        st.shell.dock = Some(Dock::Mix);
        st.shell.rail = Some(Rail::Review);
        st.shell.show_shortcuts_popup = true;
        st.qwerty_armed = true;
        st.set_bar_selection(Some(TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 4),
        }));
        assert!(st.handle_escape_step()); // closes shortcuts popup
        assert!(!st.shell.show_shortcuts_popup);
        assert!(st.handle_escape_step()); // disarms QWERTY
        assert!(!st.qwerty_armed);
        assert!(st.handle_escape_step()); // clears bar selection
        assert!(st.selection.bars.is_none());
        assert!(!st.handle_escape_step()); // stops cleanly!
        assert!(
            st.library.drawer_open,
            "Esc must never close Library drawer"
        );
        assert_eq!(st.shell.dock, Some(Dock::Mix), "Esc must never close dock");
        assert_eq!(
            st.shell.rail,
            Some(Rail::Review),
            "Esc must never close rail"
        );

        // 3. Ctrl+4 and Shift+K toggle Keys strip reliably even while QWERTY is armed
        st.shell.keys_open = true;
        st.qwerty_armed = true;
        let ctrl_4 = rune::KeyEvent {
            key: rune::Key::Command('4'),
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        };
        assert!(keys::on_key(&mut st, &ctrl_4, &mut tx));
        assert!(
            !st.shell.keys_open,
            "Ctrl+4 must close Keys even when QWERTY armed"
        );
        assert!(!st.qwerty_armed);
        assert!(keys::on_key(&mut st, &ctrl_4, &mut tx));
        assert!(
            st.shell.keys_open && st.qwerty_armed,
            "Ctrl+4 must reopen Keys"
        );

        let shift_k = rune::KeyEvent {
            key: rune::Key::Text("K".into()),
            mods: rune::Mods {
                shift: true,
                ..Default::default()
            },
        };
        assert!(keys::on_key(&mut st, &shift_k, &mut tx));
        assert!(
            !st.shell.keys_open,
            "Shift+K must toggle Keys off even when QWERTY armed"
        );

        // 4. Ctrl+` switches back to previous_target_path
        let tmp = tempfile::tempdir().unwrap();
        let piece_a = tmp.path().join("mix_a.mz");
        let piece_b = tmp.path().join("mix_b.mz");
        std::fs::write(&piece_a, minimal_piece_src("mix_a")).unwrap();
        std::fs::write(&piece_b, minimal_piece_src("mix_b")).unwrap();
        st.open_piece_path_sync(&piece_a);
        st.open_piece_path_sync(&piece_b);
        assert_eq!(
            st.previous_target_path.as_deref(),
            Some(library::canonical_target(&piece_a).as_path())
        );
        let seq_before = st.pending_compile_seq;
        let ctrl_backtick = rune::KeyEvent {
            key: rune::Key::Command('`'),
            mods: rune::Mods {
                ctrl: true,
                ..Default::default()
            },
        };
        assert!(keys::on_key(&mut st, &ctrl_backtick, &mut tx));
        assert_eq!(st.pending_compile_seq, seq_before + 1);
        assert_eq!(
            st.pending_switch_target.as_deref(),
            Some(library::canonical_target(&piece_a).as_path())
        );
        st.cancel_piece_switch();

        // 5. `?` shortcuts overlay is driven directly by shared `keys::SHORTCUT_ENTRIES`
        st.shell.show_shortcuts_popup = true;
        st.qwerty_armed = true;
        st.shell.keys_open = true;
        let mut rt = Runtime::new(st, view::desk_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        let elems = rt.elements();
        assert!(
            elems.iter().any(|e| e.text.as_deref() == Some("Ctrl+`")),
            "shortcuts modal must list Ctrl+` from SHORTCUT_ENTRIES"
        );
        assert!(
            elems.iter().any(|e| e.text.as_deref() == Some("Ctrl+1..6")),
            "shortcuts modal must list Ctrl+1..6 from SHORTCUT_ENTRIES"
        );
        assert!(
            elems
                .iter()
                .any(|e| e.text.as_deref() == Some("Keys armed (Esc)")),
            "armed QWERTY audition must show explicit `Keys armed (Esc)` indicator"
        );
    }

    #[test]
    fn phase3_arrangement_audibility_songmap_zorder_sketch_alignment_and_i64_drag() {
        // 1. Indirect mute dimming (parent bus mute + other-track solo)
        let mut st = DeskState::demo_session(true);
        assert!(st.document.topology.tracks.len() >= 2);
        assert!(st.is_track_audible(0));
        assert!(st.is_track_audible(1));

        // Solo track 0 -> track 1 becomes inaudible and visually dims in Arrangement
        st.toggle_solo(0);
        assert!(st.is_track_audible(0));
        assert!(
            !st.is_track_audible(1),
            "non-soloed track must report inaudible when another track is soloed"
        );
        {
            let mut rt = Runtime::new(
                st.clone(),
                view::desk_view,
                (1280.0, 800.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            rt.frame(0.016);
            let elems = rt.elements();
            let bar1 = elems
                .iter()
                .find(|e| e.key.as_deref() == Some("lane-bar-1"))
                .expect("lane-bar-1 rendered");
            let name1 = elems
                .iter()
                .find(|e| e.key.as_deref() == Some("lane-name-1"))
                .expect("lane-name-1 rendered");
            assert_eq!(
                name1.text_color,
                Some(theme::faint()),
                "indirectly silenced track name must dim to faint()"
            );
            assert_ne!(
                bar1.fill,
                theme::track(1),
                "indirectly silenced track bar must use dimmed hue"
            );
            // Score mute button bumped to >= 24x24
            let (sm_rect, _) = rt
                .presented("lane-score-mute-0")
                .expect("lane-score-mute-0 present");
            assert!(
                sm_rect[2] >= 24.0 && sm_rect[3] >= 24.0,
                "lane score-mute button must be >= 24x24, got {sm_rect:?}"
            );
            // Track name budget >= 96px at 1280px compact width even with Frozen + automation + vocal
            let (sel_rect, _) = rt.presented("lane-sel-0").expect("lane-sel-0 present");
            assert!(
                sel_rect[2] >= 96.0,
                "track name area must preserve >= 96px at 1280px compact, got {}",
                sel_rect[2]
            );
        }
        st.toggle_solo(0); // unsolo

        // Mute a non-master parent bus -> child tracks become inaudible
        if let Some(bus_idx) = st.strips.iter().position(|s| s.is_bus && s.id != "master") {
            let bus_id = st.strips[bus_idx].id.clone();
            if let Some(child_ti) = st
                .document
                .topology
                .tracks
                .iter()
                .position(|t| t.output_bus == bus_id)
            {
                st.toggle_mute(bus_idx);
                assert!(
                    !st.is_track_audible(child_ti),
                    "track on muted parent bus `{bus_id}` must report inaudible"
                );
                st.toggle_mute(bus_idx);
            }
        }

        // 2. Song Map z-order: sel-handle-left & sel-handle-right painted ABOVE viewport bracket,
        //    and dragging > 4px on sec-0 starts a bar-range selection.
        st.viewport = (1280.0, 800.0);
        st.zoom_arrangement_keyboard(2.0);
        st.transport.looping = true;
        st.set_loop_span(Some(TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 16),
        }));
        {
            let mut rt = Runtime::new(
                st.clone(),
                view::desk_view,
                (1280.0, 800.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            rt.frame(0.016);
            let elems = rt.elements();
            let bracket_pos = elems
                .iter()
                .position(|e| e.key.as_deref() == Some("arr-songmap-viewport-bracket"))
                .expect("viewport bracket mounted when zoomed in");
            let left_pos = elems
                .iter()
                .position(|e| e.key.as_deref() == Some("sel-handle-left"))
                .expect("sel-handle-left mounted");
            let right_pos = elems
                .iter()
                .position(|e| e.key.as_deref() == Some("sel-handle-right"))
                .expect("sel-handle-right mounted");
            assert!(
                left_pos > bracket_pos && right_pos > bracket_pos,
                "loop handles ({left_pos}, {right_pos}) must paint ABOVE viewport bracket ({bracket_pos})"
            );

            // Drag > 4px across sec-0 -> sets bar-range selection
            let (sec_rect, _) = rt.presented("sec-0").expect("sec-0 mounted");
            let y = sec_rect[1] + sec_rect[3] * 0.4;
            let x0 = sec_rect[0] + 12.0;
            let x1 = sec_rect[0] + (sec_rect[2] * 0.75).max(36.0);
            rt.pointer_move(x0, y);
            rt.pointer_down(x0, y);
            rt.pointer_move(x1, y);
            rt.pointer_up(x1, y);
            rt.frame(0.016);
            assert!(
                rt.state.selection.bars.is_some(),
                "dragging > 4px on sec-0 must start a bar-range selection"
            );
        }

        // 3. Sketch playhead alignment with vertical scroll active + hoisted track picker popover
        //    + selected note color uses accent() (never amber playhead()).
        let mut sk = DeskState::demo_session(true);
        sk.viewport = (1280.0, 720.0);
        sk.shell.dock = Some(Dock::Sketch);
        sk.shell.dock_ratio = 0.36; // dock_h < 260px
        sk.reload_sketch_for_target(false);
        // Span a wide pitch range (> 4 octaves) so vertical scroll is guaranteed active,
        // and place our selected target note at the exact median pitch so it sits centered in roll_h.
        let span_start = sk.sketch.span.start;
        let note_at = ScoreTick(span_start.0 + CANONICAL_PPQ * 2);
        let _ = sk
            .sketch
            .add_note_midi(36.0, span_start, ScoreTick(CANONICAL_PPQ), 0.8, false);
        let _ = sk
            .sketch
            .add_note_midi(84.0, span_start, ScoreTick(CANONICAL_PPQ), 0.8, false);
        let center_midi = sk.sketch.median_midi().unwrap_or(60.0).round();
        let target_id = sk
            .sketch
            .add_note_midi(center_midi, note_at, ScoreTick(CANONICAL_PPQ), 0.8, false)
            .expect("add centered target note");
        let _ = sk.sketch.select_only(target_id);
        sk.seek_to_tick(note_at);
        sk.sketch_view.track_picker_open = true;
        sk.sync_live_bindings();

        {
            let mut rt = Runtime::new(sk, view::desk_view, (1280.0, 720.0), Env::new(true, 1.0));
            rt.on_key = Some(keys::on_key);
            rt.frame(0.0);
            rt.frame(0.016);
            assert!(
                rt.presented("sketch-vscroll-track").is_some(),
                "wide pitch span should activate sketch vertical scrollbar"
            );
            let (canvas_rect, _) = rt.presented("sketch-canvas").expect("sketch-canvas");
            let (note_rect, _) = rt
                .presented(&format!("snote-{target_id}"))
                .expect("target sketch note mounted");
            let note_local_x = note_rect[0] - canvas_rect[0];
            let ph_local_x = rt.state.live.sketch_playhead.get()[0];
            assert!(
                (ph_local_x - note_local_x).abs() <= 0.5,
                "sketch_playhead ({ph_local_x:.3}) must align within +-0.5px of note onset ({note_local_x:.3}) with vscroll active"
            );
            // Selected note uses accent(), NOT amber playhead()
            let note_el = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&format!("snote-{target_id}")))
                .expect("target sketch note el");
            assert_eq!(
                note_el.fill,
                theme::accent(),
                "selected sketch note must use theme::accent(), never amber playhead()"
            );
            // Hoisted track picker popover is unclipped even when dock_h < 300px, and Esc dismisses it
            let sk_elems = rt.elements();
            assert_unclipped_control(
                &sk_elems,
                "sketch-track-popover",
                1280.0,
                720.0,
                "hoisted sketch-track-popover at dock_h < 300px",
            );
            rt.key(rune::KeyEvent {
                key: rune::Key::Escape,
                mods: rune::Mods::default(),
            });
            rt.frame(0.016);
            assert!(
                !rt.state.sketch_view.track_picker_open,
                "Esc must dismiss hoisted sketch-track-popover"
            );
        }

        // 4. Exact i64 tick precision at bar 64 (tick > 240_000_000, far past f32's 2^24 exact limit)
        let mut long_st = DeskState::demo_session(true);
        let bar_ticks = CANONICAL_PPQ * 4;
        let bar_64_tick = ScoreTick(bar_ticks * 63 + 123_457); // odd tick past bar 64!
        let end_tick = ScoreTick(bar_ticks * 80);
        // Stretch section end so bar 64 is inside the piece
        if let Some(last) = long_st.document.topology.spine.sections.last_mut() {
            last.span.end = end_tick;
        }
        long_st.transport.looping = true;
        long_st.set_loop_span(Some(TickSpan {
            start: bar_64_tick,
            end: ScoreTick(bar_64_tick.0 + bar_ticks * 4),
        }));
        long_st.viewport = (1280.0, 800.0);
        {
            let mut rt = Runtime::new(
                long_st,
                view::desk_view,
                (1280.0, 800.0),
                Env::new(true, 1.0),
            );
            rt.frame(0.0);
            rt.frame(0.016);
            // Verify f32 would have lost precision at bar_64_tick!
            assert_ne!(
                (bar_64_tick.0 as f32) as i64,
                bar_64_tick.0,
                "sanity check: bar 64 tick exceeds f32 exact integer range"
            );
            // Perform a 0-dx unsnapped Alt drag on sel-handle-left -> exact 0-tick drift!
            let (hl_rect, _) = rt.presented("sel-handle-left").expect("sel-handle-left");
            let cx = hl_rect[0] + hl_rect[2] * 0.5;
            let cy = hl_rect[1] + hl_rect[3] * 0.5;
            rt.physical_input(rune::PhysicalInput::Modifiers(rune::Mods {
                alt: true,
                ..Default::default()
            }));
            rt.pointer_move(cx, cy);
            rt.pointer_down(cx, cy);
            rt.pointer_move(cx, cy);
            rt.pointer_up(cx, cy);
            rt.frame(0.016);
            let after_start = rt.state.transport.loop_span.expect("loop span").start;
            assert_eq!(
                after_start, bar_64_tick,
                "Alt drag at bar 64 must have 0-tick quantization error (got {:?}, expected {:?})",
                after_start, bar_64_tick
            );
        }
    }

    #[test]
    fn phase3_library_tree_and_switcher_polish() {
        let root = std::path::PathBuf::from("/virtual/studio");
        let deep_rel = "a_dir/b_dir/c_dir/d_dir/e_dir/symphony_strings_mix_b.mz";
        let deep_path = root.join(deep_rel);
        let alt_path = root.join("a_dir/b_dir/c_dir/d_dir/e_dir/symphony_strings_mix_a.mz");
        let make = |rel: &str, reqs: usize| library::LibraryEntry {
            name: Path::new(rel)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            category: format!(
                "studio/{}",
                Path::new(rel).parent().unwrap().to_string_lossy()
            ),
            path: root.join(rel),
            root: root.clone(),
            is_dir: false,
            archived: false,
            modified: std::time::UNIX_EPOCH,
            open_requests: reqs,
            health: library::EntryHealth::Playable,
        };
        let entries = vec![
            make(deep_rel, 2),
            make("a_dir/b_dir/c_dir/d_dir/e_dir/symphony_strings_mix_a.mz", 0),
        ];

        // 1. Middle-truncation preserves trailing variant suffix `_mix_b.mz`
        let truncated = library_tree::middle_truncate_filename("symphony_strings_mix_b.mz", 18);
        assert!(
            truncated.ends_with("_b.mz") || truncated.ends_with("_mix_b.mz"),
            "middle truncation must preserve variant suffix, got `{truncated}`"
        );
        assert!(truncated.contains('…'));

        // 2. Consistent path-ordered matcher between tree filter and Ctrl+K picker
        assert!(library::matches_path_query(
            "studio/a_dir/b_dir/symphony_strings_mix_b.mz",
            "a_dir/b_dir/mix_b"
        ));
        assert!(!library::matches_path_query(
            "studio/a_dir/b_dir/symphony_strings_mix_b.mz",
            "b_dir/a_dir/mix_b"
        ));

        // 3. Picker resets selected index to 0 whenever query changes
        let mut picker = library::PickerState::new(&entries);
        picker.step(true);
        assert_eq!(picker.selected, 1);
        picker.query = rune::TextEdit::new("mix");
        picker.refilter(&entries);
        assert_eq!(
            picker.selected, 0,
            "picker selection must reset to 0 whenever query changes"
        );

        // 4. `known_folders` + manual collapse survives a transient parse break
        let mut tree = library_tree::LibraryTree::default();
        tree.rebuild(&entries, &[], None);
        let folder_a = root.join("a_dir");
        assert!(tree.is_expanded(&folder_a));
        assert!(tree.collapse(&folder_a));
        assert!(!tree.is_expanded(&folder_a));
        // Transient parse break: folder temporarily disappears during an edit
        tree.rebuild(&[], &[], None);
        // Folder reappears on next scan -> user's manual collapse MUST still be remembered!
        tree.rebuild(&entries, &[], None);
        assert!(
            !tree.is_expanded(&folder_a),
            "known_folders/expanded must survive transient parse break without re-expanding"
        );

        // 5. Headless render: Ctrl+K depth-5 filename keeps >= 16 visible chars (~>= 120px),
        //    Library focus bar only paints when focused, pending switch target shows pending badge,
        //    and drawer width override clamps within horizontal containment budget!
        let mut st = DeskState::demo_session(true);
        st.viewport = (1280.0, 800.0);
        st.library.entries = entries.clone();
        st.library.active_path = Some(alt_path.clone());
        st.pending_switch_target = Some(deep_path.clone());
        st.library
            .tree
            .rebuild(&st.library.entries, &[], Some(&alt_path));
        st.library.drawer_open = true;
        st.library.tree_focused = false;
        st.shell.drawer_width_override = Some(320.0);
        let l = st.layout();
        assert_eq!(l.drawer_w, 320.0);
        assert!(l.drawer_w + l.center_w + l.right_w + 2.0 * l.pad + l.gap <= l.vw + 0.5);

        st.library.open_picker();
        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        let (name_rect, _) = rt
            .presented("switcher-name-0")
            .expect("depth-5 Ctrl+K filename mounted");
        assert!(
            name_rect[2] >= 120.0,
            "depth-5 Ctrl+K filename must keep >= 16 chars visible (>= 120px), got {}",
            name_rect[2]
        );

        // Close picker; verify tree focus bar is hidden while unfocused, and chevron >= 24x24
        rt.state.library.close_picker();
        rt.invalidate();
        rt.frame(0.016);
        let deep_row_key = library_tree::row_key_for_path(&deep_path);
        let alt_row_key = library_tree::row_key_for_path(&alt_path);
        assert!(
            rt.presented(&format!("{alt_row_key}-focus-bar")).is_none(),
            "focus accent bar must NOT paint when LIBRARY_TREE_KEY is unfocused"
        );
        assert!(
            rt.presented(&format!("{deep_row_key}-pending-badge"))
                .is_some(),
            "pending switch target must display pending badge"
        );
        let root_chev_key = format!("{}-chev", library_tree::row_key_for_path(&root));
        let (chev_rect, _) = rt.presented(&root_chev_key).expect("root chevron mounted");
        assert!(
            chev_rect[2] >= 24.0 && chev_rect[3] >= 24.0,
            "tree chevron hit target must be >= 24x24, got {chev_rect:?}"
        );
    }

    #[test]
    fn phase4b_gates_popover_metrics_stale_and_click_to_source() {
        let mut st = DeskState::demo_session(true);
        let entry_path = st
            .active_source_entry()
            .map(|(p, _)| p.clone())
            .expect("entry source file");
        st.gates_report = Some(state::DeskGatesReport {
            source_generation: st.document.source_generation,
            passed: 1,
            failed: 1,
            warnings: 1,
            unverified: 0,
            metrics: vec![
                state::DeskGateMetric {
                    id: "range".into(),
                    target: "lead".into(),
                    section: None,
                    status: muz_types::GateStatus::Passed,
                    measured: "C4..G5".into(),
                    threshold: "C3..C6".into(),
                    track_id: Some("lead".into()),
                    source_file: Some(entry_path.clone()),
                    source_line: Some(4),
                },
                state::DeskGateMetric {
                    id: "true_peak".into(),
                    target: "master".into(),
                    section: Some("chorus#1".into()),
                    status: muz_types::GateStatus::Failed,
                    measured: "+0.8 dBTP".into(),
                    threshold: "< 0.0 dBTP".into(),
                    track_id: None,
                    source_file: Some(entry_path.clone()),
                    source_line: Some(7),
                },
                state::DeskGateMetric {
                    id: "lufs".into(),
                    target: "master".into(),
                    section: None,
                    status: muz_types::GateStatus::Warned,
                    measured: "-11.4 LUFS".into(),
                    threshold: "-15.0 .. -13.0 LUFS".into(),
                    track_id: None,
                    source_file: None,
                    source_line: None,
                },
            ],
        });
        st.gates_stale = true;
        st.viewport = (1280.0, 800.0);
        st.sync_live_bindings();

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        // Status bar shows Gates failure badge; clicking opens Gates tab
        assert!(rt.presented("status-gates-btn").is_some());
        let (gx, gy) = rt.find("status-gates-btn").expect("gates status pill");
        rt.pointer_down(gx, gy);
        rt.pointer_up(gx, gy);
        rt.frame(0.016);

        assert!(rt.state.shell.show_diagnostics_popover);
        assert_eq!(rt.state.shell.diagnostics_tab, state::DiagnosticsTab::Gates);
        assert!(rt.presented("diagnostics-popover").is_some());
        assert!(rt.presented("gates-stale-pill").is_some());
        assert!(rt.presented("gates-run-btn").is_some());
        assert!(rt.presented("gate-metric-0").is_some());
        assert!(rt.presented("gate-metric-1").is_some());
        assert!(rt.presented("gate-metric-2").is_some());

        let elems = rt.elements();
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("1 passed")));
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("1 failed")));
        assert!(
            elems
                .iter()
                .any(|e| e.text.as_deref() == Some("1 warnings"))
        );
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("true_peak")));

        // Clicking gate-metric-1 jumps to Stage::Source line 7 (0-based 6) and closes popover
        let (mx, my) = rt.find("gate-metric-1").expect("gate-metric-1 clickable");
        rt.pointer_down(mx, my);
        rt.pointer_up(mx, my);
        rt.frame(0.016);

        assert_eq!(rt.state.shell.stage, Stage::Source);
        assert_eq!(rt.state.shell.source_focus_line, Some(6));
        assert!(!rt.state.shell.show_diagnostics_popover);
    }

    #[test]
    fn phase4b_bounce_selector_prompts_and_library_renders_tab() {
        let mut st = DeskState::demo_session(true);
        st.viewport = (1280.0, 800.0);
        st.library.drawer_open = true;
        st.shell.dock = Some(Dock::Mix);
        st.shell.library_tab = state::LibraryTab::Renders;
        st.suggest_bounce_prompt = true;
        st.bounce_history = vec![
            state::BounceRecord {
                revision: 0,
                pending: 0,
                id: 101,
                target: st.document.compile_target_path.clone(),
                scope: state::BounceScope::WholePiece,
                source_generation: st.document.source_generation,
                status: state::BounceStatus::Ready(std::path::PathBuf::from(
                    "/tmp/cached_piece.toml",
                )),
                duration_secs: 74.0,
                cached_hit: true,
                artifact: None,
            },
            state::BounceRecord {
                revision: 0,
                pending: 0,
                id: 102,
                target: st.document.compile_target_path.clone(),
                scope: state::BounceScope::Loop(TickSpan {
                    start: ScoreTick::ZERO,
                    end: ScoreTick(CANONICAL_PPQ * 4),
                }),
                source_generation: st.document.source_generation,
                status: state::BounceStatus::Failed("render cancelled".into()),
                duration_secs: 0.0,
                cached_hit: false,
                artifact: None,
            },
            state::BounceRecord {
                revision: 0,
                pending: 0,
                id: 103,
                target: st.document.compile_target_path.clone(),
                scope: state::BounceScope::WholePiece,
                source_generation: st.document.source_generation,
                status: state::BounceStatus::Stale,
                duration_secs: 18.5,
                cached_hit: false,
                artifact: None,
            },
        ];
        st.seek_to_tick(ScoreTick(CANONICAL_PPQ * 4));
        st.sync_live_bindings();

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let elems = rt.elements();
        for key in [
            "mix-src-auto",
            "mix-src-live",
            "mix-src-bounce",
            "underrun-bounce-prompt",
            "underrun-use-bounce",
            "underrun-dismiss",
            "lib-tab-pieces",
            "lib-tab-renders",
            "renders-bounce-piece",
            "renders-bounce-loop",
            "render-rec-101",
            "render-play-101",
            "render-rec-102",
            "render-retry-102",
            "render-rec-103",
            "render-rerun-103",
        ] {
            assert_unclipped_control(&elems, key, 1280.0, 800.0, "Phase 4B Renders + Mix");
        }
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("Cached")));
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("1:14")));

        let rect = |key| {
            elems
                .iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .rect
        };
        let [sx, sy, sw, sh] = rect("arr-stage-wrap");
        let [px, py, pw, ph] = rect("underrun-bounce-prompt");
        assert!(ph <= 36.0 && pw < 300.0, "oversized notice: {pw}×{ph}");
        assert!(
            (sx + sw - px - pw - 10.0).abs() < 1.0,
            "notice not right-aligned"
        );
        assert!(
            (sy + sh - py - ph - 10.0).abs() < 1.0,
            "notice not bottom-aligned"
        );

        assert_eq!(rt.state.playhead_tick(), ScoreTick(CANONICAL_PPQ * 4));
        let (hx, hy) = rt.find("transport-home").expect("transport-home");
        rt.pointer_down(hx, hy);
        rt.pointer_up(hx, hy);
        rt.frame(0.016);
        assert_eq!(rt.state.playhead_tick(), ScoreTick::ZERO);

        // Dismiss underrun prompt
        let (dx, dy) = rt.find("underrun-dismiss").expect("underrun-dismiss");
        rt.pointer_down(dx, dy);
        rt.pointer_up(dx, dy);
        rt.frame(0.016);
        assert!(!rt.state.suggest_bounce_prompt);
        assert!(
            !rt.elements()
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("underrun-bounce-prompt"))
        );
        rt.frame(0.5);
        assert!(rt.presented("underrun-bounce-prompt").is_none());

        // Mix-stale bounce prompt renders and Back to live switches mode cleanly
        rt.state.transport.playback_source_mode = state::PlaybackSourceMode::Bounce;
        rt.state.bounce_mix_stale = true;
        rt.invalidate();
        rt.frame(0.016);
        let stale_elems = rt.elements();
        assert_unclipped_control(
            &stale_elems,
            "bounce-stale-prompt",
            1280.0,
            800.0,
            "bounce mix stale prompt",
        );
        assert_unclipped_control(
            &stale_elems,
            "bounce-refresh-btn",
            1280.0,
            800.0,
            "bounce refresh btn",
        );
        assert_unclipped_control(
            &stale_elems,
            "bounce-back-live",
            1280.0,
            800.0,
            "bounce back live",
        );
        let (lx, ly) = rt.find("bounce-back-live").expect("bounce-back-live");
        rt.pointer_down(lx, ly);
        rt.pointer_up(lx, ly);
        rt.frame(0.016);
        assert_eq!(
            rt.state.transport.playback_source_mode,
            state::PlaybackSourceMode::Live
        );
        assert!(!rt.state.bounce_mix_stale);

        // Engine popover also exposes Auto / Live / Bounce selector
        rt.state.shell.show_engine_popover = true;
        rt.invalidate();
        rt.frame(0.016);
        for key in ["engine-src-auto", "engine-src-live", "engine-src-bounce"] {
            assert_unclipped_control(&rt.elements(), key, 1280.0, 800.0, "engine popover source");
        }
    }

    #[test]
    fn phase4b_bus_freeze_reject_tooltip_captured_inputs_and_upstream_banner() {
        // 1. Plain-English FreezeRejectReason formatting has zero internal engine jargon
        for reason in [
            state::FreezeRejectReason::MasterNotFreezable,
            state::FreezeRejectReason::EmptyBus,
            state::FreezeRejectReason::ExternalSidechainTap {
                source_track: "kick".into(),
                target_strip: "bass".into(),
            },
            state::FreezeRejectReason::ExternalSendTap {
                source_track: "lead".into(),
                target_bus: "reverb".into(),
            },
            state::FreezeRejectReason::CapturedByBus {
                bus_id: "band".into(),
            },
        ] {
            let msg = state::freeze_reject_reason_text(&reason);
            assert!(!msg.is_empty());
            assert!(!msg.contains("NodeId"));
            assert!(!msg.contains("FreezeCut"));
            assert!(!msg.contains("AudioEdge"));
        }

        // 2. Real piece with bus `band` capturing `lead` & `pad`
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("piece.mz");
        std::fs::write(
            &target,
            r#"piece bus_probe
meter 4/4
tempo 120bpm
form main:2
tail 0.1s
part lead in main : Mono {
  score {
    | c4:w |
    | e4:w |
  }
}
part pad in main : Mono {
  score {
    | c3:w |
    | e3:w |
  }
}
track lead = lead -> synth.studio() -> band @ -6dB
track pad = pad -> synth.studio() -> band @ -9dB
bus band = [] -> master @ -3dB
"#,
        )
        .unwrap();
        let ws = muz_score::compile_target(&target).unwrap();
        let mut st = DeskState::from_compiled_workspace(
            ws,
            Some(dir.path().to_path_buf()),
            Some(target),
            true,
            String::new(),
        );
        st.viewport = (1440.0, 900.0);
        st.shell.dock = Some(Dock::Flow);
        st.shell.flow_mode = FlowMode::List;

        let band_idx = st
            .strips
            .iter()
            .position(|s| s.is_bus && s.id == "band")
            .expect("band bus strip");
        let band_nid = st.strips[band_idx].node_id;
        let lead_idx = st
            .strips
            .iter()
            .position(|s| !s.is_bus && s.id == "lead")
            .expect("lead strip");
        let lead_nid = st.strips[lead_idx].node_id;

        // Freeze `band` bus and wait for completion
        st.start_freeze(state::FreezeTarget::Bus("band".into()))
            .expect("band bus is eligible to freeze");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while st
            .bg_jobs
            .values()
            .any(|j| j.kind == state::BgJobKind::Freeze("band".into()))
        {
            st.poll_background_jobs();
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(st.freeze_status_for("band"), state::FreezeStatus::Frozen);
        assert_eq!(st.frozen_bus_capturing_strip("lead"), Some("band"));

        // Inspect frozen bus `band` -> Captured inputs list renders in Inspector, and Flow list has bus Unfreeze button
        st.open_inspector_for_node(band_nid);
        st.sync_live_bindings();
        let mut rt = Runtime::new(st, view::desk_view, (1440.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);
        assert!(rt.presented(&format!("fl-freeze-{band_idx}")).is_some());
        assert!(
            rt.presented(&format!("insp-freeze-btn-{band_idx}"))
                .is_some()
        );
        assert!(
            rt.presented(&format!("insp-captured-inputs-{band_idx}"))
                .is_some()
        );
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Captured inputs (2)"))
        );

        // Inspect captured upstream track `lead` -> Captured banner + one-click Unfreeze bus & edit
        rt.state.open_inspector_for_node(lead_nid);
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.presented(&format!("insp-captured-banner-{lead_idx}"))
                .is_some()
        );
        let unfreeze_key = format!("insp-unfreeze-bus-{lead_idx}");
        assert!(rt.presented(&unfreeze_key).is_some());
        let (ux, uy) = rt
            .find(&unfreeze_key)
            .expect("unfreeze bus & edit clickable");
        rt.pointer_down(ux, uy);
        rt.pointer_up(ux, uy);
        rt.frame(0.016);
        assert_eq!(
            rt.state.freeze_status_for("band"),
            state::FreezeStatus::Live
        );
        assert_eq!(rt.state.frozen_bus_capturing_strip("lead"), None);
        let banner_key = format!("insp-captured-banner-{lead_idx}");
        let after_elems = rt.elements();
        assert!(
            !after_elems
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some(banner_key.as_str()))
        );
        rt.frame(0.5);
        assert!(rt.presented(&banner_key).is_none());
    }

    #[test]
    fn phase4b_source_now_playing_provenance_gutter_updates_and_clears_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("piece.mz");
        std::fs::write(
            &target,
            r#"piece prov_probe
meter 4/4
tempo 120bpm
form main:2
tail 0.1s
part lead in main : Mono {
  score {
    | c4:w |
    | e4:w |
  }
}
track lead = lead -> synth.studio() -> master @ -6dB
"#,
        )
        .unwrap();
        let ws = muz_score::compile_target(&target).unwrap();
        let mut st = DeskState::from_compiled_workspace(
            ws,
            Some(dir.path().to_path_buf()),
            Some(target.clone()),
            true,
            String::new(),
        );
        st.viewport = (1280.0, 800.0);
        st.shell.stage = Stage::Source;
        st.select_source_file(target.clone());
        st.seek_to_tick(ScoreTick::ZERO);
        st.play();
        assert!(st.provenance_exact);
        let active_lines = st
            .active_provenance_lines
            .get(&target)
            .cloned()
            .expect("active provenance lines while playing");
        let first_line_0based = active_lines[0].saturating_sub(1);

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        assert!(rt.presented("src-provenance-badge").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Live notes"))
        );
        let marker_key = format!("src-now-playing-{first_line_0based}");
        assert!(
            rt.presented(&marker_key).is_some(),
            "expected Now playing gutter marker `{marker_key}` while playing"
        );

        // Pausing clears active provenance lines, hides header badge, and removes gutter marker via provenance_version
        rt.state.pause();
        rt.invalidate();
        rt.frame(0.016);
        assert!(rt.state.active_provenance_lines.is_empty());
        let stopped_elems = rt.elements();
        assert!(
            !stopped_elems
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some("src-provenance-badge"))
        );
        assert!(
            !stopped_elems
                .iter()
                .any(|e| !e.exiting && e.key.as_deref() == Some(marker_key.as_str()))
        );
        rt.frame(0.5);
        assert!(rt.presented("src-provenance-badge").is_none());
        assert!(rt.presented(&marker_key).is_none());
    }

    #[test]
    fn phase5b2_sub_beat_pickup_and_coda_loop_handle_drags_never_panic() {
        let half_beat = CANONICAL_PPQ / 2;
        let total = CANONICAL_PPQ * 9;

        // 1. Direct clamp helper invariants on sub-beat pickup at tick 0, sub-beat coda at piece end,
        //    sub-beat whole piece, and normal multi-bar spans.
        for dx in [-CANONICAL_PPQ * 4, 0, half_beat, CANONICAL_PPQ * 4] {
            let l_pickup = lanes_view::clamp_span_left_drag(0, dx, 0, half_beat, CANONICAL_PPQ);
            assert!(l_pickup >= 0 && l_pickup < half_beat);

            let r_pickup = lanes_view::clamp_span_right_drag(
                half_beat,
                dx,
                0,
                half_beat,
                total,
                CANONICAL_PPQ,
            );
            assert!(r_pickup >= half_beat && r_pickup <= total);

            let coda_start = total - half_beat;
            let l_coda =
                lanes_view::clamp_span_left_drag(coda_start, dx, coda_start, total, CANONICAL_PPQ);
            assert!(l_coda >= 0 && l_coda <= coda_start);

            let r_coda = lanes_view::clamp_span_right_drag(
                total,
                dx,
                coda_start,
                total,
                total,
                CANONICAL_PPQ,
            );
            assert_eq!(r_coda, total);

            let l_tiny = lanes_view::clamp_span_left_drag(0, dx, 0, half_beat, CANONICAL_PPQ);
            let r_tiny = lanes_view::clamp_span_right_drag(
                half_beat,
                dx,
                0,
                half_beat,
                half_beat,
                CANONICAL_PPQ,
            );
            assert_eq!(l_tiny, 0);
            assert_eq!(r_tiny, half_beat);
        }

        // 2. Headless UI pointer-drag regression on sel-handle-left & sel-handle-right for BOTH
        //    a sub-beat pickup at tick 0 and a sub-beat coda at the end of the piece.
        let mut st = DeskState::demo_session(true);
        let meter = st.active_meter();
        let make_sec = |id: &str, start: i64, end: i64| muz_types::SectionSpine {
            id: id.into(),
            span: TickSpan {
                start: ScoreTick(start),
                end: ScoreTick(end),
            },
            meter,
            tempo: muz_types::TempoCurve::ConstantBpm(120.0),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        };
        st.document.topology.spine.sections = vec![
            make_sec("pickup", 0, half_beat),
            make_sec("main", half_beat, total - half_beat),
            make_sec("coda", total - half_beat, total),
        ];
        st.viewport = (1280.0, 800.0);
        st.sync_live_bindings();

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        let drag_handle = |rt: &mut Runtime<DeskState>, key: &str, dx: f32, alt: bool| {
            rt.physical_input(rune::PhysicalInput::Modifiers(rune::Mods {
                alt,
                ..Default::default()
            }));
            rt.frame(0.016);
            let (rect, _) = rt
                .presented(key)
                .unwrap_or_else(|| panic!("expected `{key}` to be presented"));
            let cx = rect[0] + rect[2] * 0.5;
            let cy = rect[1] + rect[3] * 0.5;
            rt.pointer_move(cx, cy);
            rt.pointer_down(cx, cy);
            rt.pointer_move(cx + dx, cy);
            rt.pointer_up(cx + dx, cy);
            rt.frame(0.016);
        };

        // Case A: Sub-beat pickup at tick 0 (0..half_beat)
        rt.state.loop_section(0);
        rt.invalidate();
        rt.frame(0.016);
        for (alt, dx) in [(false, 40.0), (true, 40.0), (true, -30.0)] {
            rt.state.loop_section(0);
            rt.invalidate();
            rt.frame(0.016);
            drag_handle(&mut rt, "sel-handle-left", dx, alt);
            let sp = rt
                .state
                .transport
                .loop_span
                .expect("pickup loop span after left drag");
            assert!(
                sp.start >= ScoreTick::ZERO && sp.start < sp.end && sp.end <= ScoreTick(total),
                "invalid pickup span after left drag (alt={alt}, dx={dx}): {sp:?}"
            );

            rt.state.loop_section(0);
            rt.invalidate();
            rt.frame(0.016);
            drag_handle(&mut rt, "sel-handle-right", dx, alt);
            let sp = rt
                .state
                .transport
                .loop_span
                .expect("pickup loop span after right drag");
            assert!(
                sp.start >= ScoreTick::ZERO && sp.start < sp.end && sp.end <= ScoreTick(total),
                "invalid pickup span after right drag (alt={alt}, dx={dx}): {sp:?}"
            );
        }

        // Case B: Sub-beat coda at the end of the piece (total - half_beat .. total)
        for (alt, dx) in [(false, 40.0), (true, 40.0), (true, -40.0)] {
            rt.state.loop_section(2);
            rt.invalidate();
            rt.frame(0.016);
            drag_handle(&mut rt, "sel-handle-right", dx, alt);
            let sp = rt
                .state
                .transport
                .loop_span
                .expect("coda loop span after right drag");
            assert!(
                sp.start >= ScoreTick::ZERO && sp.start < sp.end && sp.end <= ScoreTick(total),
                "invalid coda span after right drag (alt={alt}, dx={dx}): {sp:?}"
            );

            rt.state.loop_section(2);
            rt.invalidate();
            rt.frame(0.016);
            drag_handle(&mut rt, "sel-handle-left", dx, alt);
            let sp = rt
                .state
                .transport
                .loop_span
                .expect("coda loop span after left drag");
            assert!(
                sp.start >= ScoreTick::ZERO && sp.start < sp.end && sp.end <= ScoreTick(total),
                "invalid coda span after left drag (alt={alt}, dx={dx}): {sp:?}"
            );
        }
    }

    #[test]
    fn phase5b2_renders_active_loading_and_queued_ui_states() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("piece.mz");
        std::fs::write(
            &target,
            r#"piece renders_ui_probe
meter 4/4
tempo 120bpm
form main:1
tail 0.05s
part lead in main : Mono {
  score {
    | c4:w |
  }
}
track lead = lead -> synth.studio() -> master @ -6dB
"#,
        )
        .unwrap();
        let ws = muz_score::compile_target(&target).unwrap();
        let mut st = DeskState::from_compiled_workspace(
            ws,
            Some(dir.path().to_path_buf()),
            Some(target.clone()),
            true,
            String::new(),
        );
        st.set_bounce_cache_dir_for_test(dir.path().join("bounces"));
        st.viewport = (1280.0, 800.0);
        st.library.drawer_open = true;
        st.shell.library_tab = state::LibraryTab::Renders;

        let wait_bounce = |desk: &mut DeskState| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while desk
                .active_bg_job_of_kind(&state::BgJobKind::Bounce)
                .is_some()
            {
                desk.poll_background_jobs();
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for bounce job"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            desk.poll_background_jobs();
        };

        // Render two distinct whole-piece bounces so both sit in bounce_history.
        st.start_bounce(state::BounceScope::WholePiece);
        wait_bounce(&mut st);
        let first_id = st.bounce_history[0].id;
        assert_eq!(st.active_bounce_record_id(), Some(first_id));

        let lead_idx = st
            .strips
            .iter()
            .position(|strip| strip.id == "lead")
            .expect("lead strip");
        st.toggle_mute(lead_idx);
        st.start_bounce(state::BounceScope::WholePiece);
        wait_bounce(&mut st);
        let second_id = st.bounce_history[0].id;
        assert_ne!(first_id, second_id);
        assert_eq!(st.active_bounce_record_id(), Some(second_id));
        st.sync_live_bindings();

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.016);

        // Second record is active (highlighted), first record is Ready (unhighlighted).
        let elems = rt.elements();
        let rec1_key = format!("render-rec-{first_id}");
        let rec2_key = format!("render-rec-{second_id}");
        let rec1_fill = elems
            .iter()
            .find(|e| e.key.as_deref() == Some(rec1_key.as_str()))
            .expect("first bounce card")
            .fill;
        let rec2_fill = elems
            .iter()
            .find(|e| e.key.as_deref() == Some(rec2_key.as_str()))
            .expect("second bounce card")
            .fill;
        assert_ne!(
            rec1_fill, rec2_fill,
            "active bounce card must have distinct highlight fill from inactive card"
        );
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("Active")));
        assert!(elems.iter().any(|e| e.text.as_deref() == Some("Ready")));

        // Click Play on the older bounce record -> invokes play_bounce_record(first_id) and enters Loading…
        let play1_key = format!("render-play-{first_id}");
        let (px, py) = rt.find(&play1_key).expect("render-play for first bounce");
        rt.pointer_down(px, py);
        rt.pointer_up(px, py);
        rt.frame(0.016);
        assert_eq!(rt.state.loading_bounce_record_id(), Some(first_id));

        let loading_elems = rt.elements();
        assert!(
            loading_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("Loading…")),
            "Renders card must show Loading… while off-thread cache load is in flight"
        );
        assert!(
            loading_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("Loading bounce…")),
            "Status bar bounce badge must show Loading bounce… while loading"
        );
        assert!(
            rt.presented(&format!("render-cancel-{first_id}")).is_some(),
            "Cancel button must appear while loading cached bounce"
        );

        // Complete the async load -> first_id becomes active & Playing!
        wait_bounce(&mut rt.state);
        assert_eq!(rt.state.loading_bounce_record_id(), None);
        assert_eq!(rt.state.active_bounce_record_id(), Some(first_id));
        assert!(rt.state.transport.playing);
        rt.invalidate();
        rt.frame(0.016);
        rt.frame(0.5);

        let playing_elems = rt.elements();
        let rec1_fill_after = playing_elems
            .iter()
            .find(|e| e.key.as_deref() == Some(rec1_key.as_str()))
            .expect("first bounce card after play")
            .fill;
        let rec2_fill_after = playing_elems
            .iter()
            .find(|e| e.key.as_deref() == Some(rec2_key.as_str()))
            .expect("second bounce card after play")
            .fill;
        assert_eq!(rec1_fill_after, rec2_fill);
        assert_eq!(rec2_fill_after, rec1_fill);
        assert!(
            playing_elems
                .iter()
                .any(|e| e.text.as_deref() == Some("Playing")),
            "Active bounce card must display Playing when transport is running"
        );

        // A 0% Rendering bounce record displays Queued cleanly.
        rt.state.bounce_history.insert(
            0,
            state::BounceRecord {
                revision: 0,
                pending: 0,
                id: 9999,
                target: rt.state.document.compile_target_path.clone(),
                scope: state::BounceScope::WholePiece,
                source_generation: rt.state.document.source_generation,
                status: state::BounceStatus::Rendering(0.0),
                duration_secs: 0.0,
                cached_hit: false,
                artifact: None,
            },
        );
        rt.invalidate();
        rt.frame(0.016);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some("Queued")),
            "Renders card must show Queued at 0% bounce render progress"
        );
        rt.state.shutdown();
    }
}
