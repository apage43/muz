use super::*;
use anyhow::Result;
use muz_proto::*;
use muz_types::{FencedCommand, ParamIdx};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

fn param(node: &str) -> ChangeMutation {
    ChangeMutation::Param(ParamOverrideOp {
        node_path: node.into(),
        param: ParamIdx(0),
        param_id: node.into(),
        from_value: 0.25,
        to_value: 0.5,
    })
}
fn change(root: &Path, mutations: Vec<ChangeMutation>) -> Result<ChangeRecord> {
    Ok(ChangeRecord {
        ulid: generate_ulid(),
        base_revision: 0,
        base_tree_digest: compute_mz_tree_digest(root)?,
        summary: String::new(),
        mutations,
        target_file: None,
        acknowledged_shared_buses: Vec::new(),
    })
}

#[test]
fn digest_tracks_sorted_relative_names_and_contents() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    for (dir, order) in [(a.path(), ["b.mz", "a.mz"]), (b.path(), ["a.mz", "b.mz"])] {
        for name in order {
            fs::write(dir.join(name), name)?;
        }
    }
    fs::write(a.path().join("ignored.wav"), [])?;
    let before = compute_mz_tree_digest(a.path())?;
    assert_eq!(before.len(), 64);
    assert_eq!(before, compute_mz_tree_digest(b.path())?);
    fs::rename(a.path().join("b.mz"), a.path().join("c.mz"))?;
    assert_ne!(before, compute_mz_tree_digest(a.path())?);
    Ok(())
}
#[test]
fn ulids_are_monotonic_and_unique_across_threads() {
    let ids: Vec<_> = (0..4)
        .map(|_| thread::spawn(|| (0..1000).map(|_| generate_ulid()).collect::<Vec<_>>()))
        .collect();
    let mut all = std::collections::BTreeSet::new();
    for handle in ids {
        let batch = handle.join().unwrap();
        assert!(batch.windows(2).all(|w| w[0] < w[1]));
        for id in batch {
            assert_eq!(id.len(), 26);
            assert!(all.insert(id));
        }
    }
}
#[test]
fn immutable_records_survive_reopen() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let store = CollaborationStore::open(root)?;
    let note = NoteRecord {
        ulid: generate_ulid(),
        base_revision: 0,
        section: None,
        span: None,
        part_id: None,
        body: "test".into(),
        attached_changes: vec![],
    };
    let request = RequestRecord {
        ulid: generate_ulid(),
        base_revision: 0,
        prompt: "test".into(),
        candidates: vec![],
    };
    let answer = AnswerRecord {
        ulid: generate_ulid(),
        request_ulid: request.ulid.clone(),
        chosen_candidate_id: None,
        comment: None,
    };
    store.write_note(&note)?;
    store.write_request(&request)?;
    store.write_answer(&answer)?;
    assert!(
        store
            .write_note(&NoteRecord {
                body: "changed".into(),
                ..note.clone()
            })
            .is_err()
    );
    let staged = change(root, vec![])?;
    store.stage_change(&staged)?;
    for (kind, id) in [
        ("notes", &note.ulid),
        ("requests", &request.ulid),
        ("answers", &answer.ulid),
        ("changes", &staged.ulid),
    ] {
        assert!(
            root.join(".muzdesk")
                .join(kind)
                .join(format!("{id}.toml"))
                .is_file()
        );
    }
    let store = CollaborationStore::open(root)?;
    assert_eq!(store.list_notes()?, [note]);
    assert_eq!(store.list_requests()?, [request]);
    assert_eq!(store.list_answers()?, [answer]);
    assert_eq!(store.list_changes()?, [staged]);
    assert!(store.load_change("../state").is_err());
    Ok(())
}
#[test]
fn multi_file_apply_checks_digest_and_commits_once() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let a = root.join("a.mz");
    let b = root.join("b.mz");
    fs::write(&a, "let a = 25%\n")?;
    fs::write(&b, "let b = 25%\n")?;
    let store = CollaborationStore::open(root)?;
    let staged = change(root, vec![param("a"), param("b")])?;
    store.stage_change(&staged)?;
    fs::write(&b, "let b = 76%\n")?;
    assert_eq!(
        store
            .apply_staged_change(&staged.ulid, 1, None)
            .unwrap_err()
            .downcast_ref::<FenceError>(),
        Some(&FenceError::DirtySourceTreeMismatch)
    );
    assert_eq!(fs::read_to_string(&a)?, "let a = 25%\n");
    fs::write(&b, "let b = 25%\n")?;
    let start = Instant::now();
    assert_eq!(store.apply_staged_change(&staged.ulid, 1, None)?, 1);
    let elapsed = start.elapsed();
    eprintln!("apply {elapsed:?}");
    assert!(elapsed < Duration::from_millis(50));
    assert_eq!(fs::read_to_string(a)?, "let a = 50%\n");
    assert_eq!(fs::read_to_string(b)?, "let b = 50%\n");
    assert_eq!(
        CollaborationStore::open(root)?.apply_staged_change(&staged.ulid, 1, None)?,
        1
    );
    Ok(())
}
#[test]
fn rebase_preserves_history_and_reports_ambiguous_and_missing_anchors() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("a.mz"),
        "let gain = 25%\nlet removed = 25%\nlet shared = 25%\n",
    )?;
    let store = CollaborationStore::open(root)?;
    let good = change(root, vec![param("gain")])?;
    let missing = change(root, vec![param("removed")])?;
    let ambiguous = change(root, vec![param("shared")])?;
    for record in [&good, &missing, &ambiguous] {
        store.stage_change(record)?;
    }
    let historical = root
        .join(".muzdesk/changes")
        .join(format!("{}.toml", good.ulid));
    let old = fs::read(&historical)?;
    fs::write(root.join("a.mz"), "// removed\nlet shared = 25%\n")?;
    fs::write(root.join("moved.mz"), "let gain = 25%\nlet shared = 25%\n")?;
    let digest = compute_mz_tree_digest(root)?;
    let (ids, conflicts) = store.rebase_changes(&digest)?;
    assert_eq!(ids.len(), 1);
    assert_eq!(conflicts, [missing.ulid, ambiguous.ulid]);
    assert_eq!(store.load_change(&ids[0])?.base_tree_digest, digest);
    // The superseded record keeps its bytes, moved out of the staged directory.
    assert!(!historical.exists());
    let superseded = root
        .join(".muzdesk/changes/superseded")
        .join(format!("{}.toml", good.ulid));
    assert_eq!(fs::read(superseded)?, old);
    assert!(store.apply_staged_change(&good.ulid, 1, None).is_err());
    assert!(store.rebase_changes(&digest)?.0.is_empty());
    store.apply_staged_change(&ids[0], 1, None)?;
    Ok(())
}

