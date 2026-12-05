//! Headless offscreen `--check-render` runner for `mz desk` verification.
//!
//! Never opens a desktop window or hardware audio device.

use muzdesk::{DeskLaunchOptions, DeskState, Dock, FlowMode, render_check_png};
use std::path::Path;

fn main() -> anyhow::Result<()> {
    let mut out_path = String::from("desk_check_render.png");
    let mut project_path: Option<String> = None;
    let mut scene: Option<String> = None;
    let mut width = 1680u32;
    let mut height = 980u32;
    let mut signal_flow = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" | "--check-render" => {
                if let Some(p) = args.next() {
                    out_path = p;
                }
            }
            "--project" => {
                project_path = args.next();
            }
            "--scene" => {
                scene = args.next();
            }
            "--size" => {
                if let Some(sz) = args.next()
                    && let Some((ws, hs)) = sz.split_once('x')
                {
                    width = ws.parse()?;
                    height = hs.parse()?;
                }
            }
            "--signal-flow" => {
                signal_flow = true;
            }
            _ => {}
        }
    }

    let mut state = match project_path.as_deref() {
        Some(p) => DeskState::load_project_dir(Path::new(p), true),
        None => DeskState::demo_session(true),
    };
    if signal_flow {
        state.shell.dock = Some(Dock::Flow);
        state.shell.flow_mode = FlowMode::Graph;
    }
    let mut opts = DeskLaunchOptions::check_render(&out_path, width, height);
    if let Some(sc) = scene {
        opts = opts.with_scene(sc);
    }
    let report = render_check_png(&state, &opts)?;
    println!(
        "rendered {} ({}x{}, scene={}, backend={:?}, instances={})",
        report.out_path.display(),
        report.width,
        report.height,
        report.scene,
        report.backend,
        report.instance_count
    );
    Ok(())
}
