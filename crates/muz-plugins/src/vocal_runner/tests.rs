use super::*;
use muz_proto::VocalNoteSegment;
use std::fs;

const RATE: u32 = 48_000;

fn note(onset_s: f64, release_s: f64, pitch_midi: f64, phones: &[&str]) -> VocalNoteSegment {
    VocalNoteSegment {
        tone_id: None,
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
        take: None,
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
        depends: Vec::new(),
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
printf '{"ok":true,"protocol":3,"audio_path":"%s/voice.wav","error":null}\n' "$PWD""#;

fn calls(dir: &Path) -> usize {
    fs::read_to_string(dir.join("calls")).map_or(0, |s| s.lines().count())
}

/// The phrases of `request` keyed as `backend` caches them.
fn plan(
    request: &VocalSynthRequest,
    backend: &VocalBackend,
) -> Result<Vec<VocalPhrase>, VocalError> {
    plan_vocal_phrases_for(request, &backend.identity(&request.voice_id, None)?)
}

/// Phrase layout does not depend on the backend.
fn layout(request: &VocalSynthRequest) -> Result<Vec<VocalPhrase>, VocalError> {
    plan(request, &VocalBackend::Builtin)
}

#[test]
fn external_backend_round_trip_and_memoization() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 4 << 20).unwrap();
    let backend = mock_backend(dir.path(), ANSWER);
    // Late enough for the whole lead-in.
    let phrase = || request("phrase", vec![note(0.3, 0.9, 57.0, &["S", "AA", "N"])]);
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
    let planned = plan(&phrase(), &backend).unwrap();
    assert_eq!(
        serde_json::from_slice::<VocalSynthRequest>(&sent).unwrap(),
        planned[0].request
    );

    assert!(run(&backend, false).cache_hit);
    assert_eq!(calls(dir.path()), 1);
    assert!(!run(&backend, true).cache_hit);
    assert_eq!(calls(dir.path()), 2);
    // The built-in voice never plays what an external backend rendered.
    let offline = run(&VocalBackend::Builtin, false);
    assert_eq!(offline.source, VocalSource::BuiltinFormant);
    assert_eq!(offline.left, builtin(&phrase()));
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
        r#"echo '{"ok":false,"protocol":3,"audio_path":null,"error":"no model"}'"#,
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
    let crashed = mock_backend(dir.path(), "kill -KILL $$");
    assert!(
        matches!(run(&crashed),VocalError::NoResponse {status:Some(s),..} if s.code().is_none())
    );
    let foreign = mock_backend(
        dir.path(),
        r#"echo '{"ok":true,"protocol":3,"alignments":{"other":{"control":"score","notes":[]}}}'"#,
    );
    assert!(
        matches!(run(&foreign),VocalError::Backend{error:Some(e)} if e == "invalid phrase alignment")
    );
    let pathless = mock_backend(
        dir.path(),
        r#"echo '{"ok":true,"protocol":3,"audio_path":null,"error":null}'"#,
    );
    assert!(matches!(run(&pathless), VocalError::MissingAudioPath));
    let mut hung = mock_backend(dir.path(), "exec sleep 30");
    if let VocalBackend::Command { timeout, .. } = &mut hung {
        *timeout = Duration::from_millis(100);
    }
    // A runner that ignored the timeout would wait for the 30 s child to exit and report
    // `NoResponse`, so the variant alone shows the timeout ended the wait.
    assert!(matches!(run(&hung), VocalError::Timeout));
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
            .env("XDG_CONFIG_HOME", dir.path().join("empty-xdg"))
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

/// A two-phrase track: a hyphenated word spanning a rest, then a slur after one.
fn song() -> VocalSynthRequest {
    let sung = |onset: f64, lyric: &str, slur: bool| {
        let mut n = note(onset, onset + 0.4, 60.4, &["L", "OW1"]);
        n.lyric = lyric.into();
        n.slur = slur;
        n
    };
    let mut request = request(
        "song",
        vec![
            // Deliberately out of order.
            sung(2.6, "you", false),
            sung(0.5, "hel-", false),
            sung(1.6, "lo", false),
            sung(3.6, "", true),
        ],
    );
    request.total_frames = u64::from(RATE) * 5;
    request.phrase_gap_s = Some(0.5);
    request
}

#[test]
fn phrases_split_at_rests_but_not_inside_words_or_slurs() {
    let phrases = layout(&song()).unwrap();
    let shape: Vec<_> = phrases
        .iter()
        .map(|p| (p.start_frame, p.request.total_frames, p.request.notes.len()))
        .collect();
    // Starts 0.3 s before the first note, ends 0.35 s after the last.
    assert_eq!(shape, [(9_600, 103_200, 2), (110_400, 98_400, 2)]);
    let second = &phrases[1].request;
    assert_eq!(second.notes[0].onset_s, 0.3);
    assert_eq!(second.notes[0].release_s, 0.7);
    assert_eq!(second.notes[1].onset_s, 1.3);
    assert_eq!(second.phrase_gap_s, Some(0.5));
    assert_ne!(phrases[0].request.request_digest, second.request_digest);

    let count = |request: &VocalSynthRequest| layout(request).unwrap().len();
    let pair = |rest: f64, gap| {
        let mut r = request(
            "pair",
            vec![
                note(0.1, 0.5, 60.0, &["AA"]),
                note(0.5 + rest, 1.5, 60.0, &["AA"]),
            ],
        );
        r.total_frames = u64::from(RATE) * 2;
        r.phrase_gap_s = gap;
        r
    };
    // A rest equal to the gap separates; a shorter one does not.
    assert_eq!(count(&pair(0.3, Some(0.3))), 2);
    assert_eq!(count(&pair(0.299, Some(0.3))), 1);
    assert_eq!(count(&pair(0.49, None)), 1);
    assert_eq!(count(&pair(DEFAULT_PHRASE_GAP_S, None)), 2);

    // Unbroken singing is still limited in length.
    let mut long = request(
        "long",
        (0..30)
            .map(|i| note(f64::from(i), f64::from(i) + 1.0, 60.0, &["AA"]))
            .collect(),
    );
    long.total_frames = u64::from(RATE) * 30;
    let phrases = layout(&long).unwrap();
    assert_eq!(phrases.len(), 2);
    assert_eq!(phrases[0].request.notes.len(), 22);

    // Nothing past the end of the song is requested.
    let mut short = song();
    short.total_frames = u64::from(RATE);
    let phrases = layout(&short).unwrap();
    assert_eq!(phrases.len(), 1);
    assert_eq!(phrases[0].request.total_frames, 55_200);
    assert!(layout(&request("empty", Vec::new())).unwrap().is_empty());
}

#[test]
fn a_fresh_synthesis_is_what_every_later_render_plays() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), NATIVE);
    let run = |request: &VocalSynthRequest, backend, fresh| {
        synthesize_vocals_with(request, &cache, backend, fresh).unwrap()
    };
    // The same notes in a longer song, as with another export tail.
    let mut longer = song();
    longer.total_frames += u64::from(RATE);
    assert_eq!(run(&song(), &backend, false).left[9_600], 0.5);

    // The backend now sings differently, and only the longer song is redone.
    let spec = hound::WavReader::open(dir.path().join("voice.wav"))
        .unwrap()
        .spec();
    let mut writer = hound::WavWriter::create(dir.path().join("voice.wav"), spec).unwrap();
    writer.write_sample(8192_i16).unwrap();
    writer.finalize().unwrap();
    assert_eq!(run(&longer, &backend, true).left[9_600], 0.25);

    let output = run(&song(), &backend, false);
    assert_eq!(output.left[9_600], 0.25);
    assert!(output.cache_hit);
}

