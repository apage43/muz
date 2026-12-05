//! Phrase cache identity, worker protocol version and fallback policy.

use super::*;
use muz_proto::VocalNoteSegment;
use std::fs;

const RATE: u32 = 48_000;

fn request() -> VocalSynthRequest {
    VocalSynthRequest {
        request_digest: "track".into(),
        voice_id: "lead".into(),
        sample_rate: RATE,
        total_frames: u64::from(RATE),
        notes: vec![VocalNoteSegment {
            onset_s: 0.2,
            release_s: 0.6,
            pitch_midi: 60.0,
            glide_from_midi: None,
            glide_s: 0.0,
            phones: vec!["L".into(), "AA".into()],
            vibrato_rate_hz: 5.5,
            vibrato_depth_cents: 0.0,
            vibrato_delay_s: 0.2,
            velocity: 0.8,
            lyric: "la".into(),
            slur: false,
            scoop_cents: 0.0,
            fall_cents: 0.0,
        }],
        prompt_wav: None,
        prompt_text: None,
        control_mode: None,
        cfg: None,
        steps: None,
        seed: None,
        phrase_gap_s: None,
    }
}

/// A shell backend in `dir` that counts its runs in `calls-<tag>` and answers
/// with `answer` (a `printf` format receiving the first phrase id). It writes
/// a short tone whose first sample is `level`.
fn backend(dir: &Path, tag: &str, level: i16, answer: &str) -> VocalBackend {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let wav = dir.join(format!("voice-{tag}.wav"));
    let mut writer = hound::WavWriter::create(&wav, spec).unwrap();
    for _ in 0..64 {
        writer.write_sample(level).unwrap();
    }
    writer.finalize().unwrap();
    let script = dir.join(format!("backend-{tag}.sh"));
    fs::write(
        &script,
        format!(
            r#"cd '{dir}'
line=$(cat)
echo run >> calls-{tag}
printf '%s' "$line" > request-{tag}.json
printf '%s' "$line" | grep -o '"output_path":"[^"]*"' | cut -d'"' -f4 |
while read -r out; do cp voice-{tag}.wav "$out"; done
id=$(printf '%s' "$line" | grep -o '"id":"[^"]*"' | head -n1 | cut -d'"' -f4)
printf '{answer}\n' "$id"
"#,
            dir = dir.display(),
        ),
    )
    .unwrap();
    VocalBackend::parse(OsStr::new(&format!("/bin/sh {}", script.display())))
}

const OK: &str = r#"{"ok":true,"protocol":3,"rendered":["%s"]}"#;

fn calls(dir: &Path, tag: &str) -> usize {
    fs::read_to_string(dir.join(format!("calls-{tag}"))).map_or(0, |s| s.lines().count())
}

fn first_sample(output: &VocalRenderOutput) -> f32 {
    output
        .left
        .iter()
        .copied()
        .find(|s| *s != 0.0)
        .unwrap_or(0.0)
}

fn digests(request: &VocalSynthRequest, backend: &VocalBackend) -> Vec<String> {
    plan_vocal_phrases_for(request, &backend.identity(&request.voice_id, None).unwrap())
        .unwrap()
        .into_iter()
        .map(|p| p.request.request_digest)
        .collect()
}

#[test]
fn switching_backend_never_replays_another_backends_phrases() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let a = backend(dir.path(), "a", 16_384, OK);
    let b = backend(dir.path(), "b", 8_192, OK);
    let first = synthesize_vocals_with(&request(), &cache, &a, false).unwrap();
    assert_eq!(first_sample(&first), 0.5);
    let second = synthesize_vocals_with(&request(), &cache, &b, false).unwrap();
    assert_eq!(calls(dir.path(), "b"), 1, "backend b must run");
    assert!(!second.cache_hit);
    assert_eq!(first_sample(&second), 0.25);
    assert_ne!(digests(&request(), &a), digests(&request(), &b));

    // The built-in voice plays neither.
    let builtin =
        synthesize_vocals_with(&request(), &cache, &VocalBackend::Builtin, false).unwrap();
    assert_eq!(builtin.source, VocalSource::BuiltinFormant);
    assert_eq!(builtin.left, vocal_formant::render(&request()));
    // Nor does the live preview when the built-in voice is selected.
    let preview = synthesize_vocals_cached_or_preview_as(&request(), &cache, None).unwrap();
    assert_eq!(preview.source, VocalSource::BuiltinFormant);
    // Backend a's phrases are still there for backend a.
    let again = synthesize_vocals_with(&request(), &cache, &a, false).unwrap();
    assert!(again.cache_hit);
    assert_eq!(calls(dir.path(), "a"), 1);
}

