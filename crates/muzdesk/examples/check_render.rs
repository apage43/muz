//! Headless offscreen `--check-render` runner for `mz desk` verification.
//!
//! Never opens a desktop window or hardware audio device.

use muzdesk::{DeskLaunchOptions, DeskState, DockMode, render_check_png};

fn main() -> anyhow::Result<()> {
    let mut out_path = String::from("desk_check_render.png");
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

    let mut state = DeskState::demo_session(true);
    if signal_flow {
        state.panels.mix = true;
        state.dock_mode = DockMode::SignalFlow;
    }
    let opts = DeskLaunchOptions::check_render(&out_path, width, height);
    let report = render_check_png(&state, &opts)?;
    println!(
        "rendered {} ({}x{}, backend={:?}, instances={})",
        report.out_path.display(),
        report.width,
        report.height,
        report.backend,
        report.instance_count
    );
    Ok(())
}
