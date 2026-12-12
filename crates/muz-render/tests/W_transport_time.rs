#![allow(non_snake_case)]
use muz_render::{LiveRender, PrepareOptions, PreparedRender, ensure_renderable_topology};

/// Start a contiguous run the same way as a live seek or a loop wrap.
/// Restore the gesture chase at the absolute position and clear FX history.
fn seek(live: &mut LiveRender, start: u64) -> Vec<f32> {
    live.executor.reset_all(live.sample_rate);
    let mut events = live.schedule.render_events();
    let mut result = vec![];
    let mut left = [0.; 256];
    let mut right = [0.; 256];
    let mix = Default::default();
    for n in [97, 256, 43, 19].into_iter().cycle() {
        live.executor
            .try_render_block_live(
                &live.schedule.tempo,
                live.sample_rate,
                start + result.len() as u64,
                n,
                &mut events,
                &mix,
                &[],
                &mut left,
                &mut right,
                &mut [],
                &mut [],
            )
            .unwrap();
        result.extend_from_slice(&left[..n]);
        if result.len() > live.sample_rate as usize + 1000 {
            return result;
        }
    }
    unreachable!()
}

#[test]
fn live_seek_and_loop_restart_at_the_destination_tempo() {
    let src = r#"piece seek
meter 4/4
tempo 120bpm, b: 60bpm
form a:1 b:1
part keys in a = note(C4, 0.5beats)
part keys in b = note(C4, 0.5beats)
track t = keys -> synth.studio() -> fx.delay(time = 1beats, mix = 1, feedback = 0) -> master
"#;
    let ws = muz_score::compile_source_str("seek.mz", src).unwrap();
    for rate in [44100, 48000] {
        let opts = PrepareOptions {
            sample_rate: rate,
            offline: false,
            ..Default::default()
        };
        let prepared = PreparedRender::prepare(&ws, ensure_renderable_topology(&ws), &opts)
            .unwrap_or_else(|e| panic!("{e}"));
        let (mut live, _plugins) = prepared.into_live();
        let first = seek(&mut live, 0);
        let second = seek(&mut live, u64::from(rate) * 2);
        for (audio, expected) in [(&first, rate / 2), (&second, rate)] {
            let onset = audio
                .iter()
                .position(|s| s.abs() > 1e-6)
                .expect("audible repeat");
            assert!(
                onset.abs_diff(expected as usize) < 128,
                "{onset} vs {expected}"
            );
        }
        assert!(seek(&mut live, 0) == first);
        assert!(seek(&mut live, u64::from(rate) * 2) == second);
    }
}