#[test]
fn long_phrases_are_divided_at_their_longest_rest() {
    // Thirty one-second notes with no breath as long as the phrase gap.
    let sung = |rests: &[(usize, f64)], tied: &[usize]| {
        let mut notes = Vec::new();
        let mut at = 0.0;
        for i in 0..30 {
            at += rests.iter().find(|r| r.0 == i).map_or(0.0, |r| r.1);
            let mut n = note(at, at + 0.9, 60.0, &["AA"]);
            n.onset_s = at;
            n.lyric = if tied.contains(&(i + 1)) { "to-" } else { "la" }.into();
            notes.push(n);
            at += 0.9;
        }
        let mut long = request("long", notes);
        long.total_frames = u64::from(RATE) * 40;
        layout(&long)
            .unwrap()
            .iter()
            .map(|p| p.request.notes.len())
            .collect::<Vec<_>>()
    };
    // The longest rest wins over later, shorter ones that would also fit.
    assert_eq!(sung(&[(12, 0.4), (18, 0.2)], &[]), [12, 18]);
    // Equal rests: the latest that fits.
    assert_eq!(sung(&[(12, 0.4), (18, 0.4)], &[]), [18, 12]);
    // A rest inside a hyphenated word is not a place to cut.
    assert_eq!(sung(&[(12, 0.4), (18, 0.2)], &[12]), [18, 12]);
    // A longer rest past the limit is out of reach of the first phrase, and
    // the remainder fits without another cut.
    assert_eq!(sung(&[(8, 0.2), (27, 0.45)], &[]), [8, 22]);
}

/// Saves each request and answers it with the shared voice file.
const NATIVE: &str = r#"read -r line
echo run >> calls
printf '%s' "$line" > "request-$(wc -l < calls | tr -d ' ').json"
printf '{"ok":true,"protocol":3,"audio_path":"%s/voice.wav","error":null}\n' "$PWD""#;

/// Writes every listed phrase to its output path, like the SoulX worker.
const BATCHED: &str = r#"line=$(cat)
echo run >> calls
printf '%s' "$line" > "request-$(wc -l < calls | tr -d ' ').json"
printf '%s' "$line" | grep -o '"output_path":"[^"]*"' | cut -d'"' -f4 |
while read -r out; do cp voice.wav "$out"; done
ids=$(printf '%s' "$line" | grep -o '"id":"[^"]*"' | cut -d'"' -f4 |
    sed 's/.*/"&"/' | paste -sd, -)
echo 'progress'
printf '{"ok":true,"protocol":3,"rendered":[%s]}\n' "$ids""#;

fn sent(dir: &Path, call: usize) -> serde_json::Value {
    let bytes = fs::read(dir.join(format!("request-{call}.json"))).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn placed_at(audio: &[f32], frame: usize) {
    assert_eq!(audio[frame..frame + 4], [0.5, -0.5, 0.25, 0.0], "{frame}");
}

#[test]
fn native_workers_render_one_phrase_per_run_and_only_when_changed() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), NATIVE);
    let run = |request: &VocalSynthRequest, fresh| {
        synthesize_vocals_with(request, &cache, &backend, fresh).unwrap()
    };
    let planned = plan(&song(), &backend).unwrap();
    let first = run(&song(), false);
    assert_eq!(calls(dir.path()), 2);
    for (i, phrase) in planned.iter().enumerate() {
        let request: VocalSynthRequest = serde_json::from_value(sent(dir.path(), i + 1)).unwrap();
        assert_eq!(request, phrase.request);
    }
    assert_eq!(first.left.len(), RATE as usize * 5);
    placed_at(&first.left, 9_600);
    placed_at(&first.left, 110_400);
    assert_eq!(first.left[9_599], 0.0);
    assert_eq!(first.left.iter().filter(|&&s| s != 0.0).count(), 6);
    assert_eq!(first.left, first.right);
    assert!(!first.cache_hit);
    assert_eq!(first.phrases.len(), 2);

    assert!(run(&song(), false).cache_hit);
    assert_eq!(calls(dir.path()), 2);

    // Editing one lyric re-renders only its phrase, even though the caller's
    // track digest also changed.
    let mut edited = song();
    edited.request_digest = "song-2".into();
    edited.notes[0].lyric = "two".into();
    let second = run(&edited, false);
    assert_eq!(calls(dir.path()), 3);
    let hits: Vec<_> = second.phrases.iter().map(|p| p.cache_hit).collect();
    assert_eq!(hits, [true, false]);
    assert_eq!(sent(dir.path(), 3)["notes"][0]["lyric"], "two");
    placed_at(&second.left, 9_600);

    // Dropping a phrase needs no synthesis.
    let mut fewer = edited.clone();
    fewer.notes.retain(|n| n.onset_s < 2.0);
    let fewer = run(&fewer, false);
    assert_eq!(fewer.source, VocalSource::ExternalBackend);
    assert!(fewer.cache_hit);
    assert_eq!(calls(dir.path()), 3);

    assert!(!run(&song(), true).cache_hit);
    assert_eq!(calls(dir.path()), 5);
}

#[test]
fn batching_preserves_written_stress_for_whole_words_and_their_slurs() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), BATCHED);
    let mut req = song();
    req.notes[1].phones = vec!["HH".into(), "AH0".into()];
    req.notes[2].lyric = "lo2".into();
    req.notes[2].phones = vec!["L".into(), "OW2".into()];
    // A slur between the two syllables does not end the hyphenated word.
    let mut hold = note(0.9, 1.0, 61., &["AH0"]);
    hold.slur = true;
    req.notes.push(hold);
    let mut plain = note(2., 2.1, 60., &["AE1", "T"]);
    plain.lyric = "at".into();
    req.notes.push(plain);

    let run = |r: &VocalSynthRequest| synthesize_vocals_with(r, &cache, &backend, false).unwrap();
    let first = run(&req);
    assert_eq!(first.phrases.len(), 2);
    let batch = sent(dir.path(), 1);
    let notes = &batch["phrases"][0]["notes"];
    assert_eq!(notes[0]["phonemes"], "HH-AH0");
    assert_eq!(notes[1]["phonemes"], "AH0");
    assert_eq!(notes[2]["lyric"], "lo2");
    assert_eq!(notes[2]["phonemes"], "L-OW2");
    assert!(notes[3]["phonemes"].is_null());
    assert!(batch["phrases"][1]["notes"][0]["phonemes"].is_null());

    // Existing unmarked takes retain their keys. The same request rendered
    // before scored stress reached the worker cannot serve a marked phrase.
    let identity = backend.identity(&req.voice_id, None).unwrap();
    let context = key_context(&req, &identity).unwrap();
    for (index, phrase) in plan(&req, &backend).unwrap().into_iter().enumerate() {
        let mut body = phrase.request;
        let digest = std::mem::take(&mut body.request_digest);
        let old = phrases::content_digest("mz-vocal-phrase-2", &body, &context);
        assert_eq!(digest == old, index == 1);
    }

    req.notes[0].lyric = "hold0".into();
    req.notes[0].phones = vec!["HH".into(), "OW0".into()];
    req.notes[3].phones = vec!["OW0".into(), "L".into(), "D".into()];
    let second = run(&req);
    assert!(second.phrases[0].cache_hit && !second.phrases[1].cache_hit);
    let batch = sent(dir.path(), 2);
    assert_eq!(batch["phrases"].as_array().unwrap().len(), 1);
    let notes = &batch["phrases"][0]["notes"];
    assert_eq!(notes[0]["phonemes"], "HH-OW0");
    assert_eq!(notes[1]["phonemes"], "OW0-L-D");
    assert_eq!(notes[1]["lyric"], "~");
    assert!(run(&req).cache_hit);
    assert_eq!(calls(dir.path()), 2);
}

