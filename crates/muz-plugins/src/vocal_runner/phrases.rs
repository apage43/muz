//! Breath-phrase planning, content digests and the worker request payload.

use crate::lru::key_digest;
use muz_proto::{PhoneSelection, VocalNoteSegment, VocalSynthRequest};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Rest that separates two phrases when a request names none.
pub const DEFAULT_PHRASE_GAP_S: f64 = 0.5;
/// Phrases are also divided so that none sings for longer than this.
pub const MAX_PHRASE_SECONDS: f64 = 22.0;
/// Silence requested before a phrase's first note.
pub const PHRASE_PAD_LEAD_S: f64 = 0.30;
/// Silence requested after a phrase's last note.
pub const PHRASE_PAD_TAIL_S: f64 = 0.35;
/// Version of the batched `phrases` worker protocol. A worker echoes it as
/// `protocol` in every response; any other value is rejected.
pub const WORKER_PROTOCOL_VERSION: u32 = 3;
/// Absorbs floating-point error when comparing a rest against the gap.
const GAP_TOLERANCE_S: f64 = 1e-9;
/// Shorter silences between notes are articulation, not places to cut a long
/// phrase.
const MIN_CUT_REST_S: f64 = 0.05;

/// One breath phrase of a vocal track.
#[derive(Clone, Debug, PartialEq)]
pub struct VocalPhrase {
    /// Song frame at which the phrase's audio begins. Negative when the first
    /// note comes sooner than [`PHRASE_PAD_LEAD_S`] into the song.
    pub start_frame: i64,
    /// A self-contained request: note times are relative to `start_frame`,
    /// `total_frames` is the phrase length and `request_digest` identifies the
    /// phrase's content wherever it sits in the song.
    pub request: VocalSynthRequest,
}

/// A file whose bytes could not be read while hashing it into a cache key.
#[derive(Debug)]
pub(crate) struct UnreadableFile {
    pub(crate) path: PathBuf,
    pub(crate) source: io::Error,
}

/// SHA-256 of a file's bytes, `None` when it does not exist.
pub(crate) fn file_digest(path: &Path) -> Result<Option<[u8; 32]>, UnreadableFile> {
    let unreadable = |source| UnreadableFile {
        path: path.to_path_buf(),
        source,
    };
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unreadable(e)),
    };
    let mut hasher = Sha256::new();
    let mut chunk = vec![0_u8; 1 << 16];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => hasher.update(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(unreadable(e)),
        }
    }
    Ok(Some(hasher.finalize().into()))
}

/// The bytes of the voice prompt and of its sidecar metadata, by content: the
/// same recording under another path shares cached audio, and a replaced
/// recording does not, whatever its size or modification time.
pub(crate) fn prompt_fingerprint(request: &VocalSynthRequest) -> Result<Vec<u8>, UnreadableFile> {
    let Some(prompt) = request.prompt_wav.as_deref() else {
        return Ok(Vec::new());
    };
    let prompt = Path::new(prompt);
    let mut fingerprint = Vec::with_capacity(66);
    for path in [prompt.to_path_buf(), prompt.with_extension("meta.json")] {
        match file_digest(&path)? {
            Some(digest) => {
                fingerprint.push(1);
                fingerprint.extend_from_slice(&digest);
            }
            None => fingerprint.push(0),
        }
    }
    Ok(fingerprint)
}

/// What a phrase key depends on besides the phrase's own fields: the identity
/// of the engine that renders it, the content of the voice prompt and of the
/// files the voice depends on.
pub(crate) struct KeyContext<'a> {
    pub(crate) backend: &'a str,
    pub(crate) prompt: Vec<u8>,
    pub(crate) depends: Vec<Vec<u8>>,
}

/// SHA-256 over every field of `request` except the paths it names, plus the
/// content of those files and the backend identity.
pub(crate) fn content_digest(
    domain: &str,
    request: &VocalSynthRequest,
    context: &KeyContext<'_>,
) -> String {
    // Serialization covers all fields, including ones added to the protocol.
    // It cannot fail: the type holds only strings, numbers and lists.
    let mut keyed = request.clone();
    keyed.prompt_wav = None;
    keyed.depends.clear();
    let body = serde_json::to_vec(&keyed).unwrap_or_default();
    let mut fields = vec![
        domain.as_bytes(),
        &body,
        &context.prompt,
        context.backend.as_bytes(),
    ];
    fields.extend(context.depends.iter().map(Vec::as_slice));
    key_digest(&fields)
}

/// Rounds to 0.1 ms so a phrase keeps its digest when moved within the song.
/// Rounding to whole nanoseconds first drops floating-point noise, which could
/// otherwise tip a time that lies halfway between two steps either way.
fn tidy(seconds: f64) -> f64 {
    ((seconds * 1e9).round() / 1e5).round() / 1e4
}

