use super::*;
use muz_types::{ParamIdx, ScoreTick, TickSpan};

const NODE: NodeId = NodeId(4);
const KEY: ParamIdx = ParamIdx(7);

fn epoch(generation: u64) -> Epoch {
    Epoch {
        generation,
        client_id: 12,
        lease_epoch: 3,
    }
}

fn state(program: u64) -> State {
    let ws =
        muz_score::compile_source_str("piece.mz", "piece probe\nmeter 4/4\nform a:1\n").unwrap();
    let mut s = State::new(program, ws.source.image());
    s.plugins.insert(
        NODE,
        PluginState {
            fingerprint: "test.plugin.v1".into(),
            capture: None,
            dirty: false,
        },
    );
    s
}

fn install(program: u64) -> Action {
    Action::Install {
        state: Box::new(state(program)),
        gapless: false,
    }
}

// A command reaches the fake only after deserialization and fencing. It
// reports the program that reached the sink separately from installation.
struct Fake {
    fence: WorkerFence,
    active: Option<State>,
    calls: usize,
}

impl Fake {
    fn new(epoch: Epoch) -> Self {
        Self {
            fence: WorkerFence::new(epoch),
            active: None,
            calls: 0,
        }
    }

    fn send(&mut self, cmd: &Command) -> Ack {
        let wire = serde_json::to_vec(cmd).unwrap();
        let ack = self
            .fence
            .dispatch(&serde_json::from_slice(&wire).unwrap(), |action| {
                self.calls += 1;
                let audible = self.active.as_ref().map(|s| s.program);
                let mut captured = None;
                if let Action::Install { state, .. } | Action::Restore(state) = action {
                    muz_score::CompileSession::new()
                        .compile_image(&state.source)
                        .unwrap();
                    self.active = Some(*state.clone());
                }
                let s = self.active.as_mut().unwrap();
                s.position.sample_rate = 48_000;
                match action {
                    Action::Parameter(node, key, value) => {
                        s.controls
                            .params
                            .entry(*node)
                            .or_default()
                            .insert(*key, *value);
                    }
                    Action::SetPlaying(playing) => s.position.playing = *playing,
                    Action::Looping(enable) => s.looping = *enable,
                    Action::Loop(span) => s.loop_span = *span,
                    Action::Capture(_) => captured = Some(vec![1, 2, 3]),
                    _ => {}
                }
                Ok(Applied {
                    observation: Observation {
                        installed: s.program,
                        audible,
                        position: s.position,
                        dirty_plugins: BTreeSet::new(),
                    },
                    captured,
                    refusal: None,
                })
            })
            .unwrap();
        serde_json::from_slice(&serde_json::to_vec(&ack).unwrap()).unwrap()
    }
}

fn ready(now: Instant) -> (Supervisor, Fake) {
    let mut desk = Supervisor::new(epoch(1), Duration::from_secs(2), now);
    let mut worker = Fake::new(epoch(1));
    let ack = worker.send(desk.issue(3, install(1), now).unwrap());
    assert!(desk.receive(ack, now));
    (desk, worker)
}

#[test]
fn pending_edit_crosses_death_once_with_the_acknowledged_position_and_controls() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    for action in [
        Action::Loop(Some(TickSpan {
            start: ScoreTick(4),
            end: ScoreTick(42),
        })),
        Action::Looping(true),
        Action::Parameter(NODE, KEY, 0.125),
        Action::SetPlaying(true),
    ] {
        let ack = worker.send(desk.issue(3, action, now).unwrap());
        assert!(desk.receive(ack, now));
    }
    let mut observation = Observation {
        installed: 1,
        audible: Some(1),
        position: Position {
            tick: ScoreTick(21),
            frame: 89,
            sample_rate: 48_000,
            playing: true,
        },
        dirty_plugins: BTreeSet::new(),
    };
    let progress = Progress {
        epoch: epoch(1),
        through: 5,
        serial: 1,
        observation: observation.clone(),
    };
    assert!(desk.observe(progress.clone(), now));
    let pending = desk
        .issue(3, Action::Parameter(NODE, KEY, 0.375), now)
        .unwrap()
        .clone();
    let late = worker.send(&pending);
    assert!(desk.fail(epoch(1), Fault::Exited("child exited".into())));
    desk.abandon_swap(); // An interrupted parameter edit still needs replay.
    assert!(!desk.receive(late.clone(), now));
    let next = epoch(2);
    let mut replacement = Fake::new(next);
    let restored = replacement.send(desk.restart(next, false, now).unwrap());
    assert!(!desk.receive(late, now));
    assert!(!desk.observe(progress, now));
    assert!(desk.receive(restored, now));
    let s = replacement.active.as_ref().unwrap();
    observation.position.playing = false;
    assert_eq!(s.position, observation.position);
    assert_eq!(s.controls.params[&NODE][&KEY], 0.125);
    assert!(s.looping && s.loop_span.unwrap().end == ScoreTick(42));
    let edit = desk.pending().unwrap();
    assert_eq!(edit.stamp.operation, pending.stamp.operation);
    assert_eq!(edit.stamp.sequence, 2);
    let ack = replacement.send(edit);
    assert_eq!(replacement.send(edit), ack);
    assert_eq!(replacement.calls, 2);
    assert!(desk.receive(ack.clone(), now));
    assert!(!desk.receive(ack, now));
    assert!(desk.pending().is_none());
    assert_eq!(desk.state(), replacement.active.as_ref());
    assert_eq!(desk.state().unwrap().controls.params[&NODE][&KEY], 0.375);
}

