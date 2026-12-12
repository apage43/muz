//! Per-device cost and declared seek support, independent of strip totals.
use super::*;

fn cost(s: &DeskState, node: NodeId) -> Option<(f32, &'static str)> {
    s.node_cpu_pct
        .get(&node)
        .map(|n| (*n, "live"))
        .or_else(|| s.measured_cpu_pct.get(&node).map(|n| (*n, "offline")))
}

pub(super) fn panel(s: &DeskState, w: f32, h: f32) -> El {
    let mut devices: Vec<_> = s
        .document
        .topology
        .devices
        .iter()
        .map(|d| (d, cost(s, d.node_id)))
        .collect();
    devices.sort_by(|(a, ca), (b, cb)| {
        let score = |n: &Option<(f32, &str)>| n.map_or(-1.0, |(v, _)| v);
        score(cb)
            .total_cmp(&score(ca))
            .then(
                a.spec
                    .supports_exact_checkpoint
                    .cmp(&b.spec.supports_exact_checkpoint),
            )
            .then(a.path.cmp(&b.path))
    });
    let mut rows = col().w(w).gap(2.0);
    for (dev, cpu) in devices {
        let nid = dev.node_id;
        let name = format!("{} · {}", dev.path, dev.spec.type_id);
        let usage = cpu
            .map(|(n, mode)| format!("{n:.1}% {mode}"))
            .unwrap_or_else(|| "Unmeasured".into());
        let replay = !dev.spec.supports_exact_checkpoint;
        let selected = s.selection.device == Some(nid);
        let inspect = crate::widgets::name_button(row(), format!("Inspect {name}"), move |st| st.open_inspector_for_node(nid))
            .key(format!("flow-device-{}",nid.0))
            .grow(1.0).min_w(0.0).h(32.0).items_center().gap(8.0).px(6.0)
            .fill(if selected { theme::accent_fill() } else { theme::surface() })
            .hover(theme::hover_subtle())
            .child(meta_mono(usage,theme::text()).w(94.0))
            .child(control_text(&name,theme::text()).grow(1.0).min_w(0.0).truncate().help_when_truncated(&name))
            .children(replay.then(|| tag("Needs replay",theme::warn_fill(),theme::warn())
                .key(format!("flow-replay-{}",nid.0))
                .help("This device cannot save exact state. Starting partway through may require a cached stem or replay from the beginning.")));
        let mut line = row().w(w).items_center().gap(6.0).child(inspect);
        if dev.is_external_plugin() {
            line = line.child(crate::view::recovery::plugin_buttons(s, nid, "flow"));
        }
        if s.document.workspace.device_origins.contains_key(&nid)
            || s.strips
                .iter()
                .any(|strip| strip.chain_nodes.contains(&nid) || strip.node_id == nid)
        {
            line = line.child(
                link(
                    format!("flow-source-{}", nid.0),
                    "Source",
                    format!("Find {name} in Source"),
                )
                .on_press_tx(move |st: &mut DeskState, tx: &mut Tx| st.jump_to_device(nid, tx)),
            );
        }
        rows = rows.child(line);
    }
    col()
        .key("flow-devices")
        .size(w, h)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .clip_rounded(4.)
        .child(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    #[test]
    fn costly_insert_opens_its_own_source_and_unmeasured_devices_still_display_replay_limits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("path.mz");
        std::fs::write(&file, "piece path\nmeter 4/4\ntempo 120bpm\nform main:1\npart line in main : Poly { score { | c4:w | } }\ntrack melody = line -> synth.studio() -> hp(50Hz) -> master\n").unwrap();
        let mut desk = DeskState::load_project_dir(&file, true);
        let strip = &desk.strips[0];
        let instrument = strip.chain_nodes[0];
        let insert = strip.chain_nodes[1];
        desk.document
            .topology
            .devices
            .iter_mut()
            .find(|d| d.node_id == instrument)
            .unwrap()
            .spec
            .supports_exact_checkpoint = false;
        desk.measured_cpu_pct.insert(insert, 29.0);
        desk.viewport = (1280., 720.);
        desk.shell.dock = Some(crate::Dock::Flow);
        desk.shell.flow_mode = FlowMode::Devices;
        desk.shell.dock_maximized = true;
        let mut rt = Runtime::new(
            desk,
            crate::view::desk_view,
            (1280., 720.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        rt.frame(0.016);
        let replay_y = rt
            .presented(&format!("flow-replay-{}", instrument.0))
            .unwrap()
            .0[1];
        let [x, y, w, h] = rt
            .presented(&format!("flow-source-{}", insert.0))
            .unwrap()
            .0;
        assert!(y < replay_y);
        rt.pointer_down(x + w * 0.5, y + h * 0.5);
        rt.pointer_up(x + w * 0.5, y + h * 0.5);
        rt.frame(0.016);
        assert_eq!(rt.state.selection.device, Some(insert));
        assert_eq!(rt.state.shell.stage, crate::Stage::Source);
        assert!(rt.state.shell.trail.label().unwrap().contains("Device"));
    }
}
