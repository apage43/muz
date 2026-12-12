//! The actual disconnected and unsaved render paths. The marker bundle on
//! disk contains no native code. Only the child can resolve it to a processor.
use super::*;
use muz_plugins::{PluginError, serve_plugin_host_stdio};
use muz_render::{
    Checkpoints, Selection, StemCaching,
    testing::{FakePlugin, fake_plugin_loader, limit_next_host},
};
use muz_score::{CompileSession, CompiledWorkspace};
use muzdesk::engine::{
    measure_piece_cpu_offline, render_piece_bounce_offline, render_track_stem_offline,
    render_workspace_span_clip,
};

const RATE: u32 = 48_000;
const DELAY: u32 = 17;

pub(super) fn plugin_host() {
    let result = serve_plugin_host_stdio(|host, device| {
        let id = device
            .plugin_bundle_id
            .as_deref()
            .ok_or(PluginError::MissingPluginReference)?;
        let root = Path::new(id).parent().unwrap();
        let state = device
            .extra
            .as_ref()
            .unwrap()
            .plugin_state_path
            .as_ref()
            .unwrap();
        assert_eq!(Path::new(state), root.join("preset.state"));
        assert_eq!(fs::read(state).unwrap(), b"synthetic preset");
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join("hosts.log"))
            .unwrap();
        writeln!(log, "{}", std::process::id()).unwrap();
        let plugin = FakePlugin::register(id, DELAY);
        match fs::read_to_string(id).unwrap().as_str() {
            "crash" => plugin.after_settle(|| std::process::exit(86)),
            "hang" => plugin.after_settle(|| std::thread::sleep(Duration::from_secs(20))),
            "delay" => {}
            _ => unreachable!(),
        }
        Ok(host.attach(fake_plugin_loader(device).unwrap())?)
    });
    if let Err(e) = result {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn fixture(mode: &str) -> Result<(Project, CompiledWorkspace, CompiledWorkspace)> {
    let project = Project::new()?;
    fs::write(project.root.join("processor.clap"), mode)?;
    fs::write(project.root.join("preset.state"), b"synthetic preset")?;
    let src = r#"piece isolated
meter 4/4
tempo 240bpm
form main:1
tail 0s
part keys : Mono { score { | c4:w | } }
track keyboard = keys -> synth.studio() -> [plugin("processor.clap", { state: "preset.state" })] -> master @ -12dB
check master: true_peak(< 0dBTP)
"#;
    fs::write(&project.piece, src)?;
    let mut compiler = CompileSession::new();
    let saved = compiler
        .compile_target(&project.piece)
        .map_err(|d| anyhow::anyhow!("{d:?}"))?;
    let mut draft = saved.clone();
    draft.set_source(project.piece.clone(), src.replace("c4:w", "a4:w"));
    let draft = compiler
        .compile_snapshot(&draft.source)
        .map_err(|d| anyhow::anyhow!("{d:?}"))?;
    ensure!(muzdesk::daemon_link::is_saved_piece(&saved));
    ensure!(!muzdesk::daemon_link::is_saved_piece(&draft));
    Ok((project, saved, draft))
}

fn child_count(project: &Project) -> Result<usize> {
    let log = fs::read_to_string(project.root.join("hosts.log"))?;
    for pid in log.lines() {
        ensure!(pid.parse::<u32>()? != std::process::id());
    }
    Ok(log.lines().count())
}

pub(super) fn detached_and_unsaved() -> Result<()> {
    let (p, saved, draft) = fixture("delay")?;
    let cancel = AtomicBool::new(false);
    let progress = AtomicU8::new(0);
    let id = p.root.join("processor.clap");
    let fake = FakePlugin::register(id.to_str().unwrap(), DELAY);
    let mut prior = None;
    for ws in [&saved, &draft] {
        let mut direct = PreparedRender::prepare(
            ws,
            muz_render::ensure_renderable_topology(ws),
            &PrepareOptions {
                plugin_loader: Some(fake_plugin_loader),
                ..Default::default()
            },
        )?;
        let mut request = RenderRequest::full()
            .checkpoints(Checkpoints::Off)
            .stem_cache(StemCaching::Off)
            .stems(Selection::All);
        request.receipt = true;
        let reference = direct.render(&request)?;
        let clip = render_piece_bounce_offline("clip", ws, RATE, &cancel, &progress)?;
        ensure!(clip.frames.len() == reference.master.0.len());
        ensure!(
            clip.frames
                .iter()
                .enumerate()
                .all(
                    |(i, pair)| pair[0].to_bits() == reference.master.0[i].to_bits()
                        && pair[1].to_bits() == reference.master.1[i].to_bits()
                )
        );
        ensure!(clip.frames.iter().any(|p| p[0] != 0.));
        if let Some(previous) = prior.replace(clip.frames.clone()) {
            ensure!(previous != clip.frames);
        }
        let span = ws.topology.spine.sections[0].span;
        ensure!(render_workspace_span_clip("span", ws, span, RATE)?.frames == clip.frames);
        let stem = render_track_stem_offline(ws, "keyboard", RATE, &cancel, &progress)?;
        ensure!(*stem == reference.stems["keyboard"]);
    }
    ensure!(
        fake.activations() == 2,
        "only the reference used this process"
    );
    ensure!(child_count(&p)? == 6);
    let mut desk = DeskState::from_compiled_workspace(
        draft.clone(),
        Some(p.root.clone()),
        Some(p.piece.clone()),
        true,
        String::new(),
    );
    desk.start_bounce(muzdesk::BounceScope::WholePiece);
    wait_for_job(&mut desk)?;
    ensure!(desk.error_banner.is_none(), "{:?}", desk.error_banner);
    let muzdesk::BounceStatus::Ready(path) = &desk.bounce_history[0].status else {
        bail!("{:?}", desk.bounce_history[0].status)
    };
    #[derive(serde::Deserialize)]
    struct Manifest {
        receipt: muz_proto::RecordingReceipt,
    }
    // History exposes the playable WAV. The receipt lives beside it in
    // the key's manifest, shared by all PCM generations of that bounce.
    let (key, hash) = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.split_once('-'))
        .context("bounce file name")?;
    let manifest: Manifest = toml::from_str(&fs::read_to_string(
        path.with_file_name(format!("{key}.toml")),
    )?)?;
    ensure!(manifest.receipt.pcm_sha256 == hash);
    ensure!(
        manifest.receipt.identity
            == muz_render::recording_identity(&draft.source, &draft.topology.spine)
    );
    ensure!(child_count(&p)? == 7);
    desk.run_gates();
    wait_for_job(&mut desk)?;
    ensure!(desk.gates_report.is_some(), "{:?}", desk.error_banner);
    ensure!(child_count(&p)? == 8);
    let mut detached = DeskState::load_project_dir(&p.piece, true);
    detached
        .start_freeze_track("keyboard".into())
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    wait_for_job(&mut detached)?;
    ensure!(
        detached.freeze_states.get("keyboard") == Some(&muzdesk::FreezeStatus::Frozen),
        "{:?}",
        detached.error_banner
    );
    ensure!(child_count(&p)? == 9);
    Ok(())
}

pub(super) fn failed_host() -> Result<()> {
    let (p, saved, draft) = fixture("crash")?;
    let error =
        render_workspace_span_clip("span", &draft, draft.topology.spine.sections[0].span, RATE)
            .unwrap_err();
    ensure!(
        error.to_string().contains("exited unexpectedly"),
        "{error:#}"
    );
    let error = measure_piece_cpu_offline(&saved, RATE).unwrap_err();
    ensure!(
        error.to_string().contains("exited unexpectedly"),
        "{error:#}"
    );
    fs::write(p.root.join("processor.clap"), "hang")?;
    limit_next_host(Duration::from_millis(500));
    let error = measure_piece_cpu_offline(&draft, RATE).unwrap_err();
    ensure!(error.to_string().contains("timed out"), "{error:#}");
    fs::write(p.root.join("processor.clap"), "delay")?;
    ensure!(!measure_piece_cpu_offline(&draft, RATE)?.is_empty());
    ensure!(child_count(&p)? == 4);
    ensure!(muzdesk::daemon_link::is_saved_piece(&saved));
    Ok(())
}
