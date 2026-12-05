//! A failing render returns a typed error: kernel panics on any thread,
//! non-finite output, and nothing hangs. Per-node clocks are opt-in and DSP
//! threads flush subnormals.
#![allow(non_snake_case)]

mod E_graph_support;
use E_graph_support::*;
use muz_graph::{GraphError, GraphExecutor, GraphOutput, LiveMixOverride};
use muz_perform::GestureSchedule;
use muz_types::*;
use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::Duration;

/// Two parallel tracks into a master bus; the second runs through `fx`.
fn two_tracks(
    first: impl muz_rt::AudioKernel + 'static,
    second: impl muz_rt::AudioKernel + 'static,
    fx: impl muz_rt::AudioKernel + 'static,
) -> Session {
    let mut s = Session::new();
    let a = s.instrument(first);
    let b = s.instrument(second);
    let b_fx = s.effect(fx);
    let bus = s.effect(Pass(NodeId(9)));
    s.track("ta", a, &[], Some(bus));
    s.track("tb", b, &[b_fx], Some(bus));
    s.master(bus, &[]);
    s
}

fn clicks(id: u32) -> Clicks {
    Clicks {
        id: NodeId(id),
        frames: vec![0],
        amp: 1.,
        latency: 0,
    }
}

/// Runs `work` on its own thread and fails the test if it does not finish:
/// a lost chain used to leave the executor waiting forever.
fn within<T: Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> T {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(work());
    });
    receive
        .recv_timeout(limit)
        .expect("render neither finished nor failed in time")
}

#[test]
fn kernel_panic_in_a_single_chain_is_a_typed_error() {
    let mut s = Session::new();
    let source = s.instrument(clicks(1));
    let bomb = s.effect(Bomb {
        id: NodeId(2),
        after: 3,
    });
    let bus = s.effect(Pass(NodeId(3)));
    s.track("t", source, &[bomb], Some(bus));
    s.master(bus, &[]);
    let (topo, mut exec) = s.build();
    let failure = Err(GraphError::KernelPanicked { node: NodeId(2) });
    assert_eq!(
        exec.try_render_with_events(&topo.spine, RATE, 0, 4096, no_events, None),
        failure
    );
    // The executor stays refused rather than running a broken kernel again.
    assert_eq!(
        exec.try_render_with_events(&topo.spine, RATE, 0, 256, no_events, None),
        failure
    );
    assert!(matches!(
        exec.save_checkpoints(RATE),
        Err(GraphError::KernelPanicked { .. })
    ));
    assert_eq!(exec.node_totals().count(), 3);
}

#[test]
fn kernel_panic_on_a_worker_is_a_typed_error_not_a_hang() {
    let result = within(Duration::from_secs(20), || {
        let (topo, mut exec) = two_tracks(
            clicks(1),
            clicks(2),
            Bomb {
                id: NodeId(3),
                after: 5,
            },
        )
        .build();
        let first = exec.try_render_with_events(&topo.spine, RATE, 0, 8192, no_events, None);
        let mixes = BTreeMap::<NodeId, LiveMixOverride>::new();
        let (mut l, mut r) = ([1.; 256], [1.; 256]);
        let live = exec.try_render_block_live(
            &topo.spine,
            RATE,
            0,
            256,
            no_events,
            &mixes,
            &[],
            &mut l,
            &mut r,
            &mut [],
            &mut [],
        );
        (first, live, l)
    });
    let failure = GraphError::KernelPanicked { node: NodeId(3) };
    assert_eq!(result.0, Err(failure.clone()));
    assert_eq!(result.1, Err(failure));
    assert_eq!(result.2, [0.; 256], "a failed live block is silent");
}

#[test]
fn kernel_panic_in_the_offline_pipeline_is_a_typed_error_not_a_hang() {
    let result = within(Duration::from_secs(20), || {
        let session = two_tracks(
            clicks(1),
            clicks(2),
            Bomb {
                id: NodeId(3),
                after: 40,
            },
        );
        let schedule = GestureSchedule::new(&[], &session.topo.spine, RATE);
        let (_, mut exec) = session.build();
        let first = exec.try_render_scheduled(&schedule, RATE, 0, 256 * 32 * 6);
        let second = exec.try_render_scheduled(&schedule, RATE, 0, 256);
        (first, second)
    });
    let failure = Err(GraphError::KernelPanicked { node: NodeId(3) });
    assert_eq!(result.0, failure);
    assert_eq!(result.1, failure);
}

#[test]
fn legacy_entry_points_panic_instead_of_hanging() {
    let outcome = within(Duration::from_secs(20), || {
        let (topo, mut exec) = two_tracks(
            clicks(1),
            clicks(2),
            Bomb {
                id: NodeId(3),
                after: 2,
            },
        )
        .build();
        let mixes = BTreeMap::<NodeId, LiveMixOverride>::new();
        let (mut l, mut r) = ([0.; 256], [0.; 256]);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for block in 0..16 {
                exec.render_block_live(
                    &topo.spine,
                    RATE,
                    block * 256,
                    256,
                    no_events,
                    &mixes,
                    &[],
                    &mut l,
                    &mut r,
                    &mut [],
                    &mut [],
                );
            }
        }))
        .is_err()
    });
    assert!(outcome);
}

/// A NaN or infinity is reported with its timeline frame even though the
/// track runs through a look-ahead before it reaches the master.
fn poisoned(value: f32) -> (SessionTopology, GraphExecutor) {
    two_tracks(
        clicks(1),
        Poison {
            id: NodeId(2),
            frame: 700,
            value,
        },
        Lookahead::new(NodeId(3), 240),
    )
    .build()
}