#[test]
fn batching_workers_receive_the_soulx_form_once() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), BATCHED);
    let mut request = song();
    let prompt = dir.path().join("prompt.wav");
    fs::write(&prompt, b"prompt").unwrap();
    request.prompt_wav = Some(prompt.to_string_lossy().into_owned());
    request.prompt_text = Some("ah".into());
    request.control_mode = Some("melody".into());
    request.cfg = Some(2.5);
    request.steps = Some(12);
    request.seed = Some(7);
    let first = &mut request.notes[1];
    first.velocity = 0.5;
    first.scoop_cents = -60.0;
    first.vibrato_depth_cents = 30.0;
    first.glide_from_midi = Some(55.0);
    first.glide_s = 0.08;
    request.notes[2].lyric.clear();
    request.notes[2].fall_cents = -40.0;

    let output = synthesize_vocals_with(&request, &cache, &backend, false).unwrap();
    assert_eq!(calls(dir.path()), 1);
    placed_at(&output.left, 9_600);
    placed_at(&output.left, 110_400);

    let sent = sent(dir.path(), 1);
    assert_eq!(sent["protocol"], WORKER_PROTOCOL_VERSION);
    assert!(sent.get("report_progress").is_none());
    // An unnamed command is named after its program.
    assert_eq!(sent["backend"], "sh");
    assert_eq!(sent["sample_rate"], RATE);
    // The top level stays a complete request for the first phrase.
    let top: VocalSynthRequest = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(top, plan(&request, &backend).unwrap()[0].request);

    let phrases = sent["phrases"].as_array().unwrap();
    assert_eq!(phrases.len(), 2);
    let phrase = &phrases[0];
    assert_eq!(phrase["id"], top.request_digest.as_str());
    assert!(Path::new(phrase["output_path"].as_str().unwrap()).is_absolute());
    assert_eq!(phrase["track"], "tenor");
    assert_eq!(phrase["phrase_index"], 0);
    assert_eq!(phrases[1]["phrase_index"], 1);
    assert_eq!(phrase["prompt"], prompt.to_str().unwrap());
    assert_eq!(phrase["prompt_text"], "ah");
    assert_eq!(phrase["control"], "melody");
    assert_eq!(phrase["cfg"], 2.5);
    assert_eq!(phrase["steps"], 12);
    assert_eq!(phrase["seed"], 7);
    assert_eq!(phrase["pad_lead_s"], 0.3);
    assert_eq!(phrase["pad_tail_s"], 0.35);
    assert_eq!(phrase["duration_s"], 2.15);
    assert_eq!(
        phrase["notes"][0],
        serde_json::json!({
            "start_s": 0.3, "end_s": 0.7, "pitch": 60, "velocity": 0.5,
            "lyric": "hel-", "slur": false, "phonemes": null,
            "expr": {
                "vibrato": {"rate_hz": 5.5, "depth_cents": 30.0, "delay_ms": 200.0},
                "scoop_cents": -60.0,
                "glide_ms": 80.0
            }
        })
    );
    // Without a lyric the phones are sent as an override.
    let unworded = &phrase["notes"][1];
    assert_eq!(unworded["phonemes"], "L-OW1");
    assert_eq!(unworded["lyric"], "L-OW1");
    assert_eq!(
        unworded["expr"],
        serde_json::json!({"vibrato": false, "fall_cents": -40.0})
    );
    let slur = &phrases[1]["notes"][1];
    assert_eq!((&slur["slur"], &slur["lyric"]), (&true.into(), &"~".into()));
    assert_eq!(slur["phonemes"], serde_json::Value::Null);

    // No staging files outlive the run.
    assert!(
        fs::read_dir(cache.root())
            .unwrap()
            .all(|e| e.unwrap().file_type().unwrap().is_file())
    );

    // Unset parameters are omitted so the worker can apply per-voice `vocals.json` defaults.
    synthesize_vocals_with(&song(), &cache, &backend, false).unwrap();
    let defaults = &self::sent(dir.path(), 2)["phrases"][0];
    assert!(defaults.get("control").is_none());
    assert!(defaults.get("cfg").is_none());
    assert!(defaults.get("steps").is_none());
    assert!(defaults.get("seed").is_none());
    assert!(defaults.get("prompt").is_none());
}

#[test]
fn repeated_phrases_share_one_render() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), BATCHED);
    let mut chorus = request(
        "chorus",
        vec![note(1.0, 1.4, 60.0, &["AA"]), note(3.1, 3.5, 60.0, &["AA"])],
    );
    chorus.total_frames = u64::from(RATE) * 4;
    let output = synthesize_vocals_with(&chorus, &cache, &backend, false).unwrap();
    assert_eq!(output.phrases[0].digest, output.phrases[1].digest);
    assert_eq!(sent(dir.path(), 1)["phrases"].as_array().unwrap().len(), 1);
    placed_at(&output.left, 33_600);
    placed_at(&output.left, 134_400);
}

#[test]
fn progress_counts_cached_and_repeated_phrases_without_rendering_twice() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), BATCHED);
    let mut chorus = request(
        "chorus",
        vec![
            note(1.0, 1.4, 60.0, &["AA"]),
            note(3.1, 3.5, 60.0, &["AA"]),
            note(5.0, 5.4, 61.0, &["AA"]),
        ],
    );
    chorus.total_frames = u64::from(RATE) * 6;
    let run = |req: &VocalSynthRequest, fresh| {
        let mut counts = Vec::new();
        let mut report = |n, total| counts.push((n, total));
        let mut progress = PhraseProgress {
            report: Some(&mut report),
            ..Default::default()
        };
        synthesize_with_progress(req, &cache, &backend, None, fresh, &mut progress).unwrap();
        counts
    };
    // Workers that emit no notices still advance on validated results.
    assert_eq!(run(&chorus, false), [(0, 3), (2, 3), (3, 3)]);
    assert_eq!(sent(dir.path(), 1)["report_progress"], true);
    assert_eq!(run(&chorus, false), [(3, 3)]);
    assert_eq!(calls(dir.path()), 1);
    chorus.notes[2].pitch_midi = 64.0;
    assert_eq!(run(&chorus, false), [(2, 3), (3, 3)]);
    assert_eq!(run(&chorus, true), [(0, 3), (2, 3), (3, 3)]);
}