#[test]
fn projected_score_mutation_uses_spine_and_part_anchor() -> Result<()> {
    use muz_types::{BoundaryPolicy, OccurrencePath, ScoreTick, TickSpan};
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("spine.mz"),
        "piece test\nmeter 4/4\ntempo 120bpm\nform section_a:2\n",
    )?;
    let part = root.join("part.mz");
    fs::write(
        &part,
        "part voice in section_a : Poly { score { | c4:w | } }\n",
    )?;
    let staged = change(
        root,
        vec![ChangeMutation::Score(ScoreOverrideOp {
            part_id: "voice".into(),
            occurrence: OccurrencePath(vec!["section_a#1".into()]),
            span: TickSpan {
                start: ScoreTick(0),
                end: ScoreTick(3840000),
            },
            space: SketchCoordinateSpace::Chromatic,
            mode: ScoreOverrideMode::QuantizedScore,
            boundary_policy: BoundaryPolicy::ForbidCrossingSustains,
            notes: vec![],
            asset_rel_path: None,
        })],
    )?;
    let store = CollaborationStore::open(root)?;
    store.stage_change(&staged)?;
    fs::rename(&part, root.join("renamed.mz"))?;
    let (ids, conflicts) = store.rebase_changes(&compute_mz_tree_digest(root)?)?;
    assert!(conflicts.is_empty());
    store.apply_staged_change(&ids[0], 0, None)?;
    assert!(fs::read_to_string(root.join("renamed.mz"))?.contains("override section_a#1 / voice"));
    Ok(())
}

