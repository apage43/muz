//! Worker control lives in the Engine popover. An offline document remains
//! accessible even when starting the live graph fails repeatedly.
use super::*;
use crate::state::RecoveryAction;
use muz_types::NodeId;

pub(super) fn button_label(s: &DeskState) -> &'static str {
    let status = &s.recovery.status;
    if status.recovering {
        "Starting… ▾"
    } else if status.fault.is_some() {
        "Audio stopped ▾"
    } else if !status.dirty.is_empty() {
        "Capture needed ▾"
    } else {
        "Engine ▾"
    }
}

pub(super) fn panel(s: &DeskState) -> Option<El> {
    let recovery = &s.recovery;
    let status = &recovery.status;
    if status.recovering {
        return Some(body_bold("Starting live engine…", theme::accent()).key("engine-recovering"));
    }
    if !recovery.can_replace() {
        return None;
    }
    let mut panel = col().key("engine-recovery").w_full().gap(8.0);
    if let Some(reason) = &status.fault {
        let action = if recovery.changed_offline {
            "The score changed while offline. Load it to hear the current version."
        } else if status.needs_repair {
            "Check the score and plugins before loading again."
        } else {
            "Restart restores the last working program and playhead. Playback stays paused."
        };
        panel = panel
            .child(body_bold("Live audio stopped", theme::bad()))
            .child(
                meta_text(reason, theme::text())
                    .w_full()
                    .wrap()
                    .key("engine-fault"),
            )
            .child(meta_text(action, theme::dim()).w_full().wrap());
    }
    if !status.dirty.is_empty() {
        let advice = if status.fault.is_some() {
            "The worker stopped before these plugin edits could be captured."
        } else {
            "Live reloads are waiting for plugin capture. Captures protect a restart. Loading a score uses its written settings."
        };
        panel = panel.child(meta_text(advice, theme::warn()).w_full().wrap());
        for &node in &status.dirty {
            let name = if recovery.changed_offline {
                None
            } else {
                s.mix_reference_topology()
                    .devices
                    .iter()
                    .find(|d| d.node_id == node)
            }
            .map(|dev| dev.path.clone())
            .unwrap_or_else(|| format!("Plugin node {}", node.0));
            panel = panel.child(
                row()
                    .w_full()
                    .gap(6.0)
                    .items_center()
                    .child(
                        meta_text(&name, theme::text())
                            .min_w(0.0)
                            .grow(1.0)
                            .truncate()
                            .help_when_truncated(&name),
                    )
                    .children(
                        status
                            .fault
                            .is_none()
                            .then(|| plugin_buttons(s, node, "engine")),
                    ),
            );
        }
    }
    if let Some(action) = recovery.confirm {
        let (warning, button) = match action {
            RecoveryAction::Restart => (
                "Discard uncaptured plugin edits and restore the last working state?",
                "Discard and restart",
            ),
            RecoveryAction::Replace => (
                "Discard live plugin state, including captures, and load the written score?",
                "Discard and load",
            ),
        };
        panel = panel
            .child(meta_text(warning, theme::warn()).w_full().wrap())
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(8.0)
                    .child(
                        compact_button(
                            "engine-cancel-discard",
                            "Cancel",
                            "Keep current plugin state",
                        )
                        .on_press(|st: &mut DeskState| st.recovery.confirm = None),
                    )
                    .child(
                        compact_button("engine-confirm-discard", button, warning)
                            .on_press(move |st: &mut DeskState| st.request_recovery(action, true)),
                    ),
            );
    } else {
        panel = panel.child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .children(recovery.can_restart().then(|| {
                    compact_button(
                        "engine-restart",
                        "Restart engine",
                        "Restore the last acknowledged program",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.request_recovery(RecoveryAction::Restart, false)
                    })
                }))
                .child(
                    compact_button(
                        "engine-replace",
                        "Load current score",
                        "Start a fresh engine from the current score",
                    )
                    .on_press(|st: &mut DeskState| {
                        st.request_recovery(RecoveryAction::Replace, false)
                    }),
                ),
        );
    }
    Some(panel)
}

pub(crate) fn plugin_buttons(s: &DeskState, node: NodeId, prefix: &str) -> El {
    let status = &s.recovery.status;
    let open = status.editors.contains(&node);
    let label = if open { "Close editor" } else { "Open editor" };
    let capture =
        "Capture the current plugin state for engine restart. The written score stays unchanged.";
    let disabled = status.stopped() || s.services.engine.is_none() || s.loading_seq.is_some();
    let editor_key = format!("{prefix}-editor-{}", node.0);
    let capture_key = format!("{prefix}-capture-{}", node.0);
    let controls = row().gap(6.0).items_center();
    if disabled {
        return controls.child(meta_text("Plugin offline", theme::dim()));
    }
    controls
        .child(
            compact_button(
                editor_key,
                label,
                "Control this plugin's editor in the live engine",
            )
            .on_press(move |st: &mut DeskState| st.plugin_command(node, Some(!open))),
        )
        .child(
            compact_button(capture_key, "Capture", capture)
                .on_press(move |st: &mut DeskState| st.plugin_command(node, None)),
        )
}
