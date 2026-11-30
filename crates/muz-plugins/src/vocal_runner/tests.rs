use super::*;
use muz_proto::VocalNoteSegment;
use std::fs;

const RATE: u32 = 48_000;

fn note(onset_s: f64, release_s: f64, pitch_midi: f64, phones: &[&str]) -> VocalNoteSegment {
    VocalNoteSegment {
        onset_s,
        release_s,
        pitch_midi,
        glide_from_midi: None,
        glide_s: 0.0,
        phones: phones.iter().map(|p| p.to_string()).collect(),
        vibrato_rate_hz: 5.5,
        vibrato_depth_cents: 0.0,
        vibrato_delay_s: 0.2,
        velocity: 1.0,
        lyric: String::new(),
        slur: false,
        scoop_cents: 0.0,
        fall_cents: 0.0,
    }
}

fn request(digest: &str, notes: Vec<VocalNoteSegment>) -> VocalSynthRequest {
    VocalSynthRequest {
        request_digest: digest.into(),
        voice_id: "tenor".into(),
        sample_rate: RATE,
        total_frames: u64::from(RATE),
        notes,
        prompt_wav: None,
        prompt_text: None,
        control_mode: None,
        cfg: None,
        steps: None,
        seed: None,
        phrase_gap_s: None,
    }
}

fn phrase() -> VocalSynthRequest {
    request("phrase", vec![note(0.2, 0.8, 57.0, &["S", "AA", "N"])])
}

fn span(signal: &[f32], from: f64, to: f64) -> &[f32] {
    &signal[(from * f64::from(RATE)) as usize..(to * f64::from(RATE)) as usize]
}

fn rms(signal: &[f32]) -> f32 {
    (signal.iter().map(|s| s * s).sum::<f32>() / signal.len() as f32).sqrt()
}

fn zero_crossings(signal: &[f32]) -> f32 {
    signal
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count() as f32
        / signal.len() as f32
}

/// Autocorrelation period in frames between 80 Hz and 600 Hz.
fn period(signal: &[f32]) -> usize {
    let score = |lag: usize| -> f32 {
        signal
            .iter()
            .zip(&signal[lag..])
            .map(|(a, b)| a * b)
            .sum::<f32>()
            / (signal.len() - lag) as f32
    };
    (80..600)
        .max_by(|&a, &b| score(a).total_cmp(&score(b)))
        .unwrap()
}

/// Energy near `frequency`, summed over neighbouring harmonics.
fn band_energy(signal: &[f32], frequency: f64) -> f64 {
    (-4..=4)
        .map(|step| {
            let w = std::f64::consts::TAU * (frequency + f64::from(step) * 30.0) / f64::from(RATE);
            let (re, im) = signal
                .iter()
                .enumerate()
                .fold((0.0, 0.0), |(re, im), (i, &s)| {
                    let (sin, cos) = (w * i as f64).sin_cos();
                    (re + f64::from(s) * cos, im + f64::from(s) * sin)
                });
            re * re + im * im
        })
        .sum()
}

fn builtin(request: &VocalSynthRequest) -> Vec<f32> {
    vocal_formant::render(request)
}