#[test]
fn a_hung_load_cannot_hide_behind_heartbeats_or_publish_an_old_graph_after_daemon_restart() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    let cmd = desk.issue(4, install(2), now).unwrap().clone();
    let stale = worker.send(&cmd);
    let mut observation = stale.result.clone().unwrap().observation;
    observation.installed = 1;
    assert!(desk.observe(
        Progress {
            epoch: epoch(1),
            through: 1,
            serial: 2,
            observation
        },
        now + Duration::from_secs(1)
    ));
    assert_eq!(
        desk.poll(now + Duration::from_secs(2)).unwrap().reason,
        Fault::Timeout
    );
    assert_eq!(desk.state().unwrap().program, 1);
    assert_eq!(desk.restart(epoch(1), false, now), Err(Refusal::Epoch));
    let next = Epoch {
        lease_epoch: 1,
        client_id: 7,
        ..epoch(2)
    };
    let mut fresh = Fake::new(next);
    let ack = fresh.send(desk.restart(next, false, now).unwrap());
    assert!(desk.receive(ack, now));
    assert!(!desk.receive(stale, now));
    assert!(!desk.fail(epoch(1), Fault::LostSupervisor));
    assert_eq!(
        fresh.fence.dispatch(&cmd, |_| unreachable!()),
        Err(Refusal::Epoch)
    );
    let edit = fresh.send(desk.pending().unwrap());
    assert!(desk.receive(edit, now));
    assert_eq!(desk.state().unwrap().program, 2);
    assert_eq!(desk.audible(), Some(1));
    assert_eq!(desk.revision(), 4);
    assert!(desk.fail(next, Fault::LostSupervisor));
    assert_eq!(desk.state().unwrap().program, 2);
    let mut third = Fake::new(epoch(3));
    let ack = third.send(desk.restart(epoch(3), false, now).unwrap());
    assert!(desk.receive(ack, now));
    assert_eq!(desk.state(), third.active.as_ref());
}

#[test]
fn repeated_plugin_startup_failure_requires_explicit_repair() {
    let now = Instant::now();
    let mut desk = Supervisor::<()>::new(epoch(1), Duration::from_secs(1), now);
    desk.issue(1, install(1), now).unwrap();
    for n in 1..=2 {
        let mut worker = WorkerFence::new(epoch(n));
        let ack = worker
            .dispatch(desk.pending().unwrap(), |_| {
                Err(Fault::Plugin {
                    node: NODE,
                    detail: "activation failed".into(),
                })
            })
            .unwrap();
        assert!(desk.receive(ack, now));
        assert!(matches!(
            desk.fault().unwrap().reason,
            Fault::Plugin { node: NODE, .. }
        ));
        assert!(desk.pending().is_none());
        desk.abandon_swap(); // Initial startup has no previous program.
        if n == 1 {
            desk.restart(epoch(2), false, now).unwrap();
        }
    }
    assert_eq!(
        desk.restart(epoch(3), false, now),
        Err(Refusal::RepeatedFailure)
    );
    let mut repaired = state(2);
    repaired.plugins.clear();
    let mut fresh = Fake::new(epoch(3));
    let ack = fresh.send(desk.replace(epoch(3), 2, repaired, now).unwrap());
    assert!(desk.receive(ack, now));
    assert!(!desk.needs_repair());
    assert_eq!(desk.state().unwrap().program, 2);
}

