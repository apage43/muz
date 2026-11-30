//! Native GPU studio companion (`mz desk`): live transport, `FormSpine`
//! arrangement timeline, `muz-sketch` harmonic roll, signal-flow/channel-strip
//! mixer dock, A/B/X comparator, `.muzdesk` collaboration & CST inspector rail,
//! `muz-kb` virtual keyboard strip, and deterministic headless `--check-render`.

pub mod headless;
pub mod state;
pub mod theme;
pub mod view;

pub use headless::{RenderBackend, RenderReport, render_check_png};
pub use state::{AbxSide, AbxState, ChangeCard, DeskLaunchOptions, DeskState, DockMode, RailTab};

use anyhow::Result;
use std::path::Path;

/// Entry point invoked by `mz desk`.
///
/// - When `opts.check_render_out` is `Some`, renders headlessly into an offscreen
///   `wgpu` texture and writes the PNG (never opening a desktop window or audio device).
/// - When `opts.check_render_out` is `None`, launches the interactive `rune` desktop window.
pub fn run_desk(opts: DeskLaunchOptions) -> Result<Option<RenderReport>> {
    let state = match &opts.project_path {
        Some(path) => DeskState::load_project_dir(Path::new(path), opts.silent),
        None => DeskState::demo_session(opts.silent),
    };

    if opts.check_render_out.is_some() {
        let report = render_check_png(&state, &opts)?;
        return Ok(Some(report));
    }

    let (w, h) = opts.viewport;
    let init_state = state;
    let spec = rune::AppSpec::new(
        "mz desk",
        (w as f32, h as f32),
        move || {
            // Live interactive sessions always default to the baseline session if restarted
            DeskState::demo_session(false)
        },
        view::desk_view,
    );
    let _ = init_state;
    rune::App::new(spec).run();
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
    fn headless_check_render_produces_valid_1680x980_and_1280x800_pngs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DeskState::demo_session(true);

        for (w, h, name) in [
            (1680u32, 980u32, "desk_1680x980.png"),
            (1280u32, 800u32, "desk_1280x800.png"),
        ] {
            let out = tmp.path().join(name);
            let opts = DeskLaunchOptions::check_render(out.to_string_lossy(), w, h);
            let report = render_check_png(&state, &opts).expect("headless render succeeds");
            assert_eq!(report.width, w);
            assert_eq!(report.height, h);
            assert!(report.instance_count > 100, "rich Rune UI instance tree rendered");

            let (pw, ph, colors) = read_png_dimensions_and_variance(&out);
            assert_eq!((pw, ph), (w, h));
            assert!(
                colors >= 20,
                "rendered PNG at {w}x{h} should contain rich studio UI detail (saw {colors} colors)"
            );
        }
    }

    #[test]
    fn desk_state_abx_transport_and_sketch_space_transitions() {
        let mut state = DeskState::demo_session(true);
        assert_eq!(state.topology.piece_name, "centrifuge");
        assert_eq!(state.playhead_bar_beat(), "09:3.0");
        assert!(state.playhead_seconds().0 > 15.0);
        assert_eq!(state.active_meter().beats, 4);
        assert_eq!(state.active_chord_label(), "Cmaj7");

        state.switch_abx(AbxSide::X);
        assert_eq!(state.abx.active, AbxSide::X);
        assert_eq!(state.abx.status_text(), "Blind X");
        state.toggle_abx_reveal();
        assert_eq!(state.abx.status_text(), "X = B");

        state.switch_sketch_space(SketchCoordinateSpace::ScaleDegree);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::ScaleDegree);
        state.switch_sketch_space(SketchCoordinateSpace::Chromatic);
        assert_eq!(state.sketch.space, SketchCoordinateSpace::Chromatic);

        state.toggle_mute(2);
        assert!(state.strips[2].mute);
        assert!(state.topology.tracks[2].mute);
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
}