#[test]
fn prompt_is_keyed_by_content_not_path() {
    let dir = tempfile::tempdir().unwrap();
    let one = dir.path().join("one.wav");
    let two = dir.path().join("moved.wav");
    fs::write(&one, b"same recording").unwrap();
    fs::write(&two, b"same recording").unwrap();
    let keyed = |path: &Path| {
        let mut r = request();
        r.prompt_wav = Some(path.to_string_lossy().into_owned());
        digests(&r, &VocalBackend::Builtin)
    };
    let original = keyed(&one);
    assert_eq!(keyed(&two), original, "a moved prompt keeps its phrases");
    // Rewriting the same bytes (a new modification time) changes nothing.
    fs::write(&one, b"same recording").unwrap();
    assert_eq!(keyed(&one), original);
    // Same size, different content.
    fs::write(&one, b"SAME RECORDING").unwrap();
    assert_ne!(keyed(&one), original);
}

#[test]
fn worker_private_profile_options_and_fingerprint_paths_are_keyed() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("piece");
    fs::create_dir_all(&piece).unwrap();
    let worker = dir.path().join("worker.py");
    fs::write(&worker, "# v1").unwrap();
    let config = |takes: u32, prompt: &str, fingerprint: &str| {
        fs::write(
            piece.join("vocals.json"),
            format!(
                r#"{{
                    "default_backend": "choir",
                    "backends": {{ "choir": {{
                        "command": ["/bin/sh", "{worker}"],
                        "fingerprint_paths": ["{fingerprint}"]
                    }} }},
                    "voices": {{ "lead": {{ "prompt_wav": "{prompt}", "takes": {takes} }} }}
                }}"#,
                worker = worker.display(),
            ),
        )
        .unwrap();
    };
    let no_env = |name: &str| (name == "HOME").then(|| dir.path().as_os_str().to_os_string());
    let identity = || {
        let resolution = VocalBackend::try_resolve_for_piece_with(Some(&piece), no_env)?;
        resolution
            .backend
            .identity_with("lead", Some(&piece), no_env)
    };
    let worker_path = worker.to_string_lossy().into_owned();
    config(1, "a.wav", &worker_path);
    let base = identity().unwrap();
    assert_eq!(base.name, "choir");
    assert_eq!(identity().unwrap(), base);

    config(2, "a.wav", &worker_path);
    assert_ne!(
        identity().unwrap(),
        base,
        "a worker-private option is keyed"
    );

    // The prompt path reaches the key through the request, by content.
    config(1, "b.wav", &worker_path);
    assert_eq!(identity().unwrap(), base);

    // Editing a fingerprinted worker script.
    config(1, "a.wav", &worker_path);
    fs::write(&worker, "# v2").unwrap();
    assert_ne!(identity().unwrap(), base, "a worker script edit is keyed");

    // A fingerprint path that does not exist is an error, not a silent no-op.
    config(1, "a.wav", "./missing.py");
    assert!(matches!(identity(), Err(VocalError::Fingerprint { .. })));
}

