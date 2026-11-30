//! Native GPU studio companion (`mz desk`): live transport, signal-flow/list
//! mixer, A/B/X comparator, `FormSpine` sketch roll, CST source/diff inspector,
//! and headless `--check-render` verification.

#[derive(Clone, Debug, Default)]
pub struct DeskLaunchOptions {
    pub project_path: Option<String>,
    pub check_render_out: Option<String>,
    pub silent: bool,
}