#[test]
fn worker_progress_before_failure_does_not_claim_batch_success() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(
        dir.path(),
        r#"line=$(cat)
echo '{"protocol":3,"phrase_done":"unknown"}'
printf '%s' "$line" | grep -o '"id":"[^"]*"' | cut -d'"' -f4 |
while read -r id; do
    printf '{"protocol":3,"phrase_done":"%s"}\n' "$id" "$id"
done
echo '{"protocol":3,"ok":false,"error":"failed"}'"#,
    );
    let mut counts = Vec::new();
    let mut report = |n, total| counts.push((n, total));
    let mut progress = PhraseProgress {
        report: Some(&mut report),
        ..Default::default()
    };
    let result = synthesize_with_progress(&song(), &cache, &backend, None, false, &mut progress);
    assert!(matches!(result, Err(VocalError::Backend { .. })));
    assert_eq!(counts, [(0, 2), (1, 2)]);
}

#[test]
fn finished_phrases_survive_a_failed_batch() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    // Writes the first phrase only, then reports an error.
    let failing = mock_backend(
        dir.path(),
        r#"line=$(cat)
out=$(printf '%s' "$line" | grep -o '"output_path":"[^"]*"' | head -n1 | cut -d'"' -f4)
cp voice.wav "$out"
echo '{"ok":false,"protocol":3,"error":"out of memory"}'
exit 1"#,
    );
    assert!(matches!(
        synthesize_vocals_with(&song(), &cache, &failing, false),
        Err(VocalError::Backend { error: Some(e) }) if e == "out of memory"
    ));
    let backend = mock_backend(dir.path(), BATCHED);
    let output = synthesize_vocals_with(&song(), &cache, &backend, false).unwrap();
    assert_eq!(sent(dir.path(), 1)["phrases"].as_array().unwrap().len(), 1);
    assert!(output.phrases[0].cache_hit && !output.phrases[1].cache_hit);

    // A batch claiming nothing is an error, not a loop.
    let idle = mock_backend(
        dir.path(),
        r#"echo '{"ok":true,"protocol":3,"rendered":[]}'"#,
    );
    assert!(matches!(
        synthesize_vocals_with(&song(), &cache, &idle, true),
        Err(VocalError::MissingAudioPath)
    ));
}

#[test]
fn every_request_field_changes_the_cache_keys() {
    let dir = tempfile::tempdir().unwrap();
    let prompt = dir.path().join("prompt.wav");
    fs::write(&prompt, b"one").unwrap();
    let base = {
        let mut r = phrase();
        r.total_frames = u64::from(RATE) * 2;
        r
    };
    let keys = |request: &VocalSynthRequest| {
        (
            VocalCache::key(request),
            layout(request).unwrap()[0].request.request_digest.clone(),
        )
    };
    let original = keys(&base);
    assert_eq!(keys(&base.clone()), original);
    type Edit = fn(&mut VocalSynthRequest);
    let edits: [(&str, Edit); 23] = [
        ("voice_id", |r| r.voice_id = "alto".into()),
        ("sample_rate", |r| r.sample_rate = 44_100),
        ("prompt_wav", |r| r.prompt_wav = Some("other.wav".into())),
        ("prompt_text", |r| r.prompt_text = Some("oh".into())),
        ("control_mode", |r| r.control_mode = Some("melody".into())),
        ("cfg", |r| r.cfg = Some(2.0)),
        ("steps", |r| r.steps = Some(8)),
        ("seed", |r| r.seed = Some(1)),
        ("phrase_gap_s", |r| r.phrase_gap_s = Some(0.7)),
        ("onset_s", |r| r.notes[0].onset_s = 0.25),
        ("release_s", |r| r.notes[0].release_s = 0.9),
        ("pitch_midi", |r| r.notes[0].pitch_midi = 58.0),
        ("glide_from", |r| r.notes[0].glide_from_midi = Some(50.0)),
        ("glide_s", |r| r.notes[0].glide_s = 0.1),
        ("phones", |r| r.notes[0].phones.push("T".into())),
        ("vibrato_rate", |r| r.notes[0].vibrato_rate_hz = 6.0),
        ("vibrato_depth", |r| r.notes[0].vibrato_depth_cents = 9.0),
        ("vibrato_delay", |r| r.notes[0].vibrato_delay_s = 0.3),
        ("velocity", |r| r.notes[0].velocity = 0.4),
        ("lyric", |r| r.notes[0].lyric = "sun".into()),
        ("slur", |r| r.notes[0].slur = true),
        ("scoop/fall", |r| r.notes[0].scoop_cents = 1.0),
        ("take", |r| r.notes[0].take = Some(2)),
    ];
    let mut seen = std::collections::BTreeSet::from([original.0.clone(), original.1.clone()]);
    for (name, edit) in edits {
        let mut changed = base.clone();
        edit(&mut changed);
        let (track, phrase) = keys(&changed);
        assert!(seen.insert(track), "track key ignores {name}");
        assert!(seen.insert(phrase), "phrase key ignores {name}");
    }
    let mut fall = base.clone();
    fall.notes[0].fall_cents = 1.0;
    assert!(seen.insert(keys(&fall).1), "phrase key ignores fall_cents");

    // The caller's digest and the song length identify the track only.
    for edit in [
        (|r: &mut VocalSynthRequest| r.request_digest = "x".into()) as Edit,
        |r| r.total_frames += 1,
    ] {
        let mut changed = base.clone();
        edit(&mut changed);
        let (track, phrase) = keys(&changed);
        assert_ne!(track, original.0);
        assert_eq!(phrase, original.1);
    }

    // Replacing the prompt recording, or adding metadata beside it.
    let mut prompted = base.clone();
    prompted.prompt_wav = Some(prompt.to_string_lossy().into_owned());
    let before = keys(&prompted);
    fs::write(&prompt, b"longer").unwrap();
    let replaced = keys(&prompted);
    // The built-in voice ignores the recording; the phrase key follows it.
    assert_eq!(replaced.0, before.0);
    assert_ne!(replaced.1, before.1);
    fs::write(dir.path().join("prompt.meta.json"), b"{}").unwrap();
    assert_ne!(keys(&prompted).1, replaced.1);
}

#[test]
fn new_fields_are_validated() {
    type Edit = fn(&mut VocalSynthRequest);
    let edits: [Edit; 6] = [
        |r| r.cfg = Some(f32::NAN),
        |r| r.phrase_gap_s = Some(-1.0),
        |r| r.phrase_gap_s = Some(f64::INFINITY),
        |r| r.notes[0].velocity = f32::NAN,
        |r| r.notes[0].scoop_cents = f32::INFINITY,
        |r| r.notes[0].glide_from_midi = Some(f64::NAN),
    ];
    for edit in edits {
        let mut request = phrase();
        edit(&mut request);
        assert!(matches!(layout(&request), Err(VocalError::InvalidRequest)));
    }
}

