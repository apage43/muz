//! Drive the real Desk proxy against a disposable silent engine.
#![cfg(all(feature = "desk", target_os = "linux"))]
use anyhow::{Result, ensure};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use muzdesk::engine::{EngineCmd, EngineHandle, SeekMode, SwapMode};
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn wait(engine: &EngineHandle, label: &str, condition: impl Fn() -> bool) -> Result<()> {
    let start = Instant::now();
    while !condition() {
        ensure!(
            start.elapsed() < Duration::from_secs(12),
            "waiting for {label}: {:?} {:?} {:?}",
            engine.fault(),
            engine.take_error(),
            engine.telemetry()
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
fn unsaved_install_seek_and_play_survive_removal_of_the_source() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("piece.mz");
    let score = "piece probe\nmeter 4/4\ntempo 120bpm\nform a:2\npart lead in a : Poly { score { | c4:w | d4:w | } }\ntrack lead_track = lead -> synth.studio() -> master\n";
    std::fs::write(&path, score)?;
    let ws = muz_score::compile_target(&path).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    std::fs::write(&path, score.replace("c4", "f4"))?;
    let edited = muz_score::compile_target(&path).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    std::fs::remove_file(path)?;
    let engine = EngineHandle::start_silent_worker(Path::new(env!("CARGO_BIN_EXE_mz")), ws)?;
    wait(&engine, "first install", || engine.is_ready())?;
    assert!(engine.telemetry().generation > 0);
    let tick = ScoreTick(CANONICAL_PPQ);
    engine.send(EngineCmd::SetSeekMode(SeekMode::Exact));
    engine.send(EngineCmd::SeekTick(tick));
    wait(&engine, "exact seek", || {
        engine.telemetry().current_frame == 24000
    })?;
    engine.send(EngineCmd::Play);
    wait(&engine, "audio", || {
        engine.telemetry().current_frame > 26000
    })?;
    let seq = engine.load_workspace(Box::new(edited), SwapMode::Gapless);
    wait(&engine, "hot swap", || engine.loaded_seq() == seq)?;
    engine.send(EngineCmd::Pause);
    wait(&engine, "pause", || engine.telemetry().playing == 0)?;
    assert_eq!(engine.fault(), None);
    engine.shutdown();
    Ok(())
}

#[path = "F3_live_engine/fixture.rs"]
mod fixture;

#[test]
fn synthetic_editor_capture_crash_hang_and_two_explicit_restarts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let fixture = fixture::Plugin::build(root.path())?;
    let ws = fixture.workspace()?;
    let node = fixture.node(&ws);
    let engine = EngineHandle::start_silent_worker(Path::new(env!("CARGO_BIN_EXE_mz")), ws)?;
    wait(&engine, "plugin install", || engine.is_ready())?;
    engine.request_editor(node, true);
    wait(&engine, "open editor", || {
        engine.open_editors().contains(&node)
    })?;
    assert!(engine.dirty_plugins().contains(&node));
    fixture.mode("close")?;
    wait(&engine, "close editor", || engine.open_editors().is_empty())?;
    engine.request_capture(node);
    wait(&engine, "capture", || {
        engine.captured_plugins().contains(&node)
    })?;
    assert!(engine.dirty_plugins().is_empty());
    assert!(fixture.log()?.contains("save 8"), "{}", fixture.log()?);
    for mode in ["die", "hang"] {
        let generation = engine.telemetry().generation;
        fixture.mode(mode)?;
        engine.send(EngineCmd::Play);
        wait(&engine, mode, || engine.fault().is_some())?;
        assert!(fixture.log()?.contains(mode), "{}", fixture.log()?);
        assert_eq!(engine.telemetry().playing, 0);
        assert!(!engine.needs_repair());
        engine.request_restart(false);
        wait(&engine, "restart", || {
            !engine.recovering() && engine.fault().is_none()
        })?;
        assert!(engine.telemetry().generation > generation);
        assert_eq!(engine.telemetry().playing, 0);
        assert!(fixture.log()?.contains("load 8"), "{}", fixture.log()?);
    }
    // Losing the process after an edit cannot silently reload a changed
    // preset under the old capture. Force an explicit replacement program.
    engine.request_editor(node, true);
    wait(&engine, "uncaptured edit", || {
        engine.dirty_plugins().contains(&node)
    })?;
    engine.request_editor(node, false);
    wait(&engine, "close requested", || {
        engine.open_editors().is_empty()
    })?;
    fixture.mode("die")?;
    engine.send(EngineCmd::Play);
    wait(&engine, "fault after editor change", || {
        engine.fault().is_some()
    })?;
    let generation = engine.telemetry().generation;
    engine.request_restart(false);
    wait(&engine, "discard declined", || !engine.recovering())?;
    assert!(engine.fault().is_some());
    assert_eq!(engine.telemetry().generation, generation);
    std::fs::write(root.path().join("probe.state"), [12])?;
    engine.request_restart(true);
    wait(&engine, "changed dependency refused", || {
        !engine.recovering() && engine.needs_repair()
    })?;
    assert!(engine.fault().unwrap().contains("dependencies changed"));
    let seq = engine.request_replace(Box::new(fixture.workspace()?), true);
    wait(&engine, "explicit replacement", || {
        !engine.recovering() && engine.loaded_seq() == seq
    })?;
    assert!(engine.captured_plugins().is_empty());
    assert!(engine.dirty_plugins().is_empty());
    assert_eq!(engine.telemetry().playing, 0);
    assert!(fixture.log()?.contains("load 12"));
    // Closing Desk with a stopped worker must wake the idle control thread.
    fixture.mode("die")?;
    engine.send(EngineCmd::Play);
    wait(&engine, "terminal fault", || engine.fault().is_some())?;
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        drop(engine);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(3))?;

    Ok(())
}