#[test]
fn a_dirty_editor_requires_acknowledging_the_last_safe_capture() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    let ack = worker.send(desk.issue(3, Action::Capture(NODE), now).unwrap());
    assert!(desk.receive(ack, now));
    let ack = worker.send(
        desk.issue(
            3,
            Action::Editor {
                node: NODE,
                open: true,
            },
            now,
        )
        .unwrap(),
    );
    assert!(desk.receive(ack, now));
    assert_eq!(
        desk.issue(3, Action::Capture(NODE), now),
        Err(Refusal::UnsafeCapture)
    );
    desk.issue(3, Action::Effect(()), now).unwrap();
    desk.fail(epoch(1), Fault::Device("disconnected".into()));
    assert_eq!(desk.restart(epoch(2), false, now), Err(Refusal::Uncaptured));
    let mut fresh = Fake::new(epoch(2));
    let ack = fresh.send(desk.restart(epoch(2), true, now).unwrap());
    assert!(desk.receive(ack, now));
    assert!(desk.pending().is_none());
    let plugin = &fresh.active.as_ref().unwrap().plugins[&NODE];
    assert!(!plugin.dirty);
    assert!(!desk.state().unwrap().plugins[&NODE].dirty);
    assert_eq!(plugin.capture.as_ref().unwrap().bytes, [1, 2, 3]);
}

#[test]
fn bad_order_conflicts_and_stale_addresses_do_not_reach_the_worker() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    assert_eq!(
        desk.issue(2, Action::SetPlaying(true), now),
        Err(Refusal::Program)
    );
    let cmd = desk
        .issue(3, Action::SetPlaying(true), now)
        .unwrap()
        .clone();
    let mut gap = cmd.clone();
    gap.stamp.sequence += 1;
    assert_eq!(
        worker.fence.dispatch(&gap, |_| unreachable!()),
        Err(Refusal::Order)
    );
    let mut wrong = cmd.clone();
    wrong.stamp.expected_program = Some(2);
    assert_eq!(
        worker.fence.dispatch(&wrong, |_| unreachable!()),
        Err(Refusal::Program)
    );
    let mut reply = worker.send(&cmd);
    let mut conflict = cmd;
    conflict.action = Action::SetPlaying(false);
    assert_eq!(
        worker.fence.dispatch(&conflict, |_| unreachable!()),
        Err(Refusal::Order)
    );
    reply.result.as_mut().unwrap().observation.installed = 7;
    assert!(desk.receive(reply, now));
    assert_eq!(desk.fault().unwrap().reason, Fault::InvalidReply);
    assert_eq!(desk.state().unwrap().program, 1);
}

#[test]
fn repaired_program_retries_never_boot_the_broken_graph() {
    let now = Instant::now();
    let (mut desk, _) = ready(now);
    desk.fail(epoch(1), Fault::LostSupervisor);
    let repair = desk.replace(epoch(2), 4, state(2), now).unwrap().stamp;
    assert!(desk.fail(epoch(2), Fault::Device("disconnected".into())));
    desk.abandon_swap(); // Explicit replacement is a new bootstrap.
    assert_eq!(desk.state().unwrap().program, 1);
    let retry = desk.restart(epoch(3), false, now).unwrap();
    assert_eq!(retry.stamp.operation, repair.operation);
    assert!(matches!(&retry.action,Action::Install {state,..} if state.program == 2));
    let mut fresh = Fake::new(epoch(3));
    let ack = fresh.send(retry);
    assert!(desk.receive(ack, now));
    assert_eq!(desk.state().unwrap().program, 2);
    assert!(!desk.state().unwrap().position.playing);
}

fn refuse(worker: &mut Fake, cmd: &Command) -> Ack {
    let current = worker.active.as_ref().unwrap();
    let ack = worker
        .fence
        .dispatch(cmd, |_| {
            Ok(Applied {
                observation: Observation {
                    installed: current.program,
                    audible: None,
                    position: current.position,
                    dirty_plugins: BTreeSet::new(),
                },
                captured: None,
                refusal: Some("unsupported".into()),
            })
        })
        .unwrap();
    let wire = serde_json::to_vec(&ack).unwrap();
    serde_json::from_slice(&wire).unwrap()
}

