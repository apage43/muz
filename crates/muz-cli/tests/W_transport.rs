#![allow(non_snake_case)]
mod W_cli_common;
use W_cli_common::Project;
use muz_types::{FormSpine, ScoreTick};

fn render(project: &Project, id: Option<&str>) -> Vec<f32> {
    let file = format!("{}.wav", id.unwrap_or("full"));
    let mut args = vec!["render", "--no-daemon", "piece.mz", "-o", &file];
    if let Some(id) = id {
        args.extend(["--section", id]);
    }
    let output = project.mz(&args);
    assert!(output.ok, "{}", output.all());
    let wav = hound::WavReader::open(project.path(&file)).unwrap();
    assert_eq!(wav.spec().sample_rate, 48000);
    assert_eq!(wav.spec().channels, 2);
    wav.into_samples::<f32>().map(Result::unwrap).collect()
}

#[test]
fn transport_boundaries_match_score_and_render() {
    let project = Project::new();
    let src = include_str!("../../muz-score/tests/data/transport.mz");
    project.write("piece.mz", src);
    let ws = muz_score::compile_source_str("piece.mz", src).unwrap();
    let spine: &FormSpine = &ws.topology.spine;
    let report = project.mz(&["eval", "--json", "piece.mz"]);
    assert!(report.ok, "{}", report.all());
    let json: serde_json::Value = serde_json::from_str(&report.stdout).unwrap();
    let time = &json["timeline"];
    assert_eq!(time["ppq"], 960_000);
    for (part, table, count) in [
        (None, &time["bars"], 4),
        (Some("poly"), &time["local_bars"]["poly"], 5),
    ] {
        let bars = table.as_array().unwrap();
        assert_eq!(bars.len(), count);
        let map = spine.bar_map(part);
        let mut tick = ScoreTick::ZERO;
        for bar in bars {
            let entry = map.at(tick).unwrap();
            assert_eq!(bar["bar"], entry.number);
            assert_eq!(bar["section"], spine.sections[entry.section_index].id);
            assert_eq!(bar["section_bar"], entry.section_bar);
            assert_eq!(bar["meter"]["unit"], entry.bar.meter.unit);
            assert_eq!(bar["start_tick"], tick.0);
            for (i, beat) in bar["beats"].as_array().unwrap().iter().enumerate() {
                assert_eq!(beat["start_tick"], tick.0);
                let (number, span) = entry.bar.beat_at(tick).unwrap();
                assert_eq!(number as usize, i + 1);
                for (key, t) in [("start_s", tick), ("end_s", span.end)] {
                    assert!(
                        (beat[key].as_f64().unwrap() - spine.ticks_to_seconds(t).0).abs() < 1e-12
                    );
                }
                tick = span.end;
                assert_eq!(beat["end_tick"], tick.0);
            }
            assert_eq!(bar["end_tick"], tick.0);
        }
        assert_eq!(tick, ScoreTick(9_600_000));
        assert!(map.at(tick).is_none());
    }
    let tail = &time["export_tail"];
    assert_eq!(tail["start_s"], time["total_s"]);
    assert_eq!(tail["start_tick"], 9_600_000);
    assert_eq!(tail["end_tick"], 9_988_000);
    assert_eq!(tail["until_silent"], false);
    let full = render(&project, None);
    let mut cursor = 0;
    for section in time["sections"].as_array().unwrap() {
        let id = section["id"].as_str().unwrap();
        let block = render(&project, Some(id));
        let range = muz_graph::plan_section_render(spine, id, 48000).unwrap();
        assert_eq!(range.start_frame, cursor);
        let frames = section["end_s"].as_f64().unwrap() * 48000.0;
        let end = if range.ends_form {
            frames.ceil()
        } else {
            frames.round()
        } as u64;
        assert_eq!(range.end_frame, end);
        let next = end + if range.ends_form { 12000 } else { 0 };
        assert_eq!(block.len(), (next - cursor) as usize * 2);
        assert!(
            block == full[cursor as usize * 2..next as usize * 2],
            "section {id}"
        );
        cursor = next;
    }
    assert_eq!(cursor as usize * 2, full.len());
}
