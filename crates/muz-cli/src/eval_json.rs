//! The `mz eval --json` report: the compiled piece, its timeline and the
//! performed tones of every part.

use anyhow::Result;
use muz_perform::lower_part_performed;
use muz_score::CompiledWorkspace;
use std::collections::BTreeMap;

pub(crate) fn build_eval_json(ws: &CompiledWorkspace) -> Result<serde_json::Value> {
    let spine = &ws.topology.spine;
    let total_end = spine
        .sections
        .last()
        .map_or(muz_types::ScoreTick::ZERO, |s| s.span.end);
    let total_s = spine.ticks_to_seconds(total_end).0;

    let sections: Vec<serde_json::Value> = spine
        .sections
        .iter()
        .map(|sec| {
            let harmony: Vec<serde_json::Value> = sec
                .harmony
                .iter()
                .map(|(tick, chord)| {
                    serde_json::json!({
                        "at_tick": tick.0,
                        "at_s": spine.ticks_to_seconds(*tick).0,
                        // `null` throughout inside an `NC` span.
                        "symbol": chord.as_ref().map(|c| &c.symbol),
                        "root": chord.as_ref().map(|c| &c.root),
                        "bass": chord.as_ref().map(|c| &c.bass),
                        "intervals_semitones": chord.as_ref().map(|c| &c.intervals_semitones),
                    })
                })
                .collect();
            serde_json::json!({
                "id": sec.id,
                "start_tick": sec.span.start.0,
                "end_tick": sec.span.end.0,
                "start_s": spine.ticks_to_seconds(sec.span.start).0,
                "end_s": spine.ticks_to_seconds(sec.span.end).0,
                "meter": sec.meter,
                "meter_changes": sec.meter_changes,
                "tempo": sec.tempo,
                "harmony": harmony,
            })
        })
        .collect();

    let automations: Vec<serde_json::Value> = ws
        .topology
        .automations
        .iter()
        .map(|auto| {
            let waypoints: Vec<serde_json::Value> = auto
                .waypoints
                .iter()
                .map(|(tick, value, smooth)| {
                    serde_json::json!({
                        "tick": tick.0,
                        "time_s": muz_perform::ticks_to_seconds_through_tail(spine, *tick).0,
                        "value": value,
                        "smooth": smooth,
                    })
                })
                .collect();
            serde_json::json!({
                "target_node": auto.target_node.0,
                "node_path": auto.node_path,
                "param": auto.param.0,
                "start_tick": auto.span.start.0,
                "end_tick": auto.span.end.0,
                // Automation runs on through the export tail, so its times do
                // not stop at the end of the form.
                "start_s": muz_perform::ticks_to_seconds_through_tail(spine, auto.span.start).0,
                "end_s": muz_perform::ticks_to_seconds_through_tail(spine, auto.span.end).0,
                "from_value": auto.from_value,
                "to_value": auto.to_value,
                "smooth": auto.smooth,
                "waypoints": waypoints,
            })
        })
        .collect();

    let mut performed_parts: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for (part_id, part) in &ws.parts {
        let perf = ws.part_performance.get(part_id);
        let lowered = lower_part_performed(part, perf, spine)
            .map_err(|e| anyhow::anyhow!("lowering part `{part_id}` failed: {e}"))?;
        let tones: Vec<serde_json::Value> = lowered
            .tones
            .iter()
            .map(|t| {
                let meta = lowered.tone_meta.get(&t.tone_id);
                let tags: &[String] = meta.map_or(&[], |m| m.tags.as_slice());
                let articulation = meta.and_then(|m| m.articulation.as_deref());
                let is_slur = tags.iter().any(|tag| tag.eq_ignore_ascii_case("slur"))
                    || articulation.is_some_and(|a| {
                        a.eq_ignore_ascii_case("slur") || a.eq_ignore_ascii_case("legato")
                    });
                // The syllable a `lyrics` line gives the tone, else the note's own
                // `lyric` field; tags never become lyrics.
                let lyric = if !t.lyric.is_empty() {
                    t.lyric.clone()
                } else {
                    meta.and_then(|m| m.vocal.lyric.clone()).unwrap_or_default()
                };
                serde_json::json!({
                    "tone_id": t.tone_id.0,
                    "voicing_id": t.voicing_id.0,
                    "start_tick": t.tick_span.start.0,
                    "end_tick": t.tick_span.end.0,
                    "onset_s": t.onset.0,
                    "release_s": t.release.0,
                    "dur_s": (t.release.0 - t.onset.0).max(0.0),
                    "pitch_midi": t.pitch_midi,
                    "velocity": t.velocity,
                    "tie_from": t.tie_from,
                    "lyric": lyric,
                    "vocal": meta.map(|m| &m.vocal),
                    "phones": t.phones,
                    "tags": tags,
                    "articulation": articulation,
                    "slur": is_slur,
                    "bend_semitones": meta.and_then(|m| m.bend_semitones),
                    "cc": meta.map_or(&[][..], |m| m.cc.as_slice()),
                    "express": meta.map(|m| &m.express),
                })
            })
            .collect();

        let mut gestures_sorted = lowered.extra_gestures.clone();
        gestures_sorted.sort_by(|a, b| a.0.0.total_cmp(&b.0.0));
        let gestures: Vec<serde_json::Value> = gestures_sorted
            .into_iter()
            .map(|(at, kind)| match kind {
                muz_types::GestureKind::PitchBend { semitones } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "pitch_bend",
                    "semitones": semitones,
                }),
                muz_types::GestureKind::ControlChange { cc, value } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "control_change",
                    "cc": cc,
                    "value": value,
                }),
                muz_types::GestureKind::Keyswitch { key } => serde_json::json!({
                    "time_s": at.0,
                    "kind": "keyswitch",
                    "key": key,
                }),
                other => serde_json::json!({
                    "time_s": at.0,
                    "kind": other,
                }),
            })
            .collect();

        performed_parts.insert(
            part_id.clone(),
            serde_json::json!({
                "tones": tones,
                "gestures": gestures,
            }),
        );
    }

    Ok(serde_json::json!({
        "piece": ws.topology.piece_name,
        "loaded_files": ws.loaded_files,
        "topology": ws.topology,
        "parts": ws.parts,
        "part_performance": ws.part_performance,
        "timeline": {
            "total_s": total_s,
            "tail_s": spine.tail_s,
            "sections": sections,
            "automations": automations,
        },
        "performed": performed_parts,
    }))
}