#[test]
fn builtin_voice_sings_pitch_vowels_and_consonants() {
    let audio = builtin(&phrase());
    assert_eq!(audio.len(), RATE as usize);
    assert_eq!(audio, builtin(&phrase()), "not deterministic");
    assert!(audio.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    assert_eq!(rms(span(&audio, 0.0, 0.05)), 0.0);
    assert_eq!(rms(span(&audio, 0.9, 1.0)), 0.0);

    let sibilant = span(&audio, 0.12, 0.19);
    let vowel = span(&audio, 0.35, 0.6);
    assert!(rms(vowel) > 0.08);
    assert!(rms(sibilant) > 0.02);
    assert!(zero_crossings(sibilant) > 4.0 * zero_crossings(vowel));
    // MIDI 57 is 220 Hz.
    assert!(period(vowel).abs_diff(218) <= 4, "{}", period(vowel));

    let sung = |phone: &str| builtin(&request("v", vec![note(0.1, 0.9, 45.0, &[phone])]));
    let (ee, ah) = (sung("IY"), sung("AA"));
    let ratio = |audio: &[f32]| {
        let vowel = span(audio, 0.3, 0.6);
        band_energy(vowel, 2290.0) / band_energy(vowel, 1090.0)
    };
    assert!(
        ratio(&ee) > 5.0 * ratio(&ah),
        "{} {}",
        ratio(&ee),
        ratio(&ah)
    );
}

#[test]
fn builtin_voice_follows_glides_vibrato_and_phones() {
    let mut glide = note(0.0, 1.0, 57.0, &["AA"]);
    glide.glide_from_midi = Some(45.0);
    glide.glide_s = 0.6;
    let audio = builtin(&request("g", vec![glide.clone()]));
    assert!(period(span(&audio, 0.02, 0.1)) > 380);
    assert!(period(span(&audio, 0.75, 0.9)).abs_diff(218) <= 4);

    let steady = note(0.0, 1.0, 57.0, &["AA"]);
    let mut wobbly = steady.clone();
    wobbly.vibrato_depth_cents = 80.0;
    let steady = builtin(&request("s", vec![steady]));
    let wobbly = builtin(&request("s", vec![wobbly]));
    // Identical until the vibrato delay, apart from whole-note level matching.
    let differs = |from, to| {
        let (a, b) = (span(&steady, from, to), span(&wobbly, from, to));
        let gain = rms(b) / rms(a);
        let error: Vec<f32> = a.iter().zip(b).map(|(a, b)| a * gain - b).collect();
        rms(&error) / rms(b)
    };
    assert!(differs(0.01, 0.19) < 1e-3);
    assert!(differs(0.5, 0.9) > 0.1);

    // Every phone spelling the lyric front end can emit renders cleanly,
    // including stress digits, overlaps, empty lists and out-of-range times.
    let phones = [
        "B", "K", "D", "F", "G", "H", "J", "KS", "L", "M", "N", "P", "R", "S", "T", "V", "W", "Y",
        "Z", "SH", "CH", "TH", "NG", "HH", "JH", "DH", "ZH", "??",
    ];
    let mut notes: Vec<_> = phones
        .iter()
        .map(|p| note(0.1, 0.5, 60.0, &[p, "OW1", p]))
        .collect();
    notes.push(note(-1.0, 40.0, 500.0, &[]));
    notes.push(note(0.5, 0.2, 60.0, &["AY"]));
    notes.push(note(0.3, 0.301, 60.0, &["S", "T", "R", "EY", "NG", "KS"]));
    let audio = builtin(&request("all", notes));
    assert!(audio.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    assert!(rms(&audio) > 0.01);
}

#[test]
fn builtin_render_is_memoized() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path(), 4 << 20).unwrap();
    let run =
        |fresh| synthesize_vocals_with(&phrase(), &cache, &VocalBackend::Builtin, fresh).unwrap();
    let first = run(false);
    assert_eq!(first.source, VocalSource::BuiltinFormant);
    assert!(!first.cache_hit);
    assert_eq!(first.left, builtin(&phrase()));
    assert_eq!(first.left, first.right);
    let path = first.audio_path.clone().unwrap();
    assert!(path.starts_with(dir.path()) && path.is_file());
    let hit = run(false);
    assert!(hit.cache_hit);
    assert_eq!((hit.left, hit.right), (first.left, first.right));
    assert!(!run(true).cache_hit);
}

#[test]
fn vocal_cache_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    // One second of float stereo is about 384 KB.
    let cache = VocalCache::new(dir.path(), 900_000).unwrap();
    let run = |digest: &str| {
        let request = request(digest, vec![note(0.1, 0.4, 60.0, &["AA"])]);
        synthesize_vocals_with(&request, &cache, &VocalBackend::Builtin, false).unwrap()
    };
    run("a");
    run("b");
    assert!(run("a").cache_hit);
    run("c");
    assert!(run("a").cache_hit);
    assert!(!run("b").cache_hit);
    assert!(cache.total_bytes().unwrap() <= 900_000);
}

/// A JSON-stdio backend that records its input, counts calls and answers with
/// a prepared mono 16-bit file.
fn mock_backend(dir: &Path, body: &str) -> VocalBackend {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(dir.join("voice.wav"), spec).unwrap();
    for sample in [16_384_i16, -16_384, 8192] {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    let script = dir.join("backend.sh");
    fs::write(&script, format!("cd '{}'\n{body}\n", dir.display())).unwrap();
    VocalBackend::parse(OsStr::new(&format!("/bin/sh {}", script.display())))
}

const ANSWER: &str = r#"read -r line
printf '%s' "$line" > request.json
echo run >> calls
echo 'loading model'
printf '{"ok":true,"audio_path":"%s/voice.wav","error":null}\n' "$PWD""#;

fn calls(dir: &Path) -> usize {
    fs::read_to_string(dir.join("calls")).map_or(0, |s| s.lines().count())
}

#[test]
fn external_backend_round_trip_and_memoization() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 4 << 20).unwrap();
    let backend = mock_backend(dir.path(), ANSWER);
    // A built-in render must not shadow a newly configured backend.
    synthesize_vocals_with(&phrase(), &cache, &VocalBackend::Builtin, false).unwrap();

    let run = |backend, fresh| synthesize_vocals_with(&phrase(), &cache, backend, fresh).unwrap();
    let first = run(&backend, false);
    assert_eq!(first.source, VocalSource::ExternalBackend);
    assert!(!first.cache_hit);
    assert_eq!(first.left.len(), RATE as usize);
    assert_eq!(first.left[..4], [0.5, -0.5, 0.25, 0.0]);
    assert_eq!(first.left, first.right);
    let sent = fs::read(dir.path().join("request.json")).unwrap();
    assert_eq!(
        serde_json::from_slice::<VocalSynthRequest>(&sent).unwrap(),
        phrase()
    );

    assert!(run(&backend, false).cache_hit);
    assert_eq!(calls(dir.path()), 1);
    assert!(!run(&backend, true).cache_hit);
    assert_eq!(calls(dir.path()), 2);
    // Finished external renders are reused when no backend is configured.
    let offline = run(&VocalBackend::Builtin, false);
    assert!(offline.cache_hit);
    assert_eq!(offline.source, VocalSource::ExternalBackend);
}