#[test]
fn configured_backend_name_is_sent_to_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let VocalBackend::Command { program, args, .. } = backend(dir.path(), "n", 16_384, OK) else {
        unreachable!()
    };
    let mut command = vec![program.to_string_lossy().into_owned()];
    command.extend(args.iter().map(|a| a.to_string_lossy().into_owned()));
    let piece = dir.path().join("piece");
    fs::create_dir_all(&piece).unwrap();
    fs::write(
        piece.join("vocals.json"),
        serde_json::json!({ "backends": { "my-singer": { "command": command } } }).to_string(),
    )
    .unwrap();
    let resolution =
        VocalBackend::try_resolve_for_piece_with(Some(&piece), |_| None::<OsString>).unwrap();
    synthesize_vocals_with_piece(&request(), &cache, &resolution.backend, Some(&piece), false)
        .unwrap();
    let sent: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.path().join("request-n.json")).unwrap()).unwrap();
    assert_eq!(sent["backend"], "my-singer");
    assert_eq!(sent["protocol"], WORKER_PROTOCOL_VERSION);
}

#[test]
fn a_worker_speaking_another_protocol_is_a_typed_error() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let unversioned = backend(dir.path(), "u", 16_384, r#"{"ok":true,"rendered":["%s"]}"#);
    assert!(matches!(
        synthesize_vocals_with(&request(), &cache, &unversioned, false),
        Err(VocalError::ProtocolMismatch {
            expected: WORKER_PROTOCOL_VERSION,
            found: None,
            ..
        })
    ));
    let old = backend(
        dir.path(),
        "o",
        16_384,
        r#"{"ok":true,"protocol":2,"rendered":["%s"]}"#,
    );
    assert!(matches!(
        synthesize_vocals_with(&request(), &cache, &old, false),
        Err(VocalError::ProtocolMismatch { found: Some(2), .. })
    ));
    assert_eq!(
        cache.total_bytes().unwrap(),
        0,
        "nothing it wrote is cached"
    );
}

#[test]
fn backend_failure_falls_back_only_when_the_caller_allows_it() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let script = dir.path().join("crash.sh");
    fs::write(&script, "echo boom >&2\nkill -SEGV $$\n").unwrap();
    let crashing = VocalBackend::parse(OsStr::new(&format!("/bin/sh {}", script.display())));
    let resolution = || VocalBackendResolution {
        backend: crashing.clone(),
        origin: VocalBackendOrigin::EnvCommand,
    };
    let strict = synthesize_vocals_resolved_with_policy(
        &request(),
        &cache,
        resolution(),
        None,
        false,
        VocalFallbackPolicy::default(),
    );
    assert!(matches!(strict, Err(VocalError::NoResponse { .. })));

    let lenient = synthesize_vocals_resolved_with_policy(
        &request(),
        &cache,
        resolution(),
        None,
        false,
        VocalFallbackPolicy::AllowBuiltin,
    )
    .unwrap();
    assert_eq!(lenient.output.source, VocalSource::BuiltinFormant);
    assert!(matches!(
        lenient.backend_failure,
        Some(VocalError::NoResponse { .. })
    ));

    // An invalid request is never replaced by the built-in voice.
    let mut invalid = request();
    invalid.sample_rate = 0;
    assert!(matches!(
        synthesize_vocals_resolved_with_policy(
            &invalid,
            &cache,
            resolution(),
            None,
            false,
            VocalFallbackPolicy::AllowBuiltin,
        ),
        Err(VocalError::InvalidRequest)
    ));

    let env = |value: &'static str| {
        move |name: &str| (name == VOCAL_ALLOW_FALLBACK_ENV).then(|| OsString::from(value))
    };
    assert_eq!(
        VocalFallbackPolicy::from_env_with(env("1")),
        VocalFallbackPolicy::AllowBuiltin
    );
    assert_eq!(
        VocalFallbackPolicy::from_env_with(env("0")),
        VocalFallbackPolicy::Error
    );
    assert_eq!(
        VocalFallbackPolicy::from_env_with(|_| None),
        VocalFallbackPolicy::Error
    );
}