#[test]
fn shared_mapping_roundtrip_and_consistency() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("telemetry.shm");
    let mut writer = TelemetryShmWriter::create(&path)?;
    let reader = TelemetryShmReader::open(&path)?;
    assert!(TelemetryShmWriter::create(&path).is_err());
    let handle = thread::spawn(move || {
        let mut frame = ShmTelemetrySnapshot::default();
        for n in 1..=10000 {
            frame.current_frame = n;
            frame.current_tick = -(n as i64);
            frame.strip_peak_l[63] = n as f32;
            frame.master_peak_r = n as f32;
            writer.publish(&frame);
        }
    });
    loop {
        if let Some(f) = reader.try_read() {
            assert_eq!(f.magic, SHM_TELEMETRY_MAGIC);
            assert_eq!(f.sequence % 2, 0);
            assert_eq!(f.current_tick, -(f.current_frame as i64));
            assert_eq!(f.strip_peak_l[63], f.current_frame as f32);
            assert_eq!(f.master_peak_r, f.strip_peak_l[63]);
            if f.current_frame == 10000 {
                break;
            }
        }
    }
    handle.join().unwrap();
    Ok(())
}
fn pool(script: &str, timeout: Duration) -> SupervisedWorkerPool {
    SupervisedWorkerPool::new("/bin/sh", vec!["-c".into(), script.into()], timeout)
}
fn is_error(response: DaemonResponse, expected: &str) {
    assert!(
        matches!(&response,DaemonResponse::Error{code,..} if code==expected),
        "{response:?}"
    );
}
#[test]
fn concurrent_clients_enforce_leases_revisions_and_retries() -> Result<()> {
    use DaemonRequest::*;
    let dir = tempdir()?;
    let root = dir.path();
    let socket = root.join("daemon.sock");
    let server = DaemonServer::bind(root, &socket, pool("exit 1", Duration::from_secs(1)))?;
    let mut a = DaemonClient::connect(&socket)?;
    let t1 = server.serve_connection()?;
    let mut b = DaemonClient::connect(&socket)?;
    let t2 = server.serve_connection()?;
    let DaemonResponse::LeaseGranted {
        lease_epoch: first, ..
    } = a.request(&AcquireTransportLease { client_id: 1 })?
    else {
        panic!()
    };
    let DaemonResponse::LeaseGranted {
        lease_epoch: edit, ..
    } = b.request(&AcquireEditLease { client_id: 2 })?
    else {
        panic!()
    };
    let staged = change(root, vec![])?;
    let mut fence = FencedCommand {
        client_id: 1,
        lease_epoch: first,
        expected_revision: 0,
        op_id: 42,
    };
    let apply = |fence| ApplyChange {
        fence,
        change_ulid: staged.ulid.clone(),
    };
    is_error(a.request(&apply(fence))?, "fence.stale_lease_epoch");
    fence.lease_epoch = edit;
    is_error(a.request(&apply(fence))?, "fence.active_agent_lease");
    assert!(matches!(
        b.request(&ReleaseEditLease {
            client_id: 2,
            lease_epoch: edit
        })?,
        DaemonResponse::LeaseReleased { .. }
    ));
    let DaemonResponse::Pong { lease_epoch, .. } = a.request(&Ping)? else {
        panic!()
    };
    fence.lease_epoch = lease_epoch;
    assert_eq!(
        a.request(&StageChange {
            fence,
            change: staged.clone()
        })?,
        DaemonResponse::FenceOutcome(FenceVerdict::Accepted)
    );
    fence.op_id += 1;
    assert_eq!(
        a.request(&apply(fence))?,
        DaemonResponse::FenceOutcome(FenceVerdict::Accepted)
    );
    assert_eq!(
        a.request(&apply(fence))?,
        DaemonResponse::FenceOutcome(FenceVerdict::IdempotentDuplicateIgnored)
    );
    fence.op_id += 1;
    is_error(a.request(&apply(fence))?, "fence.stale_revision");
    assert!(matches!(
        b.request(&Ping)?,
        DaemonResponse::Pong { revision: 1, .. }
    ));
    drop((a, b));
    t1.join().unwrap();
    t2.join().unwrap();
    Ok(())
}
#[test]
fn worker_crash_isolated_from_daemon_and_next_job() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let socket = root.join("daemon.sock");
    let script = r#"read -r request