#[test]
fn builtin_voice_follows_velocity_scoops_falls_slurs_and_seed() {
    let base = note(0.1, 0.9, 57.0, &["S", "AA"]);
    let sing = |edit: &dyn Fn(&mut VocalNoteSegment)| {
        let mut note = base.clone();
        edit(&mut note);
        builtin(&request("e", vec![note]))
    };
    let plain = sing(&|_| {});
    let soft = sing(&|n| n.velocity = 0.2);
    let ratio = rms(span(&soft, 0.4, 0.6)) / rms(span(&plain, 0.4, 0.6));
    assert!((ratio - 0.4).abs() < 0.01, "{ratio}");

    // One octave below, arriving at 220 Hz.
    let scooped = sing(&|n| n.scoop_cents = -1200.0);
    assert!(period(span(&scooped, 0.1, 0.12)) > 330);
    assert!(period(span(&scooped, 0.5, 0.7)).abs_diff(218) <= 4);
    let falling = sing(&|n| n.fall_cents = -1200.0);
    assert!(period(span(&falling, 0.5, 0.7)).abs_diff(218) <= 4);
    assert!(period(span(&falling, 0.87, 0.9)) > 330);

    let slurred = sing(&|n| n.slur = true);
    assert!(rms(span(&plain, 0.02, 0.09)) > 0.02);
    assert_eq!(rms(span(&slurred, 0.0, 0.09)), 0.0);

    let mut seeded = request("e", vec![base.clone()]);
    seeded.seed = Some(99);
    assert_ne!(builtin(&seeded), plain);
}

#[test]
fn vocals_json_backend_discovery_and_explicit_builtin_override() {
    let dir = tempfile::tempdir().unwrap();
    let xdg = dir.path().join("xdg");
    let home = dir.path().join("home");
    let mz_cfg = xdg.join("mz");
    fs::create_dir_all(&mz_cfg).unwrap();
    fs::create_dir_all(&home).unwrap();

    let vocals_json = mz_cfg.join("vocals.json");
    fs::write(
        &vocals_json,
        r#"{
            "default_backend": "soulx",
            "backends": {
                "other": { "command": ["~/bin/other-worker", "--flag"] },
                "soulx": {
                    "command": ["~/venv/bin/python", "~/workers/vocal_worker.py", "--mode", "v2"],
                    "fingerprint_paths": ["~/workers/vocal_worker.py"]
                }
            },
            "voices": {
                "alto_warm": { "prompt_wav": "~/prompts/alto.wav", "prompt_text": "hold on" }
            }
        }"#,
    )
    .unwrap();

    // 1. Unset MZ_VOCAL_BACKEND loads the default backend from vocals.json and expands `~/`
    let res = VocalBackend::resolve_from_env_with(|k| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(
        res.origin,
        VocalBackendOrigin::ConfigFile {
            path: vocals_json.clone(),
            backend_name: "soulx".to_owned(),
        }
    );
    match &res.backend {
        VocalBackend::Command { program, args, .. } => {
            assert_eq!(program, &home.join("venv/bin/python"));
            assert_eq!(
                args,
                &vec![
                    home.join("workers/vocal_worker.py").into_os_string(),
                    OsString::from("--mode"),
                    OsString::from("v2"),
                ]
            );
        }
        other => panic!("expected Command backend from vocals.json, got {other:?}"),
    }

    // 2. Empty/whitespace MZ_VOCAL_BACKEND also falls through to vocals.json
    let res_blank = VocalBackend::resolve_from_env_with(|k| match k {
        VOCAL_BACKEND_ENV => Some(OsString::from("   ")),
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(res_blank.backend, res.backend);

    // 3. Explicit default_backend picks named backend instead of soulx
    fs::write(
        &vocals_json,
        r#"{
            "default_backend": "other",
            "backends": {
                "other": { "command": ["~/bin/other-worker", "--flag"] },
                "soulx": { "command": ["~/venv/bin/python"] }
            }
        }"#,
    )
    .unwrap();
    let res_default = VocalBackend::resolve_from_env_with(|k| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(
        res_default.origin,
        VocalBackendOrigin::ConfigFile {
            path: vocals_json.clone(),
            backend_name: "other".to_owned(),
        }
    );

    // 3b. Several backends and no default_backend: no name is preferred.
    fs::write(
        &vocals_json,
        r#"{ "backends": {
            "other": { "command": ["~/bin/other-worker"] },
            "soulx": { "command": ["~/venv/bin/python"] }
        } }"#,
    )
    .unwrap();
    let env = |k: &str| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    };
    assert!(matches!(
        VocalBackend::try_resolve_for_piece_with(None, env),
        Err(VocalError::Config {
            problem: VocalConfigProblem::AmbiguousBackend { available },
            ..
        }) if available == ["other", "soulx"]
    ));
    fs::write(
        &vocals_json,
        r#"{ "default_backend": "missing", "backends": { "other": { "command": ["x"] } } }"#,
    )
    .unwrap();
    assert!(matches!(
        VocalBackend::try_resolve_for_piece_with(None, env),
        Err(VocalError::Config {
            problem: VocalConfigProblem::UnknownDefaultBackend { name, .. },
            ..
        }) if name == "missing"
    ));
    fs::write(&vocals_json, "{ not json").unwrap();
    assert!(matches!(
        VocalBackend::try_resolve_for_piece_with(None, env),
        Err(VocalError::Config {
            problem: VocalConfigProblem::Parse { .. },
            ..
        })
    ));
    fs::write(
        &vocals_json,
        r#"{ "default_backend": "other", "backends": {
            "other": { "command": ["~/bin/other-worker", "--flag"] }
        } }"#,
    )
    .unwrap();

    // 4. MZ_VOCAL_BACKEND=builtin overrides vocals.json and flags ExplicitBuiltin
    assert_eq!(
        VocalBackend::parse(OsStr::new("builtin")),
        VocalBackend::Builtin
    );
    assert_eq!(
        VocalBackend::parse(OsStr::new("BUILTIN")),
        VocalBackend::Builtin
    );
    let res_builtin = VocalBackend::resolve_from_env_with(|k| match k {
        VOCAL_BACKEND_ENV => Some(OsString::from("builtin")),
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(res_builtin.backend, VocalBackend::Builtin);
    assert_eq!(res_builtin.origin, VocalBackendOrigin::EnvBuiltin);

    // 5. Unconfigured env + missing vocals.json flags UnconfiguredBackend on lyric fallback
    let empty_xdg = dir.path().join("missing-xdg");
    let res_unconf = VocalBackend::resolve_from_env_with(|k| match k {
        "XDG_CONFIG_HOME" => Some(empty_xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(res_unconf.backend, VocalBackend::Builtin);
    assert_eq!(
        res_unconf.origin,
        VocalBackendOrigin::UnconfiguredFallback {
            checked_config: Some(empty_xdg.join("mz/vocals.json")),
        }
    );
    let cache = VocalCache::new(dir.path().join("cache"), 1 << 20).unwrap();
    let out = synthesize_vocals_with(&phrase(), &cache, &res_unconf.backend, false).unwrap();
    assert_eq!(
        res_unconf.builtin_fallback_reason(&out, true),
        Some(VocalFallbackReason::UnconfiguredBackend {
            checked_config: Some(empty_xdg.join("mz/vocals.json")),
        })
    );
    assert_eq!(res_unconf.builtin_fallback_reason(&out, false), None);
    assert_eq!(
        res_builtin.builtin_fallback_reason(&out, true),
        Some(VocalFallbackReason::ExplicitBuiltin)
    );

    // 6. Voice prompt lookup reads vocals.json and voices.json
    let voices_json = mz_cfg.join("voices.json");
    fs::write(
        &voices_json,
        r#"{ "tenor_bright": { "prompt_wav": "prompts/tenor.wav", "prompt_text": "shine" } }"#,
    )
    .unwrap();
    let resolved_tenor = resolve_voice_prompt_with("tenor_bright", |k| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    })
    .unwrap();
    assert_eq!(
        resolved_tenor,
        Some((
            mz_cfg
                .join("prompts/tenor.wav")
                .to_string_lossy()
                .into_owned(),
            Some("shine".to_owned()),
        ))
    );
    assert_eq!(
        resolve_voice_prompt_with("unknown_voice", |k| match k {
            "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
            "HOME" => Some(home.as_os_str().to_os_string()),
            _ => None,
        })
        .unwrap(),
        None
    );

    // 7. `default_prompt_dir` and `"text"` alias match `mz_vocal_worker.py` lookup
    let studio_dir = home.join("studio_prompts");
    fs::create_dir_all(&studio_dir).unwrap();
    let soprano_wav = studio_dir.join("soprano.wav");
    let cfg_fallback_wav = mz_cfg.join("local_alt.wav");
    fs::write(&soprano_wav, b"wav1").unwrap();
    fs::write(&cfg_fallback_wav, b"wav2").unwrap();
    fs::write(
        &vocals_json,
        r#"{
            "default_prompt_dir": "~/studio_prompts",
            "voices": {
                "soprano_air": { "prompt": "soprano.wav", "text": "light" },
                "local_alt": { "prompt_wav": "local_alt.wav", "prompt_text": "", "text": "warm" }
            }
        }"#,
    )
    .unwrap();
    let env_lookup = |k: &str| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    };
    assert_eq!(
        resolve_voice_prompt_with("soprano_air", env_lookup).unwrap(),
        Some((
            soprano_wav.to_string_lossy().into_owned(),
            Some("light".to_owned()),
        ))
    );
    assert_eq!(
        resolve_voice_prompt_with("local_alt", env_lookup).unwrap(),
        Some((
            cfg_fallback_wav.to_string_lossy().into_owned(),
            Some("warm".to_owned()),
        ))
    );
    // Reserved top-level keys in voices.json/vocals.json must not resolve as voices.
    assert_eq!(
        resolve_voice_prompt_with("default_prompt_dir", env_lookup).unwrap(),
        None
    );
}

#[test]
fn a_voice_profile_without_a_prompt_is_an_error_naming_the_field() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("piece");
    fs::create_dir_all(&piece).unwrap();
    fs::write(
        piece.join("vocals.json"),
        r#"{ "voices": { "alto_warm": { "prompt_text": "la la", "seed": 42, "takes": 3 } } }"#,
    )
    .unwrap();
    let env_lookup = |_: &str| None;
    let err = resolve_voice_config_for_piece_with("alto_warm", Some(&piece), env_lookup)
        .expect_err("a profile without `prompt_wav` is refused, not skipped");
    match &err {
        VocalError::Config {
            path,
            problem: VocalConfigProblem::VoiceMissingField { voice, field },
        } => {
            assert_eq!(path, &piece.join("vocals.json"));
            assert_eq!(voice, "alto_warm");
            assert_eq!(*field, "prompt_wav");
        }
        other => panic!("expected a missing-field config error, got {other:?}"),
    }
    assert!(err.to_string().contains("`prompt_wav`"), "{err}");
    // A voice the file does not name is still simply not configured there.
    assert!(
        resolve_voice_config_for_piece_with("tenor", Some(&piece), env_lookup)
            .unwrap()
            .is_none()
    );
}