#[test]
fn refused_plugin_operations_are_ordered_and_preserve_prior_state() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    let open = Action::Editor {
        node: NODE,
        open: true,
    };
    let cmd = desk.issue(3, open.clone(), now).unwrap().clone();
    let denied = refuse(&mut worker, &cmd);
    assert_eq!(
        denied.result.as_ref().unwrap().refusal.as_deref(),
        Some("unsupported")
    );
    assert_eq!(
        worker.fence.dispatch(&cmd, |_| unreachable!()).unwrap(),
        denied
    );
    assert!(desk.receive(denied, now));
    assert!(desk.fault().is_none());
    assert!(!desk.state().unwrap().plugins[&NODE].dirty);

    let captured = worker.send(desk.issue(3, Action::Capture(NODE), now).unwrap());
    assert!(desk.receive(captured, now));
    let opened = worker.send(desk.issue(3, open, now).unwrap());
    assert!(desk.receive(opened, now));
    let close = Action::Editor {
        node: NODE,
        open: false,
    };
    let denied = refuse(&mut worker, desk.issue(3, close.clone(), now).unwrap());
    assert!(desk.receive(denied, now));
    assert_eq!(
        desk.issue(3, Action::Capture(NODE), now),
        Err(Refusal::UnsafeCapture)
    );
    let closed = worker.send(desk.issue(3, close, now).unwrap());
    assert!(desk.receive(closed, now));
    let before = desk.state().unwrap().plugins[&NODE].clone();
    assert!(before.dirty && before.capture.is_some());
    let denied = refuse(
        &mut worker,
        desk.issue(3, Action::Capture(NODE), now).unwrap(),
    );
    assert!(desk.receive(denied, now));
    assert_eq!(desk.state().unwrap().plugins[&NODE], before);
    let played = worker.send(desk.issue(3, Action::SetPlaying(true), now).unwrap());
    assert!(desk.receive(played, now));
}

#[test]
fn lost_editor_reply_is_uncertain_until_a_confirmed_restore() {
    let now = Instant::now();
    let (mut desk, _) = ready(now);
    desk.issue(
        3,
        Action::Editor {
            node: NODE,
            open: true,
        },
        now,
    )
    .unwrap();
    desk.fail(epoch(1), Fault::Timeout);
    assert!(desk.state().unwrap().plugins[&NODE].dirty);
    assert_eq!(desk.restart(epoch(2), false, now), Err(Refusal::Uncaptured));
    desk.restart(epoch(2), true, now).unwrap();
    assert!(desk.state().unwrap().plugins[&NODE].dirty);
    desk.fail(epoch(2), Fault::Timeout);
    assert!(desk.state().unwrap().plugins[&NODE].dirty);
}

#[test]
fn a_refusal_cannot_mask_a_failed_transport_command() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    let denied = refuse(
        &mut worker,
        desk.issue(3, Action::Seek(ScoreTick(1)), now).unwrap(),
    );
    assert_eq!(denied.result, Err(Fault::InvalidReply));
    assert!(desk.receive(denied, now));
    assert_eq!(desk.fault().unwrap().reason, Fault::InvalidReply);
}

#[test]
fn a_natural_stop_releases_both_capture_guards_without_rewriting_the_last_reply() {
    let now = Instant::now();
    let (mut desk, mut worker) = ready(now);
    let cmd = desk
        .issue(3, Action::SetPlaying(true), now)
        .unwrap()
        .clone();
    let played = worker.send(&cmd);
    let mut progress = Progress {
        epoch: epoch(1),
        through: cmd.stamp.sequence,
        serial: 1,
        observation: played.result.as_ref().unwrap().observation.clone(),
    };
    assert!(desk.receive(played.clone(), now));
    worker.active.as_mut().unwrap().position.playing = false;
    progress.observation.position.playing = false;
    assert!(desk.observe(progress.clone(), now));
    let capture = desk.issue(3, Action::Capture(NODE), now).unwrap();
    let mut stale = progress.clone();
    stale.through -= 1;
    worker.fence.observe_progress(&stale);
    assert_eq!(
        worker.fence.dispatch(capture, |_| unreachable!()),
        Err(Refusal::UnsafeCapture)
    );
    worker.fence.observe_progress(&progress);
    assert_eq!(worker.send(&cmd), played);
    let captured = worker.send(capture);
    assert!(desk.receive(captured, now));
}

#[test]
fn abandoning_a_swap_restarts_the_document_that_remained_visible() {
    let now = Instant::now();
    let (mut desk, _) = ready(now);
    desk.issue(4, install(2), now).unwrap();
    desk.fail(epoch(1), Fault::Timeout);
    desk.abandon_swap();
    let mut replacement = Fake::new(epoch(2));
    let restored = replacement.send(desk.restart(epoch(2), false, now).unwrap());
    assert!(desk.receive(restored, now));
    assert!(desk.pending().is_none());
    assert_eq!(desk.state().unwrap().program, 1);
    assert_eq!(desk.revision(), 3);
}
