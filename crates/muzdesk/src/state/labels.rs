//! Make short labels once per topology. Keep the name used by routing,
//! edit records and accessibility independent of the available pixels.
use super::*;
use std::collections::BTreeSet;

fn shorten(name: &str, limit: usize) -> String {
    if name.chars().count() <= limit {
        return name.to_owned();
    }
    let words: Vec<_> = name
        .split(['_', '-', ' '])
        .filter(|s| !s.is_empty())
        .collect();
    if let [.., kind, number] = words.as_slice()
        && number.chars().all(|c| c.is_ascii_digit())
    {
        let tail = format!("{kind} {number}");
        if tail.chars().count() <= limit {
            return tail;
        }
        if let [first, group, ..] = words.as_slice()
            && group.chars().all(|c| c.is_ascii_digit())
        {
            let short = format!(
                "{}{group} · {number}",
                first.chars().next().unwrap().to_ascii_uppercase()
            );
            if short.chars().count() <= limit {
                return short;
            }
        }
    }
    let mut compact = String::new();
    for word in words {
        if word.chars().all(|c| c.is_ascii_digit()) {
            compact.push_str(word);
        } else if let Some(first) = word.chars().next() {
            compact.extend(first.to_uppercase());
            compact.extend(word.chars().skip(1).filter(char::is_ascii_digit));
        }
    }
    if compact.chars().count() >= 3
        && compact.chars().count() <= limit
        && compact.chars().any(|c| c.is_ascii_digit())
    {
        return compact;
    }
    let suffix = name.chars().count() - (limit - 4);
    format!(
        "{}…{}",
        name.chars().take(3).collect::<String>(),
        name.chars().skip(suffix).collect::<String>()
    )
}

fn distinct<'a>(ids: impl Iterator<Item = &'a str>, limit: usize) -> Vec<String> {
    let ids: Vec<_> = ids.collect();
    // An abbreviated long name must never evict a short literal name.
    let mut used: BTreeSet<String> = ids
        .iter()
        .filter(|id| id.chars().count() <= limit)
        .map(|id| (*id).to_owned())
        .collect();
    let mut seen = BTreeSet::new();
    let mut next = 1;
    ids.into_iter()
        .map(|id| {
            let name = shorten(id, limit);
            if (name == id && seen.insert(id)) || used.insert(name.clone()) {
                return name;
            }
            loop {
                let prefix = format!("{next}·");
                next += 1;
                let skip = name
                    .chars()
                    .count()
                    .saturating_sub(limit.saturating_sub(prefix.chars().count()));
                let candidate = format!("{prefix}{}", name.chars().skip(skip).collect::<String>());
                if used.insert(candidate.clone()) {
                    break candidate;
                }
            }
        })
        .collect()
}

pub(super) fn label_strips(strips: &mut [StripInfo]) {
    let names = distinct(strips.iter().map(|strip| strip.id.as_str()), 8);
    for (strip, name) in strips.iter_mut().zip(names) {
        strip.short_name = name;
    }
}

pub(super) fn label_groups(groups: &mut [BusGroup]) {
    let names = distinct(groups.iter().map(|group| group.display_name.as_str()), 10);
    for (group, name) in groups.iter_mut().zip(names) {
        group.display_name = name;
    }
}

impl DeskState {
    pub(crate) fn track_label(&self, ti: usize) -> &str {
        self.strips
            .get(ti)
            .filter(|strip| !strip.is_bus)
            .map_or("track", |strip| &strip.short_name)
    }

    pub(crate) fn bus_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.bus_groups()
            .iter()
            .find(|g| g.bus_id == id)
            .map_or(id, |g| g.display_name.as_str())
    }
}

pub(super) fn push_controls(
    params: &mut Vec<StripParamReadout>,
    dev: &DeviceInstanceSpec,
    di: usize,
    stage: &str,
) {
    let group_title = format!("{stage}: {}", dev.spec.type_id);
    for pspec in &dev.spec.params {
        let explicit = dev.param_values.iter().find(|(idx, _)| *idx == pspec.index);
        let val = explicit.map(|(_, v)| *v).unwrap_or(pspec.default_value);
        params.push(StripParamReadout {
            domain: pspec.domain,
            node_id: dev.node_id,
            node_path: dev.path.clone(),
            device_group: group_title.clone(),
            device_index: di,
            explicitly_set: explicit.is_some(),
            param_idx: pspec.index,
            param_id: pspec.id.clone(),
            label: if pspec.id == "gain_db" {
                format!("{stage} gain")
            } else {
                pspec.label.clone()
            },
            scale: pspec.scale,
            value: val,
            default_value: val,
            formatted: format_param_value(val, pspec.scale, pspec.domain),
            normalized: param_to_norm(val, pspec.scale),
        });
    }
}