/// Divides validated notes into phrases: a new one starts after a rest of at
/// least `phrase_gap_s`, and a phrase longer than [`MAX_PHRASE_SECONDS`] is
/// divided at its longest rest. Slurs and the syllables of a hyphenated word are
/// never separated.
fn group(notes: &[VocalNoteSegment], gap_s: f64) -> Vec<Vec<&VocalNoteSegment>> {
    let mut sorted: Vec<_> = notes.iter().collect();
    sorted.sort_by(|a, b| a.onset_s.total_cmp(&b.onset_s));
    let mut breaths: Vec<Vec<&VocalNoteSegment>> = Vec::new();
    // Latest release in the current phrase; notes may overlap.
    let mut end = f64::NEG_INFINITY;
    for note in sorted {
        let joins = breaths.last().is_some_and(|phrase| {
            note.continues_word(phrase) || note.onset_s - end < gap_s - GAP_TOLERANCE_S
        });
        if joins && let Some(phrase) = breaths.last_mut() {
            phrase.push(note);
            end = end.max(note.release_s);
        } else {
            breaths.push(vec![note]);
            end = note.release_s;
        }
    }

    let mut groups = Vec::new();
    for breath in breaths {
        let mut rest = breath.as_slice();
        while let Some(cut) = cut_point(rest) {
            let (head, tail) = rest.split_at(cut);
            groups.push(head.to_vec());
            rest = tail;
        }
        groups.push(rest.to_vec());
    }
    groups
}

/// Where to divide a phrase that is too long: before the note following the
/// longest rest that leaves the first part within [`MAX_PHRASE_SECONDS`], the
/// latest such place when rests are equal. When none leaves it within the limit,
/// the first place a cut is allowed. `None` when the phrase fits or cannot be
/// divided.
fn cut_point(phrase: &[&VocalNoteSegment]) -> Option<usize> {
    let first = phrase.first()?.onset_s;
    let fits = |release: f64| release - first <= MAX_PHRASE_SECONDS + GAP_TOLERANCE_S;
    if phrase.iter().all(|n| fits(n.release_s)) {
        return None;
    }
    let mut best: Option<(usize, f64)> = None;
    let mut end = phrase[0].release_s;
    for i in 1..phrase.len() {
        let note = phrase[i];
        if !note.continues_word(&phrase[..i]) {
            if !fits(end) {
                return Some(best.map_or(i, |(at, _)| at));
            }
            let rest = note.onset_s - end;
            let rest = if rest < MIN_CUT_REST_S - GAP_TOLERANCE_S {
                0.0
            } else {
                rest
            };
            if best.is_none_or(|(_, longest)| rest >= longest - GAP_TOLERANCE_S) {
                best = Some((i, rest));
            }
        }
        end = end.max(note.release_s);
    }
    best.map(|(at, _)| at)
}

/// Plans the phrases of a validated request. Phrases starting at or after the
/// end of the song are omitted.
pub(crate) fn plan(request: &VocalSynthRequest, context: &KeyContext<'_>) -> Vec<VocalPhrase> {
    let rate = f64::from(request.sample_rate);
    let gap = request.phrase_gap_s.unwrap_or(DEFAULT_PHRASE_GAP_S);
    group(&request.notes, gap)
        .into_iter()
        .filter_map(|notes| {
            let first = notes.first()?.onset_s;
            let start_frame = ((first - PHRASE_PAD_LEAD_S) * rate).round() as i64;
            if start_frame >= request.total_frames as i64 {
                return None;
            }
            // Times count from the first note, not from `start_frame`: its
            // rounding differs from place to place in the song.
            let local = |at: f64| tidy(PHRASE_PAD_LEAD_S + (at - first));
            // A note held past the end of the song does not lengthen the phrase.
            let song_end = request.total_frames as f64 / rate;
            let release = notes
                .iter()
                .fold(first, |end, n| end.max(n.release_s))
                .min(song_end);
            let duration = local(release + PHRASE_PAD_TAIL_S).max(PHRASE_PAD_TAIL_S);
            let mut phrase = VocalSynthRequest {
                request_digest: String::new(),
                voice_id: request.voice_id.clone(),
                sample_rate: request.sample_rate,
                total_frames: (duration * rate).round() as u64,
                notes: notes
                    .into_iter()
                    .map(|note| VocalNoteSegment {
                        onset_s: local(note.onset_s),
                        release_s: local(note.release_s),
                        ..note.clone()
                    })
                    .collect(),
                prompt_wav: request.prompt_wav.clone(),
                prompt_text: request.prompt_text.clone(),
                control_mode: request.control_mode.clone(),
                cfg: request.cfg,
                steps: request.steps,
                seed: request.seed,
                phrase_gap_s: request.phrase_gap_s,
                depends: request.depends.clone(),
            };
            // Previously, marked lyrics went through worker G2P despite having
            // the same scored phones in the cache key. Retain unaffected takes.
            let domain = if phrase
                .notes
                .iter()
                .any(VocalNoteSegment::has_written_stress)
            {
                "mz-vocal-phrase-scored-stress"
            } else {
                "mz-vocal-phrase-2"
            };
            phrase.request_digest = content_digest(domain, &phrase, context);
            Some(VocalPhrase {
                start_frame,
                request: phrase,
            })
        })
        .collect()
}