case "$request" in *fail*) exit 101;; esac
echo '{"PluginScanCompleted":{"discovered_count":0}}'"#;
    let server = DaemonServer::bind(root, &socket, pool(script, Duration::from_secs(1)))?;
    let mut client = DaemonClient::connect(&socket)?;
    let thread = server.serve_connection()?;
    is_error(
        client.request(&DaemonRequest::ScanPlugins {
            search_dirs: vec!["fail".into()],
        })?,
        "worker.crashed",
    );
    assert_eq!(
        client.request(&DaemonRequest::ScanPlugins {
            search_dirs: vec![]
        })?,
        DaemonResponse::PluginScanCompleted {
            discovered_count: 0
        }
    );
    assert_eq!(server.worker_crash_count(), 1);
    drop(client);
    thread.join().unwrap();
    Ok(())
}
#[test]
fn timeout_signal_and_invalid_frame_are_reaped() -> Result<()> {
    let dir = tempdir()?;
    for script in [
        "exec sleep 60",
        "ulimit -c 0; kill -ABRT $$",
        "echo invalid",
    ] {
        let pool = pool(script, Duration::from_millis(100));
        is_error(
            pool.execute(
                dir.path(),
                &DaemonRequest::ScanPlugins {
                    search_dirs: vec![],
                },
            ),
            "worker.crashed",
        );
        assert_eq!(pool.worker_crash_count(), 1);
    }
    Ok(())
}

#[test]
fn store_recovers_interrupted_publication_before_next_reader() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let store = CollaborationStore::open(root)?;
    let staged = change(root, vec![])?;
    store.stage_change(&staged)?;
    let state = format!(
        "revision = 1\napplied = [\"{}\"]\n[superseded]\n",
        staged.ulid
    );
    fs::write(root.join("a.mz"), "let a = 50%\n")?;
    fs::write(root.join("b.mz"), "let b = 25%\n")?;
    let journal = root.join(".muzdesk/pending.json");
    fs::write(
        &journal,
        serde_json::to_vec(&serde_json::json!([
            {"path":"a.mz", "contents":"let a = 50%\n"},
            {"path":"b.mz", "contents":"let b = 50%\n"},
            {"path":".muzdesk/state.toml", "contents":state}
        ]))?,
    )?;
    assert_eq!(CollaborationStore::open(root)?.revision()?, 1);
    assert!(!journal.exists());
    assert_eq!(fs::read_to_string(root.join("b.mz"))?, "let b = 50%\n");
    assert_eq!(store.load_change(&staged.ulid)?, staged);
    Ok(())
}

#[test]
fn unresolved_second_mutation_preserves_entire_tree() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(
        root.join("piece.mz"),
        "let a = 25%\ntrack tr = part_a -> synth.studio() -> [amp.crunch(gain = 42%), amp.crunch(gain = 45%)] -> master @ -3dB\n",
    )?;
    let store = CollaborationStore::open(root)?;
    let staged = change(
        root,
        vec![
            param("a"),
            ChangeMutation::Param(ParamOverrideOp {
                node_path: "tr.amp".into(),
                param: ParamIdx(0),
                param_id: "gain".into(),
                from_value: 0.42,
                to_value: 0.5,
            }),
        ],
    )?;
    store.stage_change(&staged)?;
    assert!(store.apply_staged_change(&staged.ulid, 1, None).is_err());
    assert_eq!(store.revision()?, 0);
    assert_eq!(compute_mz_tree_digest(root)?, staged.base_tree_digest);
    Ok(())
}