#[test]
fn collisions_keep_differentiating_suffixes_and_respect_unicode_boundaries() {
    let labels = distinct(
        [
            "section_1_instrument_01",
            "section_1_instrument_02",
            "section_2_instrument_01",
            "long_один_tail",
            "long_два_tail",
            "S1 · 01",
        ]
        .into_iter(),
        8,
    );
    assert_eq!(labels.iter().collect::<BTreeSet<_>>().len(), labels.len());
    assert!(labels.iter().all(|n| n.chars().count() <= 8));
    assert!(labels[0].ends_with("01"));
    assert!(labels[1].ends_with("02"));
    assert_eq!(labels[5], "S1 · 01");
}

#[test]
fn dense_labels_survive_grouping_and_keyboard_navigation() {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    let ws =
        muz_score::compile_source_str("dense.mz", include_str!("../../tests/fixtures/dense.mz"))
            .unwrap();
    let mut desk = DeskState::from_compiled_workspace(ws, None, None, true, String::new());
    crate::scenes::scene_mix_view(&mut desk);
    assert_eq!(
        desk.bus_groups()
            .iter()
            .map(|g| &g.display_name)
            .collect::<BTreeSet<_>>()
            .len(),
        5
    );
    assert_eq!(
        desk.strips
            .iter()
            .filter(|s| !s.is_bus)
            .map(|s| &s.short_name)
            .collect::<BTreeSet<_>>()
            .len(),
        30
    );
    let i = desk.selection.track;
    assert!(desk.collapsed_buses.contains(&desk.strips[i].output_target));
    assert!(
        desk.strips[i]
            .params
            .iter()
            .any(|p| p.label == "Instrument gain")
    );
    assert!(
        desk.strips[i]
            .params
            .iter()
            .any(|p| p.label == "Insert 1 gain")
    );
    assert_eq!(desk.strips[i].gain_db, -18.);
    for size in [(1280., 720.), (1366., 768.), (1920., 1080.)] {
        let mut d = desk.clone();
        d.viewport = size;
        let mut rt = Runtime::new(d, crate::view::desk_view, size, Env::new(true, 1.));
        rt.set_tab_visits_controls(true);
        rt.frame(0.);
        rt.frame(0.016);
        assert!(rt.presented(&format!("lane-name-{i}")).is_some());
        assert!(rt.presented("inspector-full-name").is_some());
        let labels = rt.accessibility_json().to_string();
        for index in 0..3 {
            let full = format!("Inspect {}", rt.state.strips[index].id);
            assert_eq!(labels.matches(&full).count(), 1, "{full}");
        }
        if size.0 == 1366. {
            let mut seen = Vec::new();
            for _ in 0..160 {
                rt.key(KeyEvent {
                    key: Key::Tab,
                    mods: Mods::default(),
                });
                rt.frame(0.016);
                let focus = rt
                    .elements()
                    .iter()
                    .find(|el| el.focused)
                    .and_then(|el| el.key.clone());
                if let Some(key) = focus
                    && key.starts_with("strip-name-")
                {
                    seen.push(key);
                    if seen.len() == 3 {
                        break;
                    }
                }
            }
            assert_eq!(seen, ["strip-name-0", "strip-name-1", "strip-name-2"]);
            rt.key(KeyEvent {
                key: Key::Enter,
                mods: Mods::default(),
            });
            rt.frame(0.016);
            assert_eq!(rt.state.selection.track, 2);
            assert!(rt.presented("lane-name-2").is_some());
            for button in [
                "toggle-flow",
                "flow-mode-Devices",
                "toggle-sketch",
                "toggle-keys",
                "toggle-source",
                "source-close-btn",
            ] {
                let ([x, y, w, h], _) = rt
                    .presented(button)
                    .unwrap_or_else(|| panic!("missing {button}"));
                rt.pointer_down(x + w / 2., y + h / 2.);
                rt.pointer_up(x + w / 2., y + h / 2.);
                rt.frame(0.016);
                assert_eq!(
                    rt.state.selection.track, 2,
                    "selection changed after {button}"
                );
            }
            assert_eq!(rt.state.shell.flow_mode, crate::FlowMode::Devices);
            assert_eq!(rt.state.shell.dock, Some(crate::Dock::Sketch));
            assert!(rt.state.shell.keys_open);
            assert_eq!(rt.state.shell.stage, crate::Stage::Timeline);
            assert_eq!(rt.state.track_label(2), "S1 · 03");
            crate::scenes::scene_review_abx(&mut rt.state);
            rt.state.shell.review_tab = crate::ReviewTab::PendingEdits;
            rt.invalidate();
            rt.frame(0.016);
            assert!(rt.presented("chg-scope-0-0").is_some());
        }
    }
}