#[test]
fn backend_failures_are_typed_and_never_cached() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 4 << 20).unwrap();
    let run = |backend: &VocalBackend| {
        synthesize_vocals_with(&phrase(), &cache, backend, false).unwrap_err()
    };
    let refused = mock_backend(
        dir.path(),
        r#"echo '{"ok":false,"audio_path":null,"error":"no model"}'"#,
    );
    assert!(matches!(
        run(&refused),
        VocalError::Backend { error: Some(e) } if e == "no model"
    ));
    let silent = mock_backend(dir.path(), "echo broken >&2; exit 3");
    assert!(matches!(
        run(&silent),
        VocalError::NoResponse { status: Some(s), stderr }
            if s.code() == Some(3) && stderr.trim() == "broken"
    ));
    let pathless = mock_backend(
        dir.path(),
        r#"echo '{"ok":true,"audio_path":null,"error":null}'"#,
    );
    assert!(matches!(run(&pathless), VocalError::MissingAudioPath));
    let mut hung = mock_backend(dir.path(), "exec sleep 30");
    if let VocalBackend::Command { timeout, .. } = &mut hung {
        *timeout = Duration::from_millis(100);
    }
    let started = Instant::now();
    assert!(matches!(run(&hung), VocalError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(10));
    let absent = VocalBackend::parse(OsStr::new("/nonexistent/backend"));
    assert!(matches!(run(&absent), VocalError::Spawn { .. }));
    assert_eq!(cache.total_bytes().unwrap(), 0);

    // A wrong sample rate is rejected rather than played at the wrong speed.
    let backend = mock_backend(dir.path(), ANSWER);
    let mut other = phrase();
    other.sample_rate = 44_100;
    assert!(matches!(
        synthesize_vocals_with(&other, &cache, &backend, false),
        Err(VocalError::SampleRateMismatch {
            expected: 44_100,
            found: RATE
        })
    ));
}

#[test]
fn requests_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path(), 1 << 20).unwrap();
    let mut bad = vec![phrase(), phrase(), phrase(), phrase()];
    bad[0].request_digest.clear();
    bad[1].sample_rate = 0;
    bad[2].total_frames = u64::MAX;
    bad[3].notes[0].onset_s = f64::NAN;
    for request in bad {
        assert!(matches!(
            synthesize_vocals_with(&request, &cache, &VocalBackend::Builtin, false),
            Err(VocalError::InvalidRequest)
        ));
    }
}

#[test]
fn backend_parsing() {
    assert_eq!(VocalBackend::parse(OsStr::new("  ")), VocalBackend::Builtin);
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("my backend");
    fs::write(&spaced, "").unwrap();
    assert!(matches!(
        VocalBackend::parse(spaced.as_os_str()),
        VocalBackend::Command { program, args, .. } if program == spaced && args.is_empty()
    ));
}

const CHILD_DIR: &str = "MZ_PLUGINS_TEST_VOCAL_DIR";

/// Runs only inside the process spawned by the next test.
#[test]
fn environment_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let output = synthesize_vocals(&phrase(), Some(&dir.join("cache")), false).unwrap();
    fs::write(dir.join("source"), format!("{:?}", output.source)).unwrap();
}

#[test]
fn public_entry_point_honors_the_environment() {
    // A child process receives the variable, so this one is never mutated.
    for (configured, expected) in [(true, "ExternalBackend"), (false, "BuiltinFormant")] {
        let dir = tempfile::tempdir().unwrap();
        mock_backend(dir.path(), ANSWER);
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "vocal_runner::tests::environment_child"])
            .env(CHILD_DIR, dir.path())
            .env_remove(VOCAL_BACKEND_ENV)
            .stdout(Stdio::null());
        if configured {
            let script = dir.path().join("backend.sh");
            child.env(VOCAL_BACKEND_ENV, format!("/bin/sh {}", script.display()));
        }
        assert!(child.status().unwrap().success());
        assert_eq!(
            fs::read_to_string(dir.path().join("source")).unwrap(),
            expected
        );
    }
}