#[test]
fn a_fingerprinted_directory_is_keyed_by_every_file_below_it() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("piece");
    let model = piece.join("model");
    fs::create_dir_all(model.join("weights")).unwrap();
    fs::write(model.join("config.yaml"), "layers: 4").unwrap();
    fs::write(model.join("weights/a.bin"), [1_u8; 32]).unwrap();
    // A relative fingerprint path is read from the configuration's directory.
    fs::write(
        piece.join("vocals.json"),
        r#"{ "backends": { "singer": {
                "command": ["/bin/sh", "worker.sh"],
                "fingerprint_paths": ["./model"]
            } } }"#,
    )
    .unwrap();
    let no_env = |_: &str| None::<OsString>;
    let identity = || {
        VocalBackend::try_resolve_for_piece_with(Some(&piece), no_env)
            .unwrap()
            .backend
            .identity_with("lead", Some(&piece), no_env)
            .unwrap()
    };
    let base = identity();
    assert_eq!(identity(), base);

    fs::write(model.join("weights/a.bin"), [2_u8; 32]).unwrap();
    let edited = identity();
    assert_ne!(edited, base, "a nested file edit is keyed");

    fs::write(model.join("weights/b.bin"), [0_u8; 4]).unwrap();
    let added = identity();
    assert_ne!(added, edited, "a new file is keyed");

    fs::rename(model.join("weights/b.bin"), model.join("weights/c.bin")).unwrap();
    assert_ne!(identity(), added, "a renamed file is keyed");
}

#[test]
fn configuration_errors_are_never_replaced_by_the_builtin_voice() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("piece");
    fs::create_dir_all(&piece).unwrap();
    let cache = dir.path().join("cache");
    for command in [r#"[]"#, r#""   ""#, r#"["", " "]"#] {
        fs::write(
            piece.join("vocals.json"),
            format!(r#"{{ "backends": {{ "singer": {{ "command": {command} }} }} }}"#),
        )
        .unwrap();
        let resolved = VocalBackend::try_resolve_for_piece_with(Some(&piece), |_| None);
        assert!(
            matches!(
                &resolved,
                Err(VocalError::Config {
                    problem: VocalConfigProblem::EmptyCommand { name },
                    ..
                }) if name == "singer"
            ),
            "{command}: {resolved:?}"
        );
        let error = resolved.unwrap_err();
        assert!(!error.is_backend_failure());
        // The render entry point refuses it even when fallback is allowed.
        if std::env::var_os(VOCAL_BACKEND_ENV).is_none()
            && std::env::var_os(VOCAL_CONFIG_ENV).is_none()
        {
            assert!(matches!(
                synthesize_vocals_for_piece(
                    &request(),
                    Some(&piece),
                    Some(&cache),
                    false,
                    VocalFallbackPolicy::AllowBuiltin,
                ),
                Err(VocalError::Config { .. })
            ));
        }
    }
}

#[test]
fn a_refusal_in_another_protocol_keeps_the_workers_message() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let old = backend(
        dir.path(),
        "r",
        16_384,
        r#"{"ok":false,"error":"model missing"}"#,
    );
    let resolution = VocalBackendResolution {
        backend: old,
        origin: VocalBackendOrigin::EnvCommand,
    };
    let error = synthesize_vocals_resolved_with_policy(
        &request(),
        &cache,
        resolution.clone(),
        None,
        false,
        VocalFallbackPolicy::Error,
    )
    .unwrap_err();
    assert!(
        matches!(
            &error,
            VocalError::ProtocolMismatch {
                found: None,
                backend_error: Some(message),
                ..
            } if message == "model missing"
        ),
        "{error:?}"
    );
    assert!(error.is_backend_failure());
    // Only an explicit allowance turns it into the built-in voice, and the
    // outcome still names the failure.
    let outcome = synthesize_vocals_resolved_with_policy(
        &request(),
        &cache,
        resolution,
        None,
        false,
        VocalFallbackPolicy::AllowBuiltin,
    )
    .unwrap();
    assert_eq!(outcome.output.source, VocalSource::BuiltinFormant);
    assert!(matches!(
        outcome.backend_failure,
        Some(VocalError::ProtocolMismatch { .. })
    ));
}