/// One line of worker input. The flattened top level is a complete
/// [`VocalSynthRequest`] for the first pending phrase; `phrases` describes every
/// pending phrase in the batched worker form; `backend` is the configured
/// backend name.
#[derive(Serialize)]
pub(crate) struct WorkerPayload<'a> {
    #[serde(flatten)]
    request: &'a VocalSynthRequest,
    protocol: u32,
    return_alignment: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    report_progress: bool,
    backend: &'a str,
    phrases: Vec<WorkerPhrase<'a>>,
}

#[derive(Serialize)]
struct WorkerPhrase<'a> {
    id: &'a str,
    output_path: String,
    track: &'a str,
    phrase_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_text: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    control: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cfg: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed: Option<u64>,
    /// The take of the first note that names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    take: Option<u32>,
    pad_lead_s: f64,
    pad_tail_s: f64,
    duration_s: f64,
    options: serde_json::Map<String, serde_json::Value>,
    notes: Vec<WorkerNote>,
}

#[derive(Serialize)]
struct WorkerNote {
    start_s: f64,
    end_s: f64,
    pitch: u8,
    velocity: f64,
    lyric: String,
    slur: bool,
    /// Scored ARPAbet for stress-marked words and unworded attacks.
    phonemes: Option<String>,
    expr: serde_json::Value,
}

impl WorkerNote {
    fn new(note: &VocalNoteSegment, selection: PhoneSelection) -> Self {
        let written = note.lyric.trim();
        let phonemes = (selection == PhoneSelection::Override).then(|| note.phones.join("-"));
        let lyric = match (written.is_empty(), note.slur) {
            (false, _) => written,
            (true, true) => "~",
            (true, false) => phonemes.as_deref().unwrap_or("ah"),
        };
        // Decimal rounding keeps `f32` noise out of the JSON.
        let round = |v: f32| (f64::from(v) * 1000.0).round() / 1000.0;
        let mut expr = serde_json::Map::new();
        let vibrato = if note.vibrato_depth_cents > 0.0 {
            serde_json::json!({
                "rate_hz": round(note.vibrato_rate_hz),
                "depth_cents": round(note.vibrato_depth_cents),
                "delay_ms": (f64::from(note.vibrato_delay_s) * 1000.0).round(),
            })
        } else {
            false.into()
        };
        expr.insert("vibrato".into(), vibrato);
        for (key, cents) in [
            ("scoop_cents", note.scoop_cents),
            ("fall_cents", note.fall_cents),
        ] {
            if cents != 0.0 {
                expr.insert(key.into(), round(cents).into());
            }
        }
        if note.glide_from_midi.is_some() && note.glide_s > 0.0 {
            expr.insert("glide_ms".into(), tidy(note.glide_s * 1000.0).into());
        }
        Self {
            start_s: note.onset_s,
            end_s: note.release_s,
            pitch: note.pitch_midi.round().clamp(0.0, 127.0) as u8,
            velocity: round(note.velocity),
            lyric: lyric.to_owned(),
            slur: note.slur,
            phonemes,
            expr: expr.into(),
        }
    }
}

/// A phrase awaiting synthesis.
pub(crate) struct Pending<'a> {
    pub(crate) index: usize,
    pub(crate) request: &'a VocalSynthRequest,
    pub(crate) output_path: &'a Path,
}

/// `None` when nothing is pending.
pub(crate) fn payload<'a>(
    pending: &[Pending<'a>],
    backend: &'a str,
    report_progress: bool,
) -> Option<WorkerPayload<'a>> {
    let phrases = pending
        .iter()
        .map(|p| {
            let request = p.request;
            WorkerPhrase {
                id: &request.request_digest,
                output_path: p.output_path.to_string_lossy().into_owned(),
                track: &request.voice_id,
                phrase_index: p.index,
                prompt: request.prompt_wav.as_deref().map(|prompt| {
                    std::path::absolute(prompt)
                        .map_or_else(|_| prompt.to_owned(), |p| p.to_string_lossy().into_owned())
                }),
                prompt_text: request.prompt_text.as_deref(),
                control: request.control_mode.as_deref(),
                cfg: request.cfg,
                steps: request.steps,
                seed: request.seed,
                take: request.notes.iter().find_map(|note| note.take),
                pad_lead_s: PHRASE_PAD_LEAD_S,
                pad_tail_s: PHRASE_PAD_TAIL_S,
                duration_s: tidy(request.total_frames as f64 / f64::from(request.sample_rate)),
                options: serde_json::Map::new(),
                notes: request
                    .note_selections()
                    .map(|(note, selection)| WorkerNote::new(note, selection))
                    .collect(),
            }
        })
        .collect();
    Some(WorkerPayload {
        request: pending.first()?.request,
        protocol: WORKER_PROTOCOL_VERSION,
        return_alignment: true,
        report_progress,
        backend,
        phrases,
    })
}