#[test]
fn public_entry_point_loads_vocals_json_when_env_unset() {
    let dir = tempfile::tempdir().unwrap();
    mock_backend(dir.path(), ANSWER);
    let script = dir.path().join("backend.sh");
    let xdg = dir.path().join("xdg");
    fs::create_dir_all(xdg.join("mz")).unwrap();
    fs::write(
        xdg.join("mz/vocals.json"),
        serde_json::json!({
            "backends": {
                "soulx": { "command": ["/bin/sh", script.to_string_lossy()] }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Unset MZ_VOCAL_BACKEND -> picks up vocals.json -> ExternalBackend
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "vocal_runner::tests::environment_child"])
        .env(CHILD_DIR, dir.path())
        .env("XDG_CONFIG_HOME", &xdg)
        .env_remove(VOCAL_BACKEND_ENV)
        .stdout(Stdio::null());
    assert!(child.status().unwrap().success());
    assert_eq!(
        fs::read_to_string(dir.path().join("source")).unwrap(),
        "ExternalBackend"
    );

    // Explicit MZ_VOCAL_BACKEND=builtin -> overrides vocals.json -> BuiltinFormant
    let dir2 = tempfile::tempdir().unwrap();
    let mut child2 = Command::new(std::env::current_exe().unwrap());
    child2
        .args(["--exact", "vocal_runner::tests::environment_child"])
        .env(CHILD_DIR, dir2.path())
        .env("XDG_CONFIG_HOME", &xdg)
        .env(VOCAL_BACKEND_ENV, "builtin")
        .stdout(Stdio::null());
    assert!(child2.status().unwrap().success());
    assert_eq!(
        fs::read_to_string(dir2.path().join("source")).unwrap(),
        "BuiltinFormant"
    );
}

#[test]
fn piece_local_vocals_json_precedence_and_relative_backend_paths() {
    let dir = tempfile::tempdir().unwrap();
    let xdg = dir.path().join("xdg");
    let home = dir.path().join("home");
    let piece = dir.path().join("my_piece");
    let mz_cfg = xdg.join("mz");
    fs::create_dir_all(&mz_cfg).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(piece.join("prompts")).unwrap();
    fs::write(piece.join("custom_worker.py"), "# worker").unwrap();
    fs::write(piece.join("prompts/lead.wav"), b"wav").unwrap();
    fs::write(mz_cfg.join("global_lead.wav"), b"wav").unwrap();

    // Global config defines a default backend and a global voice with the same name.
    fs::write(
        mz_cfg.join("vocals.json"),
        r#"{
            "backends": {
                "soulx": { "command": ["~/global_venv/bin/python", "~/global_worker.py"] }
            },
            "voices": {
                "shared_voice": { "prompt_wav": "global_lead.wav", "prompt_text": "global", "cfg": 2.5 },
                "global_only": { "prompt_wav": "global_lead.wav", "prompt_text": "only" }
            }
        }"#,
    )
    .unwrap();

    // Piece-local vocals.json overrides both backend (with relative ./custom_worker.py) and voice.
    fs::write(
        piece.join("vocals.json"),
        r#"{
            "backends": {
                "soulx": { "command": ["~/venv/bin/python", "./custom_worker.py", "--mode", "score"] }
            },
            "default_prompt_dir": "./prompts",
            "voices": {
                "shared_voice": {
                    "prompt_wav": "lead.wav",
                    "prompt_text": "piece",
                    "control": "score",
                    "cfg": 4.2,
                    "steps": 48,
                    "seed": 109,
                    "phrase_gap_s": 0.65
                }
            }
        }"#,
    )
    .unwrap();

    let env_lookup = |k: &str| match k {
        "XDG_CONFIG_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    };

    // 1. Piece-local backend wins over global and resolves `./custom_worker.py` against piece dir.
    let res = VocalBackend::resolve_for_piece_with(Some(&piece), env_lookup);
    assert_eq!(
        res.origin,
        VocalBackendOrigin::ConfigFile {
            path: piece.join("vocals.json"),
            backend_name: "soulx".to_owned(),
        }
    );
    match &res.backend {
        VocalBackend::Command { program, args, .. } => {
            assert_eq!(program, &home.join("venv/bin/python"));
            assert_eq!(
                args,
                &vec![
                    piece.join("custom_worker.py").into_os_string(),
                    OsString::from("--mode"),
                    OsString::from("score"),
                ]
            );
        }
        other => panic!("expected piece-local Command backend, got {other:?}"),
    }

    // 2. Piece-local voice profile wins over global and extracts control/cfg/steps/seed/phrase_gap_s.
    let resolved = resolve_voice_config_for_piece_with("shared_voice", Some(&piece), env_lookup)
        .expect("the voice profile is valid")
        .expect("piece-local voice resolves");
    assert_eq!(
        resolved.prompt_wav,
        piece.join("prompts/lead.wav").to_string_lossy()
    );
    assert_eq!(resolved.prompt_text.as_deref(), Some("piece"));
    assert_eq!(resolved.control_mode.as_deref(), Some("score"));
    assert_eq!(resolved.cfg, Some(4.2));
    assert_eq!(resolved.steps, Some(48));
    assert_eq!(resolved.seed, Some(109));
    assert_eq!(resolved.phrase_gap_s, Some(0.65));

    // 3. Unknown voice in piece-local config falls through cleanly to global vocals.json.
    let fallback = resolve_voice_config_for_piece_with("global_only", Some(&piece), env_lookup)
        .expect("the voice profile is valid")
        .expect("global fallback voice resolves");
    assert_eq!(fallback.prompt_text.as_deref(), Some("only"));

    // 4. Piece-local vocals.json with voices only (no backends) falls through to global backend.
    fs::write(
        piece.join("vocals.json"),
        r#"{ "default_prompt_dir": "./prompts", "voices": { "shared_voice": { "prompt_wav": "lead.wav" } } }"#,
    )
    .unwrap();
    let res_global = VocalBackend::resolve_for_piece_with(Some(&piece), env_lookup);
    assert_eq!(
        res_global.origin,
        VocalBackendOrigin::ConfigFile {
            path: mz_cfg.join("vocals.json"),
            backend_name: "soulx".to_owned(),
        }
    );

    // 5. Explicit MZ_VOCAL_CACHE_DIR overrides XDG_CACHE_HOME.
    let cache_dir = default_vocal_cache_dir_with(|k| match k {
        VOCAL_CACHE_DIR_ENV => Some(OsString::from("~/shared-vocals")),
        "XDG_CACHE_HOME" => Some(xdg.as_os_str().to_os_string()),
        "HOME" => Some(home.as_os_str().to_os_string()),
        _ => None,
    });
    assert_eq!(cache_dir, Some(home.join("shared-vocals")));
}

#[test]
fn builtin_cache_is_isolated_from_external_phrases_and_preview_is_non_blocking() {
    let dir = tempfile::tempdir().unwrap();
    // Small budget: external phrase is ~800 KB, builtin renders are ~1.9 MB each.
    let cache = VocalCache::new(dir.path().join("cache"), 2_000_000).unwrap();
    let backend = mock_backend(dir.path(), BATCHED);

    // 1. Render and cache two external phrases.
    let first = synthesize_vocals_with(&song(), &cache, &backend, false).unwrap();
    assert_eq!(first.source, VocalSource::ExternalBackend);
    assert_eq!(calls(dir.path()), 1);

    // 2. Render several built-in formant previews — must live in `builtin/` and NEVER evict external phrases!
    for i in 0..4 {
        let mut r = request(&format!("formant_{i}"), vec![note(0.1, 0.5, 60.0, &["AA"])]);
        r.total_frames = u64::from(RATE) * 4;
        let out = synthesize_vocals_with(&r, &cache, &VocalBackend::Builtin, false).unwrap();
        assert_eq!(out.source, VocalSource::BuiltinFormant);
        assert!(
            out.audio_path
                .unwrap()
                .starts_with(cache.root().join("builtin"))
        );
    }

    // 3. Cached-or-preview returns 100% external hit without invoking the backend.
    let identity = backend.identity("tenor", None).unwrap();
    let preview_hit =
        synthesize_vocals_cached_or_preview_as(&song(), &cache, Some(&identity)).unwrap();
    assert_eq!(preview_hit.source, VocalSource::ExternalBackend);
    assert!(preview_hit.cache_hit);
    assert_eq!(calls(dir.path()), 1);

    // 4. Editing one phrase yields a partial hit: phrase 0 keeps external audio, phrase 1 gets
    //    in-memory formant preview, and the external backend is NEVER spawned.
    let mut edited = song();
    edited.notes[0].lyric = "edited".into();
    let partial = synthesize_vocals_cached_or_preview_as(&edited, &cache, Some(&identity)).unwrap();
    assert_eq!(partial.source, VocalSource::Mixed);
    assert_eq!(partial.phrases[0].source, VocalSource::ExternalBackend);
    assert_eq!(partial.phrases[1].source, VocalSource::BuiltinFormant);
    let combined = mix_vocal_renders(
        vec![partial.clone(), preview_hit.clone()],
        edited.sample_rate,
        edited.total_frames,
    );
    assert_eq!(combined.source, VocalSource::Mixed);
    assert!(!partial.cache_hit);
    assert_eq!(
        partial
            .phrases
            .iter()
            .map(|p| p.cache_hit)
            .collect::<Vec<_>>(),
        vec![true, false]
    );
    assert_eq!(calls(dir.path()), 1);
    placed_at(&partial.left, 9_600);
}

#[test]
fn external_worker_receives_piece_local_config_and_cache_dir() {
    let dir = tempfile::tempdir().unwrap();
    let piece = dir.path().join("piece_dir");
    fs::create_dir_all(&piece).unwrap();
    let piece_cfg = piece.join("vocals.json");
    fs::write(&piece_cfg, r#"{"voices":{}}"#).unwrap();

    let cache = VocalCache::new(dir.path().join("shared_cache"), 16 << 20).unwrap();
    let env_dump = dir.path().join("worker_env.txt");
    let script_body = format!(
        r#"read -r line
printf 'CACHE=%s\nCONFIG=%s\nROOT=%s\n' "$MZ_VOCAL_CACHE_DIR" "$MZ_VOCAL_CONFIG" "$MZ_PIECE_ROOT" > "{}"
out=$(printf '%s' "$line" | grep -o '"output_path":"[^"]*"' | head -n1 | cut -d'"' -f4)
cp voice.wav "$out"
id=$(printf '%s' "$line" | grep -o '"id":"[^"]*"' | head -n1 | cut -d'"' -f4)
printf '{{"ok":true,"protocol":3,"rendered":["%s"]}}\n' "$id""#,
        env_dump.display()
    );
    let backend = mock_backend(dir.path(), &script_body);
    let out =
        synthesize_vocals_with_piece(&phrase(), &cache, &backend, Some(&piece), false).unwrap();
    assert_eq!(out.source, VocalSource::ExternalBackend);
    let dumped = fs::read_to_string(&env_dump).unwrap();
    assert!(
        dumped.contains(&format!("CACHE={}", cache.root().display())),
        "dumped env: {dumped}"
    );
    assert!(
        dumped.contains(&format!("ROOT={}", piece.display())),
        "dumped env: {dumped}"
    );
    // When parent env doesn't override MZ_VOCAL_CONFIG, piece-local vocals.json is forwarded.
    if std::env::var_os(VOCAL_CONFIG_ENV).is_none() {
        assert!(
            dumped.contains(&format!("CONFIG={}", piece_cfg.display())),
            "dumped env: {dumped}"
        );
    }
}

#[test]
fn python_worker_explains_the_same_phrases_on_fresh_and_cached_renders() {
    use muz_proto::PhoneSelection;
    let dir = tempfile::tempdir().unwrap();
    let worker =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/test_mz_vocal_worker.py");
    let backend = VocalBackend::command(
        "python3".into(),
        vec!["-B".into(), worker.into(), "--fixture-worker".into()],
    );
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let prompt = dir.path().join("private.wav");
    fs::write(&prompt, b"prompt A").unwrap();
    let mut notes = vec![
        note(0.3, 0.6, 60.0, &[]),
        note(0.6, 1.0, 62.0, &[]),
        note(1.0, 1.5, 64.0, &[]),
        note(1.5, 2.0, 65.0, &["G", "OW1"]),
        note(2.0, 2.5, 67.0, &[]),
    ];
    notes[0].lyric = "hold".into();
    notes[1].slur = true;
    notes[2].lyric = "hello".into();
    notes[4].lyric = "zzzzz".into();
    // A stress reversal on a word that the worker would otherwise pronounce
    // with a different vowel, including its coda on the last note.
    let mut marked = note(2.5, 2.75, 65., &["HH", "OW0"]);
    marked.lyric = "hold0".into();
    notes.push(marked);
    let mut continuation = note(2.75, 3.0, 64., &["OW0", "L", "D"]);
    continuation.slur = true;
    notes.push(continuation);
    // One continuous passage longer than the worker's phrase budget.
    for i in 0..22 {
        notes.push(note(3.0 + i as f64, 4.0 + i as f64, 60.0, &["AA1"]));
    }
    let mut req = request("fixture", notes);
    req.sample_rate = 24_000;
    req.total_frames = 25 * 24_000;
    req.control_mode = Some("melody".into());
    req.prompt_wav = Some(prompt.to_string_lossy().into_owned());
    let render =
        |r: &VocalSynthRequest| synthesize_vocals_with(r, &cache, &backend, false).unwrap();
    let fresh = render(&req);
    assert_eq!(fresh.phrases.len(), 2);
    let first = fresh.phrases[0].alignment.as_ref().unwrap();
    assert_eq!(first.notes[0].phones, ["HH", "OW1"]);
    assert_eq!(first.notes[1].phones, ["OW1", "L", "D"]);
    assert_eq!(first.notes[1].syllables, [0, 0, 0]);
    assert_eq!(first.notes[2].syllables, [1, 1, 2, 2]);
    assert_eq!(first.notes[3].selection, PhoneSelection::Override);
    assert_eq!(first.notes[3].phones, ["G", "OW1"]);
    assert!(first.notes[4].default_vowel);
    assert_eq!(first.notes[5].selection, PhoneSelection::Override);
    assert_eq!(first.notes[5].phones, ["HH", "OW0"]);
    assert_eq!(first.notes[6].selection, PhoneSelection::Override);
    assert_eq!(first.notes[6].phones, ["OW0", "L", "D"]);
    assert!(first.model_sha256.is_some());
    let cut = plan(&req, &backend).unwrap();
    for (p, played) in cut.iter().zip(&fresh.phrases) {
        assert_eq!(played.start_frame, p.start_frame);
        assert!(played.alignment.as_ref().unwrap().matches(&p.request));
    }
    let mut corrupt = first.clone();
    corrupt.notes[1].syllables[0] = 1;
    assert!(!corrupt.matches(&cut[0].request));
    corrupt = first.clone();
    corrupt.notes[1].phones[0] = "/private/voice".into();
    assert!(!corrupt.matches(&cut[0].request));
    req.notes[0].tone_id = Some(99);
    let cached = render(&req);
    assert!(cached.cache_hit);
    assert_eq!(cached.phrases[0].alignment.as_ref(), Some(first));
    fs::write(&prompt, b"prompt B").unwrap();
    let changed = render(&req);
    assert!(!changed.cache_hit);
    assert_ne!(
        changed.phrases[0].alignment.as_ref().unwrap().prompt_sha256,
        first.prompt_sha256
    );
    assert!(!serde_json::to_string(first).unwrap().contains("private"));
}

#[test]
fn damaged_phrase_rebuilds_without_discarding_its_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let cache = VocalCache::new(dir.path().join("cache"), 16 << 20).unwrap();
    let backend = mock_backend(dir.path(), NATIVE);
    let run = || synthesize_vocals_with(&song(), &cache, &backend, false).unwrap();
    let planned = plan(&song(), &backend).unwrap();
    let first = run();
    let digest = cache.phrase_audio_digest(&planned[0]).unwrap();
    let path = cache
        .root()
        .join(format!("{}.wav", planned[0].request.request_digest));
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(path, bytes).unwrap();
    assert!(cache.phrase_audio_digest(&planned[0]).is_none());
    let repaired = run();
    assert_eq!(calls(dir.path()), 3);
    assert_eq!(repaired.left, first.left);
    assert_eq!(repaired.right, first.right);
    assert_eq!(cache.phrase_audio_digest(&planned[0]), Some(digest));
    assert!(!repaired.phrases[0].cache_hit && repaired.phrases[1].cache_hit);
}