#[test]
fn non_finite_master_output_is_a_typed_error() {
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let (topo, mut exec) = poisoned(value);
        assert_eq!(
            exec.try_render_with_events(&topo.spine, RATE, 0, 2000, no_events, None),
            Err(GraphError::NonFiniteOutput {
                output: GraphOutput::Master,
                frame: 700,
                channel: 1,
                source: Some(NodeId(3)),
            }),
            "{value}"
        );
        // Unlike a kernel panic this does not poison the executor.
        exec.reset_all(RATE);
        assert!(
            exec.try_render_with_events(&topo.spine, RATE, 0, 600, no_events, None)
                .is_ok()
        );
    }
}

#[test]
fn non_finite_output_fails_the_scheduled_pipeline_too() {
    let (topo, mut exec) = poisoned(f32::NAN);
    let schedule = GestureSchedule::new(&[], &topo.spine, RATE);
    let result = exec.try_render_scheduled(&schedule, RATE, 0, 256 * 32 * 6);
    assert!(
        matches!(
            result,
            Err(GraphError::NonFiniteOutput {
                output: GraphOutput::Master,
                frame: 700,
                channel: 1,
                ..
            })
        ),
        "{result:?}"
    );
    // Stages stopped at different batches, so the state needs a reset first.
    assert_eq!(
        exec.try_render_scheduled(&schedule, RATE, 0, 256),
        Err(GraphError::ResetRequired)
    );
    exec.reset_all(RATE);
    assert!(exec.try_render_scheduled(&schedule, RATE, 0, 600).is_ok());
}

#[test]
fn non_finite_stem_is_reported_even_when_it_never_reaches_the_master() {
    let mut s = Session::new();
    let good = s.instrument(clicks(1));
    let bad = s.instrument(Poison {
        id: NodeId(2),
        frame: 300,
        value: f32::NAN,
    });
    let bus = s.effect(Pass(NodeId(3)));
    s.track("good", good, &[], Some(bus));
    s.track("stray", bad, &[], None);
    s.master(bus, &[]);
    let (topo, mut exec) = s.build();
    assert!(
        exec.try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, None)
            .is_ok(),
        "an output nobody asked for is not inspected"
    );
    exec.reset_all(RATE);
    let mut stems = BTreeMap::new();
    assert_eq!(
        exec.try_render_with_events(&topo.spine, RATE, 0, 1000, no_events, Some(&mut stems)),
        Err(GraphError::NonFiniteOutput {
            output: GraphOutput::Stem("stray".into()),
            frame: 300,
            channel: 1,
            source: Some(NodeId(2)),
        })
    );
}

#[test]
fn node_clocks_run_only_when_profiling_is_requested() {
    let mut s = Session::new();
    let slow = s.instrument(Slow(NodeId(1)));
    let bus = s.effect(Pass(NodeId(2)));
    s.track("t", slow, &[], Some(bus));
    s.master(bus, &[]);
    let (topo, mut exec) = s.build();
    exec.try_render_with_events(&topo.spine, RATE, 0, 512, no_events, None)
        .unwrap();
    assert!(exec.node_micros().iter().all(|&(_, micros)| micros == 0));
    assert!(
        exec.node_totals()
            .all(|(_, total, peak)| total == 0 && peak == 0)
    );

    exec.set_node_profiling(true);
    exec.try_render_with_events(&topo.spine, RATE, 512, 512, no_events, None)
        .unwrap();
    let slow_micros = exec
        .node_micros()
        .iter()
        .find(|(id, _)| *id == NodeId(1))
        .unwrap()
        .1;
    assert!(slow_micros >= 1000, "{slow_micros}");
    assert!(
        exec.node_totals()
            .any(|(id, total, _)| id == NodeId(1) && total >= 2000)
    );
}

#[test]
fn dsp_threads_flush_subnormals_and_leave_the_caller_untouched() {
    // Sanity: on the test thread a subnormal product survives.
    assert!(subnormal_product() > 0.);

    // One chain: processed on the calling thread.
    let mut s = Session::new();
    let tiny = s.instrument(Tiny(NodeId(1)));
    let bus = s.effect(Pass(NodeId(2)));
    s.track("t", tiny, &[], Some(bus));
    s.master(bus, &[]);
    let (topo, mut exec) = s.build();
    let (left, _) = exec
        .try_render_with_events(&topo.spine, RATE, 0, 1024, no_events, None)
        .unwrap();
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        assert!(
            left.iter().all(|&x| x == 0.),
            "calling thread did not flush"
        );
    }
    assert!(
        subnormal_product() > 0.,
        "caller's float mode was not restored"
    );

    // Parallel chains on workers, block by block and through the pipeline.
    let session = two_tracks(Tiny(NodeId(1)), Tiny(NodeId(2)), Pass(NodeId(3)));
    let schedule = GestureSchedule::new(&[], &session.topo.spine, RATE);
    let (topo, mut exec) = session.build();
    let mut stems = BTreeMap::new();
    exec.try_render_with_events(&topo.spine, RATE, 0, 4096, no_events, Some(&mut stems))
        .unwrap();
    exec.reset_all(RATE);
    let (piped, _) = exec
        .try_render_scheduled(&schedule, RATE, 0, 256 * 32 * 5)
        .unwrap();
    assert_pipeline_ran(&exec);
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        for (name, (left, _)) in &stems {
            assert!(left.iter().all(|&x| x == 0.), "{name} did not flush");
        }
        assert!(piped.iter().all(|&x| x == 0.), "pipeline did not flush");
    }
    assert!(subnormal_product() > 0.);
}
