#!/usr/bin/env python3
"""Optional offline SoulX-Singer adapter, derived from mz_vocal_worker.

Accept track requests and v2/v3 batches; always answer in v3. BMZ supplies
resolved, content-keyed profiles. Direct callers can use their configured
voices and existing models without writing into the old singer cache.
"""
from __future__ import annotations

import argparse
import fcntl
import gc
import hashlib
import json
import math
import os
import re
import stat
import sys
import tempfile
import time
import wave
from math import gcd
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

# Parsing requests and returning a silent empty track need no model stack.
try:
    import numpy as np
except ImportError:
    np = None

try:
    import soundfile as sf
except ImportError:
    sf = None  # type: ignore[assignment]

try:
    from scipy.signal import resample_poly
except ImportError:
    resample_poly = None  # type: ignore[assignment]


def _setting(name: str) -> str:
    return os.environ.get("BMZ_" + name, "").strip() or os.environ.get("MZ_" + name, "").strip()


def _xdg(name: str) -> Path:
    value = Path(os.environ.get(f"XDG_{name.upper()}_HOME", ""))
    return value if value.is_absolute() else Path.home() / ("." + name)


def _model_root() -> Path:
    configured = _setting("SOULX_DIR")
    if configured:
        return Path(configured).expanduser().resolve()
    roots = [_xdg("cache") / ns / "SoulX-Singer" for ns in ("bmz/vocals", "mz/vocals", "muz-vocals")]
    return next((p for p in roots if p.is_dir()), roots[0])


SOULX_DIR = _model_root()
PROTOCOL_VERSION = 3
SOULX_SR = 24000
SOULX_HOP = 480
FRAME_S = SOULX_HOP / SOULX_SR

# Phrase timeline constants
GAP_ABSORB_S = 0.015       # gaps this short always join the previous note
LEGATO_JOIN_MAX_S = 0.25   # upper bound for legato_join_ms
MIN_NOTE_S = 0.04
SP_RESET_S = 0.08          # an <SP> at least this long ends a legato line
DEFAULT_PAD_LEAD_S = 0.30
DEFAULT_PAD_TAIL_S = 0.35

# Melody-control F0 gestures (SoulX quantizes F0 to 20-cent bins)
VIBRATO_MIN_S = 0.55
DEFAULT_VIBRATO = {
    "rate_hz": 5.4,
    "depth_cents": 32.0,
    "delay_ms": 240.0,
    "ramp_ms": 250.0,
    "taper_ms": 140.0,
    "min_ms": VIBRATO_MIN_S * 1000.0,
}
DEFAULT_GLIDE_MS = 65.0
DEFAULT_SCOOP_MS = 90.0
DEFAULT_FALL_MS = 120.0

# Within-phrase velocity contour
VEL_CONTOUR_MAX_DB = 6.0
VEL_CONTOUR_SPAN = 0.15

# Score-mode pitch centering, outlier-seed retry, and trailing <SP> tail trim
DEFAULT_PSOLA_STRENGTH = 0.88
DEFAULT_RETRY_P90_CENTS = 28.0
DEFAULT_MAX_SEED_ATTEMPTS = 3
# Seed distance between two takes, clear of the phrase and retry offsets.
TAKE_SEED_STEP = 100_003
DEFAULT_TAIL_HOLD_S = 0.11
DEFAULT_TAIL_FADE_S = 0.09

VOWEL_PREFIXES = (
    "AA", "AE", "AH", "AO", "AW", "AY", "EH", "ER", "EY",
    "IH", "IY", "OW", "OY", "UH", "UW",
)
UNVOICED_CONSONANTS = {"K", "T", "P", "S", "SH", "F", "TH", "CH", "HH"}
VALID_ONSET_CLUSTERS = {
    ("P", "R"), ("P", "L"), ("B", "R"), ("B", "L"), ("T", "R"), ("D", "R"),
    ("K", "R"), ("K", "L"), ("K", "W"), ("G", "R"), ("G", "L"), ("F", "R"),
    ("F", "L"), ("TH", "R"), ("SH", "R"), ("S", "P"), ("S", "T"), ("S", "K"),
    ("S", "M"), ("S", "N"), ("S", "L"), ("S", "W"), ("S", "P", "R"),
    ("S", "T", "R"), ("S", "K", "R"), ("S", "P", "L"),
}

_G2P = None


def log(msg: str) -> None:
    print(f"[bmz-soulx] {msg}", file=sys.stderr, flush=True)


def get_g2p():
    global _G2P
    if _G2P is None:
        # g2p_en tries a network install at import when its data is absent.
        # Validate that the runtime was provisioned by the operator first.
        import nltk
        nltk.data.find("corpora/cmudict")
        nltk.data.find("taggers/averaged_perceptron_tagger")
        from g2p_en import G2p
        _G2P = G2p()
    return _G2P


def is_vowel(ph: str) -> bool:
    return any(ph.startswith(v) for v in VOWEL_PREFIXES)


def clean_word(text: str) -> str:
    return re.sub(r"[^a-zA-Z']", "", text).strip("'")


def g2p_word(word: str, valid_en: set[str]) -> List[str]:
    return _pronounce(word, valid_en)[0]


def _pronounce(word: str, valid_en: set[str]) -> Tuple[List[str], bool]:
    w = clean_word(word)
    if not w:
        return ["AA1"], True
    g2p = get_g2p()
    raw = [p for p in g2p(w) if p.strip() and re.match(r"^[A-Z]+[0-2]?$", p)]
    filtered = [p for p in raw if f"en_{p}" in valid_en]
    if not filtered:
        for p in raw:
            base = re.sub(r"[0-2]$", "", p)
            if f"en_{base}1" in valid_en:
                filtered.append(f"{base}1")
            elif f"en_{base}" in valid_en:
                filtered.append(base)
    return filtered or ["AA1"], not filtered


def split_word_phonemes_to_syllables(phones: List[str], n_syl: int) -> Optional[List[List[str]]]:
    """Split a word's ARPAbet sequence across `n_syl` syllables by vowel nuclei
    using English maximal onset."""
    vowel_idxs = [i for i, p in enumerate(phones) if is_vowel(p)]
    if len(vowel_idxs) != n_syl:
        return None
    if n_syl == 1:
        return [phones]

    cuts = [0]
    for s in range(n_syl - 1):
        v0 = vowel_idxs[s]
        v1 = vowel_idxs[s + 1]
        cons = phones[v0 + 1 : v1]
        if len(cons) <= 1:
            cut = v0 + 1
        elif len(cons) == 2:
            cut = v0 + 1 if tuple(cons) in VALID_ONSET_CLUSTERS else v0 + 2
        else:
            if tuple(cons[-3:]) in VALID_ONSET_CLUSTERS:
                cut = v1 - 3
            elif tuple(cons[-2:]) in VALID_ONSET_CLUSTERS:
                cut = v1 - 2
            else:
                cut = v1 - 1
        cuts.append(cut)
    cuts.append(len(phones))
    return [phones[cuts[i] : cuts[i + 1]] for i in range(n_syl)]


def _override(text: str | Sequence[str], valid_en: set[str]) -> tuple[List[str], bool]:
    """Resolve explicit ARPAbet overrides token by token against SoulX's phone set."""
    tokens = list(text) if isinstance(text, (list, tuple)) else re.split(r"[\s\-]+", str(text))
    out: List[str] = []
    for raw in tokens:
        p = str(raw).strip().upper()
        if not p:
            continue
        base = re.sub(r"[0-9]$", "", p)
        if p[-1] in "012" and base in VOWEL_PREFIXES and f"en_{p}" not in valid_en:
            raise ValueError(f"ARPAbet vowel '{p}' with explicit stress is unavailable in the voice phone set")
        for cand in (p, f"{p}1", base, f"{base}1"):
            if f"en_{cand}" in valid_en:
                out.append(cand)
                break
        else:
            log(f"unknown phoneme '{raw}' dropped")
    return out or ["AA1"], not out


def resolve_override_phonemes(text: str | Sequence[str], valid_en: set[str]) -> List[str]:
    return _override(text, valid_en)[0]


def resolve_phrase_phonemes(
    notes: List[Dict[str, Any]], valid_en: set[str], defaults: Optional[set[int]] = None
) -> List[List[str]]:
    """Convert note lyrics/phones into per-note ARPAbet lists, joining hyphenated
    multi-syllable words for whole-word CMUdict accuracy and shifting trailing
    coda consonants onto the final note of slurred melismas."""
    def pronounce(word: str, index: int) -> List[str]:
        phones, fallback = _pronounce(word, valid_en)
        if fallback and defaults is not None:
            defaults.add(index)
        return phones

    def override(index: int) -> List[str]:
        supplied = notes[index].get("phonemes") or notes[index].get("phones")
        chosen, fallback = _override(supplied, valid_en)
        if defaults is not None and fallback:
            defaults.add(index)
        return chosen

    n = len(notes)
    result: List[Optional[List[str]]] = [None] * n
    explicit_slur: List[bool] = [False] * n
    i = 0
    while i < n:
        note = notes[i]
        if note.get("slur"):
            if note.get("phonemes") or note.get("phones"):
                result[i] = override(i)
                explicit_slur[i] = True
            else:
                prev = result[i - 1] if i > 0 and result[i - 1] else ["AA1"]
                vowels = [p for p in prev if is_vowel(p)]
                result[i] = vowels[-1:] if vowels else prev
            i += 1
            continue

        if note.get("phonemes") or note.get("phones"):
            result[i] = override(i)
            i += 1
            continue

        lyric = str(note.get("lyric", "")).strip()
        if lyric.endswith("-"):
            syl_indices = [i]
            j = i + 1
            while j < n:
                if notes[j].get("slur"):
                    j += 1
                    continue
                if notes[j].get("phonemes") or notes[j].get("phones"):
                    break
                next_lyr = str(notes[j].get("lyric", "")).strip()
                syl_indices.append(j)
                if not next_lyr.endswith("-"):
                    break
                j += 1

            joined = "".join(
                clean_word(str(notes[k].get("lyric", "")).strip("-"))
                for k in syl_indices
            )
            word_phones = g2p_word(joined, valid_en)
            split_res = split_word_phonemes_to_syllables(word_phones, len(syl_indices))
            if split_res is not None:
                for k, sp in zip(syl_indices, split_res):
                    result[k] = sp
            else:
                for k in syl_indices:
                    result[k] = pronounce(str(notes[k].get("lyric", "")).strip("-"), k)
            for k in range(i, syl_indices[-1] + 1):
                if result[k] is None:
                    prev = result[k - 1] if k > 0 and result[k - 1] else ["AA1"]
                    vowels = [p for p in prev if is_vowel(p)]
                    result[k] = vowels[-1:] if vowels else prev
            i = syl_indices[-1] + 1
            continue

        result[i] = pronounce(lyric, i)
        i += 1

    resolved = [r or ["AA1"] for r in result]

    # Automatic melisma coda-shift: when a syllable is extended by one or more
    # slurred notes without explicit per-slur phoneme overrides, sustain the open
    # vowel across the initial and interior notes and move trailing coda
    # consonants onto the final slurred note.
    k = 0
    while k < n:
        if not notes[k].get("slur") and k + 1 < n and notes[k + 1].get("slur"):
            end = k + 1
            while end + 1 < n and notes[end + 1].get("slur"):
                end += 1
            if not any(explicit_slur[s_idx] for s_idx in range(k + 1, end + 1)):
                base_ph = list(resolved[k])
                v_idxs = [vi for vi, p in enumerate(base_ph) if is_vowel(p)]
                if v_idxs and v_idxs[-1] < len(base_ph) - 1:
                    last_v = v_idxs[-1]
                    coda = base_ph[last_v + 1 :]
                    resolved[k] = base_ph[: last_v + 1]
                    for s_idx in range(k + 1, end):
                        resolved[s_idx] = [base_ph[last_v]]
                    resolved[end] = [base_ph[last_v]] + coda
            k = end + 1
        else:
            k += 1

    return resolved


def note_expr(note: Dict[str, Any]) -> Dict[str, Any]:
    expr = note.get("expr")
    return expr if isinstance(expr, dict) else {}


def num(value: Any, default: Optional[float] = None) -> Optional[float]:
    if isinstance(value, bool) or value is None:
        return default
    try:
        f = float(value)
    except (TypeError, ValueError):
        return default
    return f if math.isfinite(f) else default


def midi_hz(midi: Any) -> np.ndarray:
    return 440.0 * np.power(2.0, (np.asarray(midi, dtype=np.float64) - 69.0) / 12.0)


# ----------------------------------------------------------------------------
# Voice Prompt Resolution & Metadata
# ----------------------------------------------------------------------------


def _voice_profile(voice: str) -> dict:
    paths = []
    if config := _setting("VOCAL_CONFIG"):
        paths.append(Path(config).expanduser())
    roots = []
    if root := _setting("PIECE_ROOT"):
        roots.append(Path(root).expanduser())
    roots.extend(_xdg("config") / ns for ns in ("bmz", "mz"))
    paths.extend(root / name for root in roots for name in ("vocals.json", "voices.json"))
    for path in dict.fromkeys(paths):
        if not path.is_file():
            continue
        doc = json.loads(path.read_text(encoding="utf-8"))
        if not isinstance(doc, dict):
            continue
        voices = doc.get("voices")
        if isinstance(voices, dict) and voice in voices:
            row = voices[voice]
        elif voice not in {"backends", "default_backend", "default_prompt_dir", "voices"}:
            row = doc.get(voice)
        else:
            continue
        if isinstance(row, str):
            row = {"prompt_wav": row}
        if not isinstance(row, dict):
            continue
        dirs = [path.parent]
        if default := doc.get("default_prompt_dir"):
            dirs.insert(0, path.parent / Path(default).expanduser())
        profile = dict(row)
        for field, alias in (("prompt_wav", "prompt"), ("prompt_meta", "meta")):
            if raw := row.get(field) or row.get(alias):
                source = Path(raw).expanduser()
                candidates = [d / source for d in dirs]
                profile[field] = str(next((p for p in candidates if p.is_file()), candidates[0]))
        if not profile.get("prompt_wav"):
            raise ValueError("voice profile requires prompt_wav")
        profile["prompt_text"] = row.get("prompt_text") or row.get("text") or "ah"
        return profile
    return {}


def _resolve_phrase_prompt(p: dict, req: dict):
    voice = str(p.get("track") or p.get("voice") or p.get("voice_id")
                or req.get("voice_id") or req.get("track") or req.get("voice") or "default")
    # The flattened top level describes only the first pending phrase. Never
    # re-read private options or inherit its prompt for a resolved BMZ batch.
    resolved = req.get("resolved_profiles") and bool(p)
    owner = req.get("voice_id") or req.get("track") or req.get("voice") or voice
    defaults = {} if resolved or owner != voice else req
    profile = (p.get("options") or {}) if resolved else _voice_profile(voice)
    raw = p.get("prompt") or p.get("prompt_wav") or defaults.get("prompt_wav") or defaults.get("prompt")
    text = p.get("prompt_text") or p.get("text") or defaults.get("prompt_text")
    meta = p.get("prompt_meta") or defaults.get("prompt_meta")
    if raw:
        path = Path(raw).expanduser()
    elif profile.get("prompt_wav") and not resolved:
        path = Path(profile["prompt_wav"])
        text = text or profile["prompt_text"]
    else:
        path = None
    if not resolved:
        configured = _setting("VOCAL_PROMPTS_DIR")
        dirs = ([Path(configured).expanduser()] if configured else
                [_xdg("config") / ns / "voices" for ns in ("bmz", "mz")])
        if path is not None and not path.is_absolute():
            path = next((d / path for d in dirs if (d / path).is_file()), path)
        if path is None and "/" not in voice:
            path = next((d / (voice + ext) for d in dirs for ext in (".wav", ".flac")
                         if (d / (voice + ext)).is_file()), None)
        if not meta and path is not None and str(path) == profile.get("prompt_wav"):
            meta = profile.get("prompt_meta")
    if path is None or not path.is_file():
        raise FileNotFoundError("SoulX requires a readable voice prompt")
    sidecar = prompt_meta_path(str(path), meta) if meta or not resolved else None
    return voice, str(path), text or "ah", sidecar, profile


def _read_wav(path: str) -> Tuple[np.ndarray, int]:
    if sf is not None:
        y, sr = sf.read(path, dtype="float32")
        return np.asarray(y, dtype=np.float32), int(sr)
    with wave.open(path, "rb") as wf:
        sr = wf.getframerate()
        n_channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        raw = wf.readframes(wf.getnframes())
    if sampwidth == 1:
        arr = (np.frombuffer(raw, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    elif sampwidth == 2:
        arr = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    elif sampwidth == 3:
        b = np.frombuffer(raw, dtype=np.uint8).reshape(-1, 3)
        vals = (
            b[:, 0].astype(np.int32)
            | (b[:, 1].astype(np.int32) << 8)
            | (b[:, 2].astype(np.int32) << 16)
        )
        vals = np.where(vals & 0x800000, vals - 0x1000000, vals)
        arr = vals.astype(np.float32) / float(1 << 23)
    elif sampwidth == 4:
        arr = np.frombuffer(raw, dtype=np.int32).astype(np.float32) / float(1 << 31)
    else:
        raise ValueError(f"unsupported WAV sample width: {sampwidth}")
    if n_channels > 1:
        arr = arr.reshape(-1, n_channels)
    return arr, sr


def _write_wav(path: str, data: np.ndarray, sr: int) -> None:
    arr = np.asarray(data, dtype=np.float32)
    if sf is not None:
        sf.write(path, arr, sr, subtype="PCM_24")
        return
    clipped = np.clip(arr, -1.0, 1.0)
    pcm16 = np.round(clipped * 32767.0).astype(np.int16)
    with wave.open(path, "wb") as wf:
        wf.setnchannels(1 if pcm16.ndim == 1 else pcm16.shape[1])
        wf.setsampwidth(2)
        wf.setframerate(int(sr))
        wf.writeframes(pcm16.tobytes())


def _resample_audio(y: np.ndarray, src_sr: int, dst_sr: int) -> np.ndarray:
    arr = np.asarray(y, dtype=np.float32)
    if src_sr == dst_sr or len(arr) == 0:
        return arr
    if resample_poly is not None:
        g = gcd(dst_sr, src_sr)
        return np.asarray(resample_poly(arr, dst_sr // g, src_sr // g), dtype=np.float32)
    out_len = max(1, int(round(len(arr) * (dst_sr / float(src_sr)))))
    x_old = np.linspace(0.0, 1.0, len(arr), endpoint=False)
    x_new = np.linspace(0.0, 1.0, out_len, endpoint=False)
    return np.interp(x_new, x_old, arr).astype(np.float32)


def _import_parselmouth():
    try:
        import parselmouth
        from parselmouth.praat import call
        return parselmouth, call
    except ImportError:
        return None, None


def load_wav24(path: str) -> np.ndarray:
    y, sr = _read_wav(path)
    if y.ndim > 1:
        y = y.mean(axis=1)
    if sr != SOULX_SR:
        y = _resample_audio(y, sr, SOULX_SR)
    return np.asarray(y, dtype=np.float32)


def prompt_f0(y: np.ndarray, pitch_floor: float = 75.0) -> np.ndarray:
    """Praat F0 of a 24 kHz prompt, one value per SoulX frame (0 = unvoiced)."""
    n_frames = int(len(y) / SOULX_HOP)
    parselmouth, _ = _import_parselmouth()
    if parselmouth is None:
        return np.zeros(n_frames, dtype=np.float32)

    snd = parselmouth.Sound(y.astype(np.float64), sampling_frequency=SOULX_SR)
    pitch = snd.to_pitch(time_step=FRAME_S, pitch_floor=pitch_floor, pitch_ceiling=900.0)
    f0 = np.zeros(n_frames, dtype=np.float32)
    for idx in range(n_frames):
        val = pitch.get_value_at_time((idx + 0.5) * FRAME_S)
        if val is not None and not np.isnan(val) and val > 0:
            f0[idx] = float(val)
    return f0


def prompt_meta_path(prompt_wav: str, prompt_meta: Optional[str]) -> Optional[str]:
    if prompt_meta:
        expanded = str(Path(prompt_meta).expanduser())
        if not os.path.isfile(expanded):
            raise FileNotFoundError(f"missing prompt metadata '{prompt_meta}'")
        return expanded
    sibling = Path(prompt_wav).expanduser().with_suffix(".meta.json")
    return str(sibling) if sibling.is_file() else None


def load_prompt_meta(path: str, prompt_wav: str) -> Dict[str, Any]:
    with open(path, "r", encoding="utf-8") as f:
        data = json.load(f)
    if isinstance(data, list):
        if len(data) != 1:
            raise ValueError(f"{path}: expected one prompt metadata entry, found {len(data)}")
        data = data[0]
    if isinstance(data, dict) and isinstance(data.get("meta"), dict):
        data = data["meta"]
    if not isinstance(data, dict):
        raise ValueError(f"{path}: prompt metadata must be a JSON object")
    meta = dict(data)
    if "phoneme" not in meta and "text" in meta:
        meta["phoneme"] = meta["text"]
    for key in ("duration", "phoneme", "note_pitch", "note_type", "f0", "text"):
        if isinstance(meta.get(key), list):
            meta[key] = " ".join(str(x) for x in meta[key])
    missing = [k for k in ("duration", "phoneme", "note_pitch", "note_type") if not meta.get(k)]
    if missing:
        raise ValueError(f"{path}: prompt metadata lacks {', '.join(missing)}")
    counts = {k: len(str(meta[k]).split()) for k in ("duration", "phoneme", "note_pitch", "note_type")}
    if len(set(counts.values())) != 1:
        raise ValueError(f"{path}: prompt metadata fields differ in length: {counts}")
    meta.setdefault("text", meta["phoneme"])
    meta.setdefault("index", Path(prompt_wav).stem)
    meta.setdefault("language", "English")
    if not meta.get("f0"):
        meta["f0"] = " ".join(f"{x:.1f}" for x in prompt_f0(load_wav24(prompt_wav)))
    if "time" not in meta:
        total = sum(float(x) for x in str(meta["duration"]).split())
        meta["time"] = [0, int(round(total * 1000))]
    return meta


def build_clean_prompt_meta(prompt_wav: str, prompt_text: Optional[str], valid_en: set[str]) -> Dict[str, Any]:
    """Build single-voiced-span prompt metadata to avoid vibrato micro-chopping."""
    y = load_wav24(prompt_wav)
    dur_s = len(y) / SOULX_SR
    f0 = prompt_f0(y)

    voiced = f0[f0 > 0]
    med_midi = int(round(69.0 + 12.0 * np.log2(float(np.median(voiced)) / 440.0))) if len(voiced) else 64

    nz = np.where(f0 > 0)[0]
    if len(nz):
        v_start = max(0.0, nz[0] * FRAME_S)
        v_end = min(dur_s, (nz[-1] + 1) * FRAME_S)
    else:
        v_start, v_end = 0.0, dur_s

    durs: List[float] = []
    phs: List[str] = []
    pitches: List[int] = []
    ntypes: List[int] = []

    if v_start > 0.04:
        durs.append(v_start)
        phs.append("<SP>")
        pitches.append(0)
        ntypes.append(1)

    phones = g2p_word(prompt_text or "ah", valid_en)
    durs.append(max(0.1, v_end - v_start))
    phs.append("en_" + "-".join(phones))
    pitches.append(med_midi)
    ntypes.append(2)

    tail = dur_s - v_end
    if tail > 0.04:
        durs.append(tail)
        phs.append("<SP>")
        pitches.append(0)
        ntypes.append(1)

    return {
        "index": Path(prompt_wav).stem,
        "language": "English",
        "time": [0, int(round(sum(durs) * 1000))],
        "duration": " ".join(f"{x:.4f}" for x in durs),
        "text": " ".join(phs),
        "phoneme": " ".join(phs),
        "note_pitch": " ".join(str(x) for x in pitches),
        "note_type": " ".join(str(x) for x in ntypes),
        "f0": " ".join(f"{x:.1f}" for x in f0),
    }


# ----------------------------------------------------------------------------
# Phrase Timeline & F0 Contour
# ----------------------------------------------------------------------------


class Entry:
    """One SoulX metadata entry: a note (2), a slur (3), or an `<SP>` (1)."""

    __slots__ = ("dur", "arpa", "midi", "ntype", "note")

    def __init__(
        self,
        dur: float,
        arpa: Optional[List[str]] = None,
        midi: int = 0,
        ntype: int = 1,
        note: Optional[int] = None,
    ) -> None:
        self.dur = dur
        self.arpa = list(arpa or [])
        self.midi = midi
        self.ntype = ntype
        self.note = note

    @property
    def is_sp(self) -> bool:
        return self.ntype == 1


def join_threshold_s(prev_note: Dict[str, Any], note: Dict[str, Any], options: Dict[str, Any]) -> float:
    a = num(note_expr(prev_note).get("legato_join_ms"))
    b = num(note_expr(note).get("legato_join_ms"))
    ms = min(a, b) if a is not None and b is not None else num(options.get("legato_join_ms"), 0.0)
    return min(LEGATO_JOIN_MAX_S, max(GAP_ABSORB_S, (ms or 0.0) / 1000.0))


def layout_phrase(
    notes: List[Dict[str, Any]],
    note_phones: List[List[str]],
    duration_s: float,
    pad_tail_s: float = DEFAULT_PAD_TAIL_S,
    options: Optional[Dict[str, Any]] = None,
) -> List[Entry]:
    opts = options or {}
    entries: List[Entry] = []
    cursor = 0.0
    for i, (note, arpa) in enumerate(zip(notes, note_phones)):
        start = float(note["start_s"])
        end = float(note["end_s"])
        onset_ms = num(note_expr(note).get("onset_ms"))
        if onset_ms is not None and onset_ms < 0 and start > cursor:
            start = max(cursor, start + onset_ms / 1000.0)
        if start < cursor and entries and not entries[-1].is_sp:
            prev = entries[-1]
            trim = min(cursor - start, max(0.0, prev.dur - MIN_NOTE_S))
            prev.dur -= trim
            cursor -= trim
        start = max(cursor, start)
        end = max(start + MIN_NOTE_S, end)
        gap = start - cursor
        if gap > 0:
            if entries and not entries[-1].is_sp and gap <= join_threshold_s(notes[i - 1], note, opts):
                entries[-1].dur += gap
            else:
                entries.append(Entry(gap))
        entries.append(Entry(end - start, list(arpa), int(round(float(note["pitch"]))), 3 if note.get("slur") else 2, i))
        cursor = end
    tail = max(max(0.20, float(pad_tail_s)), float(duration_s) - cursor)
    entries.append(Entry(tail))
    return entries


def note_spans(entries: Sequence[Entry]) -> List[Tuple[float, float]]:
    spans: List[Tuple[float, float]] = []
    t = 0.0
    for e in entries:
        if e.note is not None:
            spans.append((t, t + e.dur))
        t += e.dur
    return spans


def content_fingerprint(paths: Sequence[str], text: str = "") -> Optional[str]:
    """Hash file contents with fixed-size boundaries. Never export file names."""
    combined = hashlib.sha256(text.encode("utf-8"))
    for path in paths:
        digest = hashlib.sha256()
        try:
            with open(path, "rb") as stream:
                for block in iter(lambda: stream.read(1024 * 1024), b""):
                    digest.update(block)
        except OSError:
            return None
        combined.update(digest.digest())
    return combined.hexdigest()


def aligned_notes(
    notes: List[Dict[str, Any]], entries: Sequence[Entry], defaults: set[int]
) -> List[Dict[str, Any]]:
    """Record the model input after onset adjustment, joining and coda transfer."""
    rows = []
    syllable = -1
    spans = note_spans(entries)
    for entry in entries:
        i = entry.note
        if i is None:
            continue
        note = notes[i]
        override = bool(note.get("phonemes") or note.get("phones"))
        slur = bool(note.get("slur"))
        if not slur or syllable < 0:
            syllable += 1
        count = max(1, sum(is_vowel(p) for p in entry.arpa))
        groups = split_word_phonemes_to_syllables(entry.arpa, count) or [entry.arpa]
        owners = [syllable + offset for offset, group in enumerate(groups) for _ in group]
        syllable += len(groups) - 1
        start, end = spans[i]
        rows.append({
            "note": i, "start_us": round(start * 1e6), "end_us": round(end * 1e6),
            "phones": entry.arpa, "syllables": owners,
            "selection": "override" if override else "slur" if slur else "g2p",
            "default_vowel": i in defaults,
        })
    return rows


def format_durations(durs: Sequence[float]) -> str:
    out: List[str] = []
    acc = 0.0
    prev_b = 0.0
    for d in durs:
        acc += d
        b = round(acc, 4)
        out.append(f"{b - prev_b:.4f}")
        prev_b = b
    return " ".join(out)


def vibrato_params(spec: Any) -> Optional[Dict[str, float]]:
    params = dict(DEFAULT_VIBRATO)
    if spec is False:
        return None
    if spec is None or spec is True:
        return params
    if isinstance(spec, dict):
        for k, v in spec.items():
            f = num(v)
            if f is not None and k in params:
                params[k] = f
    else:
        f = num(spec)
        if f is None:
            return params
        params["depth_cents"] = f
    if params["depth_cents"] <= 0 or params["rate_hz"] <= 0:
        return None
    return params


def unvoiced_window(arpa: List[str], ntype: int, f_start: int, f_end: int) -> Tuple[int, int]:
    onset_uv = coda_uv = 0
    if ntype != 3 and arpa:
        for p in arpa:
            if p in UNVOICED_CONSONANTS:
                onset_uv += 2
            else:
                break
        for p in reversed(arpa):
            if p in UNVOICED_CONSONANTS:
                coda_uv += 2
            else:
                break
        max_uv = max(0, int((f_end - f_start) * 0.35))
        if onset_uv + coda_uv > max_uv:
            scale = max_uv / max(1, onset_uv + coda_uv)
            onset_uv = int(onset_uv * scale)
            coda_uv = int(coda_uv * scale)
    return onset_uv, coda_uv


def build_melody_f0(
    durs_s: Sequence[float],
    phs_raw: Sequence[List[str]],
    pitches: Sequence[int],
    ntypes: Sequence[int],
    exprs: Optional[Sequence[Optional[Dict[str, Any]]]] = None,
) -> np.ndarray:
    bounds = np.concatenate([[0.0], np.cumsum(np.asarray(durs_s, dtype=np.float64))])
    total_frames = max(1, int(bounds[-1] * SOULX_SR / SOULX_HOP))
    f0 = np.zeros(total_frames, dtype=np.float32)

    prev: Optional[Tuple[int, int, int]] = None
    for k, (dur, arpa, midi, ntype) in enumerate(zip(durs_s, phs_raw, pitches, ntypes)):
        f_start = int(round(bounds[k] / FRAME_S))
        f_end = min(total_frames, int(round(bounds[k + 1] / FRAME_S)))
        if ntype == 1 or midi <= 0:
            if dur >= SP_RESET_S:
                prev = None
            continue
        expr = (exprs[k] if exprs is not None and k < len(exprs) else None) or {}

        onset_uv, coda_uv = unvoiced_window(list(arpa), ntype, f_start, f_end)
        v_start = f_start + onset_uv
        v_end = f_end - coda_uv
        n_f = v_end - v_start
        legato = prev is not None and onset_uv == 0 and (prev[2] == 0 or ntype == 3)
        if n_f <= 0:
            prev = (midi, max(v_start, f_start), coda_uv)
            continue

        t = np.arange(n_f, dtype=np.float64) * FRAME_S
        v_dur = n_f * FRAME_S
        cents = np.zeros(n_f, dtype=np.float64)

        scoop_c = num(expr.get("scoop_cents"), 0.0) or 0.0
        if scoop_c:
            scoop_s = max(FRAME_S, (num(expr.get("scoop_ms"), DEFAULT_SCOOP_MS) or 0.0) / 1000.0)
            a = np.clip(t / scoop_s, 0.0, 1.0)
            cents += scoop_c * (0.5 + 0.5 * np.cos(np.pi * a))
        elif legato and prev[0] != midi:
            glide_s = max(FRAME_S, (num(expr.get("glide_ms"), DEFAULT_GLIDE_MS) or 0.0) / 1000.0)
            a = np.clip(t / glide_s, 0.0, 1.0)
            ease = 0.5 - 0.5 * np.cos(np.pi * a)
            cents += (prev[0] - midi) * 100.0 * (1.0 - ease)

        if legato and prev[1] < v_start:
            f0[prev[1] : v_start] = (
                f0[prev[1] - 1] if prev[1] > 0 and f0[prev[1] - 1] > 0 else midi_hz(prev[0])
            )

        vib = vibrato_params(expr.get("vibrato"))
        if vib is not None and dur >= vib["min_ms"] / 1000.0:
            delay = vib["delay_ms"] / 1000.0
            env = np.clip((t - delay) / max(FRAME_S, vib["ramp_ms"] / 1000.0), 0.0, 1.0)
            taper = np.clip((v_dur - t) / max(FRAME_S, vib["taper_ms"] / 1000.0), 0.0, 1.0)
            cents += vib["depth_cents"] * env * taper * np.sin(2.0 * np.pi * vib["rate_hz"] * (t - delay))

        fall_c = num(expr.get("fall_cents"), 0.0) or 0.0
        if fall_c:
            fall_s = min(v_dur, max(FRAME_S, (num(expr.get("fall_ms"), DEFAULT_FALL_MS) or 0.0) / 1000.0))
            a = np.clip((t - (t[-1] - fall_s)) / fall_s, 0.0, 1.0)
            cents += fall_c * (0.5 - 0.5 * np.cos(np.pi * a))

        f0[v_start:v_end] = midi_hz(midi + cents / 100.0)
        prev = (midi, v_end, coda_uv)

    return f0


def velocity_contour_db(notes: List[Dict[str, Any]], options: Dict[str, Any]) -> Optional[List[float]]:
    phrase_db = num(options.get("vel_contour_db"), 0.0) or 0.0
    depths = [
        min(VEL_CONTOUR_MAX_DB, max(0.0, num(note_expr(n).get("vel_contour_db"), phrase_db) or 0.0))
        for n in notes
    ]
    if not depths or max(depths) <= 0.0:
        return None
    vels = [num(n.get("velocity"), 0.8) or 0.0 for n in notes]
    mean = float(np.mean(vels))
    span = max(VEL_CONTOUR_SPAN, max(abs(v - mean) for v in vels))
    return [d * (v - mean) / span for d, v in zip(depths, vels)]


def apply_velocity_contour(
    wav: np.ndarray, sr: int, spans: Sequence[Tuple[float, float]], gains_db: Sequence[float]
) -> np.ndarray:
    if not spans:
        return wav
    pts = np.array([s + min(0.05, (e - s) / 2.0) for s, e in spans], dtype=np.float64)
    gains = np.asarray(gains_db, dtype=np.float64)
    t = np.arange(len(wav), dtype=np.float64) / sr
    k = np.clip(np.searchsorted(pts, t, side="right") - 1, 0, len(pts) - 1)
    k1 = np.minimum(k + 1, len(pts) - 1)
    width = pts[k1] - pts[k]
    x = np.clip((t - pts[k]) / np.where(width > 0, width, 1.0), 0.0, 1.0)
    w = np.where(width > 0, 0.5 - 0.5 * np.cos(np.pi * x), 0.0)
    g = gains[k] * (1.0 - w) + gains[k1] * w
    g[t <= pts[0]] = gains[0]
    g[t >= pts[-1]] = gains[-1]
    return (wav * np.power(10.0, g / 20.0)).astype(np.float32)


def clamp_mel2note(item: Dict[str, Any]) -> None:
    max_idx = int(item["phoneme"].shape[1]) - 1
    if max_idx >= 0 and "mel2note" in item:
        item["mel2note"] = item["mel2note"].clamp(0, max_idx)


def normalize_phrase_rms(wav: np.ndarray, target_db: float) -> np.ndarray:
    act = wav[np.abs(wav) > 0.008]
    if len(act) < 200:
        return wav
    cur_rms = float(np.sqrt(np.mean(act.astype(np.float64) ** 2)) + 1e-12)
    cur_db = 20.0 * np.log10(cur_rms)
    gain_db = np.clip(target_db - cur_db, -14.0, 14.0)
    out = wav * float(10.0 ** (gain_db / 20.0))
    peak = float(np.max(np.abs(out)) + 1e-12)
    if peak > 0.89:
        out = out * (0.89 / peak)
    return out.astype(np.float32)


def psola_pitch_center(
    wav: np.ndarray,
    sr: int,
    durs_s: Sequence[float],
    pitches: Sequence[int],
    ntypes: Sequence[int],
    strength: float = DEFAULT_PSOLA_STRENGTH,
) -> np.ndarray:
    """Gentle Praat PSOLA pitch-centering that corrects whole-note DC drift
    while preserving consonants, vibrato, and micro-prosody.

    Acts as a graceful no-op if `parselmouth` is unavailable or `strength <= 0`.
    """
    if strength <= 0.0 or len(wav) == 0:
        return np.asarray(wav, dtype=np.float32)
    parselmouth, call = _import_parselmouth()
    if parselmouth is None or call is None:
        return np.asarray(wav, dtype=np.float32)

    snd = parselmouth.Sound(np.asarray(wav, dtype=np.float64), sampling_frequency=sr)
    manip = call(snd, "To Manipulation", 0.01, 75.0, 900.0)
    pitch_tier = call(manip, "Extract pitch tier")
    n_pts = call(pitch_tier, "Get number of points")
    if n_pts == 0:
        return np.asarray(wav, dtype=np.float32)

    times = np.array([call(pitch_tier, "Get time from index", i + 1) for i in range(n_pts)])
    freqs = np.array([call(pitch_tier, "Get value at index", i + 1) for i in range(n_pts)])
    midis = 69.0 + 12.0 * np.log2(np.maximum(freqs, 50.0) / 440.0)
    new_midis = midis.copy()

    t_cur = 0.0
    for dur, target_m, ntype in zip(durs_s, pitches, ntypes):
        t0, t1 = t_cur, t_cur + dur
        t_cur = t1
        if ntype == 1 or target_m <= 0:
            continue
        idxs = np.where((times >= t0) & (times <= t1))[0]
        if len(idxs) < 3:
            continue
        core_mask = (times >= t0 + 0.15 * dur) & (times <= t1 - 0.10 * dur)
        core_m = midis[core_mask] if np.any(core_mask) else midis[idxs]
        valid_core = core_m[np.abs(core_m - target_m) < 4.0]
        if len(valid_core) == 0:
            continue
        note_err = float(np.median(valid_core)) - float(target_m)
        for k in idxs:
            if abs(midis[k] - target_m) >= 4.0:
                continue
            dt_in = times[k] - t0
            dt_out = t1 - times[k]
            w = min(1.0, dt_in / 0.04) * min(1.0, dt_out / 0.03)
            corrected = midis[k] - note_err * strength * w
            rem = corrected - target_m
            if abs(rem) > 0.35:
                corrected -= np.sign(rem) * (abs(rem) - 0.35) * 0.55 * w
            new_midis[k] = corrected

    new_freqs = 440.0 * np.power(2.0, (new_midis - 69.0) / 12.0)
    call(pitch_tier, "Remove points between", 0.0, float(len(wav) / sr) + 1.0)
    for t_val, f_val in zip(times, new_freqs):
        call(pitch_tier, "Add point", float(t_val), float(f_val))
    call([manip, pitch_tier], "Replace pitch tier")
    res = call(manip, "Get resynthesis (overlap-add)")
    out = res.values[0].astype(np.float32)
    if len(out) > len(wav):
        out = out[: len(wav)]
    elif len(out) < len(wav):
        out = np.pad(out, (0, len(wav) - len(out)))
    return out


def measure_p90_pitch_err_cents(
    wav24: np.ndarray,
    durs_s: Sequence[float],
    pitches: Sequence[int],
    ntypes: Sequence[int],
) -> Optional[float]:
    """Measure P90 per-note pitch error in cents via Praat F0.

    Returns `None` when `parselmouth` is unavailable so callers skip seed retries.
    """
    parselmouth, _ = _import_parselmouth()
    if parselmouth is None:
        return None
    f0 = prompt_f0(wav24, pitch_floor=65.0)
    errs: List[float] = []
    t_cur = 0.0
    for dur, midi, ntype in zip(durs_s, pitches, ntypes):
        t0, t1 = t_cur, t_cur + dur
        t_cur = t1
        if ntype == 1 or midi <= 0 or dur < 0.12:
            continue
        i0 = int(round((t0 + 0.18 * dur) / FRAME_S))
        i1 = min(len(f0), int(round((t1 - 0.12 * dur) / FRAME_S)))
        seg = f0[i0:i1]
        seg = seg[seg > 0]
        if len(seg):
            med_m = 69.0 + 12.0 * np.log2(float(np.median(seg)) / 440.0)
            errs.append(abs(med_m - midi) * 100.0)
    return float(np.percentile(errs, 90)) if errs else 0.0


def soft_tail_trim(
    wav24: np.ndarray,
    durs: Sequence[float],
    ntypes: Sequence[int],
    sr: int = SOULX_SR,
    hold_s: float = DEFAULT_TAIL_HOLD_S,
    fade_s: float = DEFAULT_TAIL_FADE_S,
) -> np.ndarray:
    """Apply a smooth raised-cosine fade across a trailing `<SP>` pad to suppress
    post-phrase breath/gasp artifacts while preserving natural release decay."""
    out = np.asarray(wav24, dtype=np.float32).copy()
    if ntypes and ntypes[-1] == 1 and durs[-1] > 0.12:
        last_end_s = float(sum(durs[:-1]))
        keep_idx = int(round((last_end_s + hold_s) * sr))
        fade_len = int(round(fade_s * sr))
        if keep_idx < len(out):
            end_fade = min(len(out), keep_idx + fade_len)
            n = end_fade - keep_idx
            if n > 1:
                ramp = 0.5 * (1.0 + np.cos(np.linspace(0.0, np.pi, n, dtype=np.float32)))
                out[keep_idx:end_fade] *= ramp
            if end_fade < len(out):
                out[end_fade:] = 0.0
    return out


def _release_cuda_cache(torch_mod: Any, device: str, collect_gc: bool = False) -> None:
    """Evict stale Python/CUDA allocations so 8 GB GPUs never fragment VRAM."""
    if collect_gc:
        gc.collect()
    if device == "cuda" and hasattr(torch_mod, "cuda") and hasattr(torch_mod.cuda, "empty_cache"):
        torch_mod.cuda.empty_cache()


def _track_note(n: dict, origin: float) -> dict:
    expr = {}
    if depth := n.get("vibrato_depth_cents"):
        expr["vibrato"] = dict(rate_hz=n.get("vibrato_rate_hz") or 5.4, depth_cents=depth,
                               delay_ms=1000 * float(n.get("vibrato_delay_s", 0.24)))
    if n.get("glide_s", 0) > 0:
        expr["glide_ms"] = 1000 * n["glide_s"]
    for field in ("scoop_cents", "fall_cents"):
        if n.get(field):
            expr[field] = n[field]
    return dict(start_s=n["onset_s"] - origin, end_s=n["release_s"] - origin, pitch=n["pitch_midi"],
                velocity=n.get("velocity", 1.0), lyric=n.get("lyric") or "", slur=bool(n.get("slur")),
                phones=n.get("phones") or None, expr=expr)


def _adapt_track(req: dict, stage: Path, digest: str):
    """Translate the original absolute-time request, retaining placement and tail."""
    rate = int(req.get("sample_rate", 48000))
    frames = max(1, int(req.get("total_frames", 0)))
    if not 1000 <= rate <= 384000 or frames > rate * 3600:
        raise ValueError("invalid track duration or sample rate")
    phrases, offsets = [], []
    batch = dict(protocol=PROTOCOL_VERSION, backend="soulx", sample_rate=rate, phrases=phrases,
                 resolved_profiles=True, report_progress=req.get("report_progress", False))
    notes = sorted(req.get("notes") or [], key=lambda n: n["onset_s"])
    if not notes:
        return batch, offsets, frames
    voice, prompt, text, meta, profile = _resolve_phrase_prompt({}, req)
    gap = req.get("phrase_gap_s")
    # The original unbatched adapter's default is 600 ms. BMZ's canonical
    # v3 runner already divides at 500 ms and never enters this path.
    gap = float(gap if gap is not None else 0.60)
    seed = req.get("seed") if req.get("seed") is not None else profile.get("seed", 42)
    options = dict(profile)
    options.setdefault("vel_contour_db", 3.0)
    i = 0
    while i < len(notes):
        first = notes[i]["onset_s"]
        end = notes[i]["release_s"]
        joined = str(notes[i].get("lyric") or "").rstrip().endswith("-")
        j = i + 1
        while j < len(notes):
            n = notes[j]
            if not n.get("slur"):
                if not joined and n["onset_s"] - end >= gap - 1e-9:
                    break
                joined = str(n.get("lyric") or "").rstrip().endswith("-")
            end = max(end, n["release_s"])
            j += 1
        index = len(phrases)
        lead = min(first, DEFAULT_PAD_LEAD_S)
        origin = first - lead
        group = notes[i:j]
        duration = end - origin + DEFAULT_PAD_TAIL_S
        frames = max(frames, math.ceil((origin + duration) * rate))
        if frames > rate * 3610:
            raise ValueError("track exceeds one hour plus padding")
        phrases.append(dict(
            id=f"{digest}-p{index}", output_path=str(stage / f"{index}.wav"), track=voice,
            phrase_index=index, prompt=prompt, prompt_text=text, prompt_meta=meta,
            control=req.get("control_mode") or profile.get("control") or profile.get("control_mode") or "score",
            cfg=req.get("cfg") if req.get("cfg") is not None else profile.get("cfg", 3.5),
            steps=req.get("steps") if req.get("steps") is not None else profile.get("steps", 40),
            seed=int(seed) + index, take=next((n["take"] for n in group if n.get("take") is not None), None),
            pad_lead_s=lead, pad_tail_s=DEFAULT_PAD_TAIL_S, duration_s=duration,
            options=options, notes=[_track_note(n, origin) for n in group]))
        offsets.append(round(origin * rate))
        i = j
    return batch, offsets, frames


def _stitch(batch: dict, offsets: list, frames: int, path: Path) -> None:
    rate = batch["sample_rate"]
    if not offsets:
        with wave.open(str(path), "wb") as out:
            out.setparams((1, 2, rate, 0, "NONE", "not compressed"))
            silence = bytes(min(65536, frames) * 2)
            while frames > 0:
                out.writeframesraw(silence[:2 * frames])
                frames -= len(silence) // 2
        return
    mix = np.zeros(frames, dtype=np.float32)
    for p, start in zip(batch["phrases"], offsets):
        audio, sr = _read_wav(p["output_path"])
        if audio.ndim > 1:
            audio = audio.mean(axis=1)
        if sr != rate:
            audio = _resample_audio(audio, sr, rate)
        count = min(len(audio), frames - start)
        if count > 0:
            mix[start:start + count] += audio[:count]
    _write_wav(str(path), mix, rate)


def _render_track(req: dict) -> Path:
    digest = str(req.get("request_digest") or hashlib.sha256(json.dumps(req, sort_keys=True).encode()).hexdigest()[:24])
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,128}", digest):
        raise ValueError("invalid track request digest")
    base = os.environ.get("BMZ_VOCAL_CACHE_DIR", "").strip()
    cache = Path(base).expanduser() if base else _xdg("cache") / "bmz" / "vocals" / "standalone"
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    output = cache / f"{digest}.wav"
    with tempfile.TemporaryDirectory(dir=cache) as tmp:
        stage = Path(tmp)
        batch, offsets, frames = _adapt_track(req, stage, digest)
        if offsets:
            run_soulx(batch)
        _stitch(batch, offsets, frames, stage / "track.wav")
        os.replace(stage / "track.wav", output)
    return output


def run_soulx(
    req: Dict[str, Any], alignments: Optional[Dict[str, Any]] = None
) -> List[str]:
    if not req["phrases"]:
        return []
    # Resolve every required asset before taking the GPU or loading weights.
    prompts = [_resolve_phrase_prompt(p, req) for p in req["phrases"]]
    # Interoperate with standalone Rust workers, which do not participate
    # in BMZ's process-wide lease. Do not truncate or follow a shared link.
    path = Path(tempfile.gettempdir()) / "mz-vocal-gpu.lock"
    flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags, 0o600), "r+b") as lease:
        st = os.fstat(lease.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.getuid() or st.st_nlink != 1:
            raise PermissionError("unsafe singer GPU lock")
        fcntl.flock(lease, fcntl.LOCK_EX)
        return _run_locked(req, prompts, alignments)


def _run_locked(req: dict, prompts: list, alignments: Optional[dict]) -> List[str]:
    import torch

    t0 = time.time()
    sys.path.insert(0, str(SOULX_DIR))
    from soulxsinger.utils.file_utils import load_config
    from soulxsinger.utils.data_processor import DataProcessor
    from cli.inference import build_model

    device = "cuda" if torch.cuda.is_available() else "cpu"
    use_fp16 = device == "cuda"
    config_path = str(SOULX_DIR / "soulxsinger/config/soulxsinger.yaml")
    model_path = str(SOULX_DIR / "pretrained_models/SoulX-Singer/model.pt")
    phoneset_path = str(SOULX_DIR / "soulxsinger/utils/phoneme/phone_set.json")

    with open(phoneset_path, "r", encoding="utf-8") as f:
        phoneset = json.load(f)
    valid_en = {p for p in phoneset if p.startswith("en_")}

    log(f"loading SoulX-Singer on {device} (fp16={use_fp16})...")
    old_stdout = sys.stdout
    sys.stdout = sys.stderr
    try:
        config = load_config(config_path)
        model = build_model(model_path, config, device=device, use_fp16=use_fp16)
        dp = DataProcessor(
            hop_size=config.audio.hop_size,
            sample_rate=config.audio.sample_rate,
            phoneset_path=phoneset_path,
            device=device,
        )
    finally:
        sys.stdout = old_stdout

    log(f"model loaded in {time.time() - t0:.1f}s")

    out_sr = int(req.get("sample_rate", 48000))
    phrases = req["phrases"]
    active_prompt_key: Optional[Tuple[str, str, str]] = None
    active_prompt: Optional[Dict[str, Any]] = None
    rendered: List[str] = []

    def finish_phrase(phrase_id: str) -> None:
        rendered.append(phrase_id)
        if req.get("report_progress"):
            respond({"phrase_done": phrase_id})

    model_digest = None
    prompt_digest = None
    if alignments is not None:
        model_digest = content_fingerprint([model_path, config_path, phoneset_path])

    try:
        for idx, p in enumerate(phrases):
            tp0 = time.time()
            phrase_id = str(p.get("id") or f"phrase-{idx}")
            phrase_index = int(p.get("phrase_index", idx))
            voice_id, prompt_wav, prompt_text, meta_path, voice_cfg = prompts[idx]

            cache_key = (prompt_wav, prompt_text, meta_path or "")
            if cache_key != active_prompt_key:
                # 8 GB GPU VRAM hygiene: evict the previous encoded prompt before
                # allocating the next prompt's CUDA tensors.
                if active_prompt is not None:
                    if isinstance(active_prompt, dict):
                        active_prompt.clear()
                    active_prompt = None
                    active_prompt_key = None
                    _release_cuda_cache(torch, device, collect_gc=True)
                if meta_path:
                    log(f"encoding prompt {Path(prompt_wav).name} (metadata {Path(meta_path).name})")
                    p_meta = load_prompt_meta(meta_path, prompt_wav)
                else:
                    log(f"encoding prompt {Path(prompt_wav).name} (text='{prompt_text}')")
                    p_meta = build_clean_prompt_meta(prompt_wav, prompt_text, valid_en)
                p_item = dp.process(p_meta, prompt_wav)
                clamp_mel2note(p_item)
                active_prompt = p_item
                active_prompt_key = cache_key
                if alignments is not None:
                    files = [prompt_wav, meta_path] if meta_path else [prompt_wav]
                    prompt_digest = content_fingerprint(files, prompt_text or "")

            notes = p.get("notes") or []
            if not notes:
                n_samp = max(1, int(round(float(p["duration_s"]) * out_sr)))
                out_dir = os.path.dirname(p["output_path"])
                if out_dir:
                    os.makedirs(out_dir, exist_ok=True)
                _write_wav(p["output_path"], np.zeros(n_samp, dtype=np.float32), out_sr)
                finish_phrase(phrase_id)
                continue

            defaults: set[int] = set()
            note_phones = resolve_phrase_phonemes(notes, valid_en, defaults)
            opts = dict(p.get("options") or {})
            if "vel_contour_db" not in opts and voice_cfg.get("vel_contour_db") is not None:
                opts["vel_contour_db"] = voice_cfg["vel_contour_db"]

            entries = layout_phrase(
                notes,
                note_phones,
                float(p["duration_s"]),
                float(p.get("pad_tail_s", DEFAULT_PAD_TAIL_S)),
                opts,
            )
            durs_f = [e.dur for e in entries]
            phs_str = ["<SP>" if e.is_sp else "en_" + "-".join(e.arpa) for e in entries]
            pitches = [e.midi for e in entries]
            ntypes = [e.ntype for e in entries]
            exprs = [note_expr(notes[e.note]) if e.note is not None else None for e in entries]

            control = str(
                p.get("control")
                or (None if req.get("resolved_profiles") else req.get("control_mode"))
                or voice_cfg.get("control")
                or voice_cfg.get("control_mode")
                or "score"
            )
            fallback = None
            if control not in ("score", "melody"):
                fallback = "unknown_control"
                log(f"unknown control mode '{control}'; falling back to 'score'")
                control = "score"
            cfg_val = float(
                p["cfg"]
                if p.get("cfg") is not None
                else (voice_cfg["cfg"] if voice_cfg.get("cfg") is not None else 3.5)
            )
            n_steps = int(
                p["steps"]
                if p.get("steps") is not None
                else (voice_cfg["steps"] if voice_cfg.get("steps") is not None else 40)
            )
            base_seed = int(
                p["seed"]
                if p.get("seed") is not None
                else (voice_cfg["seed"] if voice_cfg.get("seed") is not None else 42)
            )
            base_seed += int(p.get("take") or 0) * TAKE_SEED_STEP

            def _build_target_item(mode: str) -> Dict[str, Any]:
                if mode == "score":
                    total_frames = max(1, int(sum(durs_f) * SOULX_SR / SOULX_HOP))
                    f0_str = " ".join(["0.0"] * total_frames)
                else:
                    f0_arr = build_melody_f0(durs_f, [e.arpa for e in entries], pitches, ntypes, exprs)
                    f0_str = " ".join(f"{x:.1f}" for x in f0_arr)
                target_meta = {
                    "index": phrase_id,
                    "language": "English",
                    "time": [0, int(round(sum(durs_f) * 1000))],
                    "duration": format_durations(durs_f),
                    "text": " ".join(phs_str),
                    "phoneme": " ".join(phs_str),
                    "note_pitch": " ".join(str(x) for x in pitches),
                    "note_type": " ".join(str(x) for x in ntypes),
                    "f0": f0_str,
                }
                item = dp.process(target_meta, None)
                clamp_mel2note(item)
                return item

            infer_target = _build_target_item(control)

            if opts.get("psola") is False:
                psola_strength = 0.0
            elif opts.get("psola_strength") is not None:
                psola_strength = float(opts["psola_strength"])
            elif p.get("psola_strength") is not None:
                psola_strength = float(p["psola_strength"])
            elif voice_cfg.get("psola_strength") is not None:
                psola_strength = float(voice_cfg["psola_strength"])
            else:
                psola_strength = DEFAULT_PSOLA_STRENGTH if control == "score" else 0.0

            if opts.get("seed_retry") is False:
                max_attempts = 1
            elif opts.get("max_seed_attempts") is not None:
                max_attempts = max(1, int(opts["max_seed_attempts"]))
            elif voice_cfg.get("max_seed_attempts") is not None:
                max_attempts = max(1, int(voice_cfg["max_seed_attempts"]))
            else:
                max_attempts = DEFAULT_MAX_SEED_ATTEMPTS if control == "score" else 1
            retry_p90_cents = float(
                opts.get("retry_p90_cents", voice_cfg.get("retry_p90_cents", DEFAULT_RETRY_P90_CENTS))
            )

            best_wav24: Optional[np.ndarray] = None
            best_p90: Optional[float] = None
            chosen_seed = base_seed

            for attempt in range(max_attempts):
                attempt_seed = base_seed + attempt * 37
                torch.manual_seed(attempt_seed)
                np.random.seed(attempt_seed & 0xFFFF_FFFF)
                try:
                    with torch.no_grad():
                        audio = model.infer(
                            {"prompt": active_prompt, "target": infer_target},
                            auto_shift=bool(opts.get("auto_shift", False)),
                            pitch_shift=int(opts.get("pitch_shift", 0)),
                            n_steps=n_steps,
                            cfg=cfg_val,
                            control=control,
                            use_fp16=use_fp16,
                        )
                except (ValueError, NotImplementedError) as exc:
                    if control != "score":
                        raise
                    log(f"control='score' failed ({exc}); falling back to control='melody'")
                    control = "melody"
                    fallback = "score_unsupported"
                    del infer_target
                    _release_cuda_cache(torch, device, collect_gc=False)
                    infer_target = _build_target_item("melody")
                    with torch.no_grad():
                        audio = model.infer(
                            {"prompt": active_prompt, "target": infer_target},
                            auto_shift=bool(opts.get("auto_shift", False)),
                            pitch_shift=int(opts.get("pitch_shift", 0)),
                            n_steps=n_steps,
                            cfg=cfg_val,
                            control=control,
                            use_fp16=use_fp16,
                        )

                cand = audio.squeeze().float().cpu().numpy()
                del audio
                _release_cuda_cache(torch, device, collect_gc=False)

                cand = psola_pitch_center(cand, SOULX_SR, durs_f, pitches, ntypes, strength=psola_strength)
                p90 = (
                    measure_p90_pitch_err_cents(cand, durs_f, pitches, ntypes)
                    if max_attempts > 1
                    else None
                )
                if best_wav24 is None or (p90 is not None and (best_p90 is None or p90 < best_p90)):
                    best_wav24 = cand
                    best_p90 = p90
                    chosen_seed = attempt_seed
                if p90 is None or p90 <= retry_p90_cents:
                    break
                if attempt + 1 < max_attempts:
                    log(
                        f"retry {voice_id}#{phrase_index} seed={attempt_seed} "
                        f"had p90={p90:.1f}c > {retry_p90_cents:.1f}c"
                    )

            del infer_target
            _release_cuda_cache(torch, device, collect_gc=True)

            assert best_wav24 is not None
            wav24 = soft_tail_trim(best_wav24, durs_f, ntypes) if opts.get("soft_tail_trim", True) else best_wav24
            wav_out = _resample_audio(wav24, SOULX_SR, out_sr)

            contour = velocity_contour_db(notes, opts)
            if contour is not None:
                wav_out = apply_velocity_contour(wav_out, out_sr, note_spans(entries), contour)

            fade = min(int(0.012 * out_sr), len(wav_out) // 4)
            if fade > 1:
                ramp = 0.5 - 0.5 * np.cos(np.linspace(0.0, np.pi, fade, dtype=np.float32))
                wav_out[:fade] *= ramp
                wav_out[-fade:] *= ramp[::-1]

            if opts.get("normalize", True):
                mean_vel = float(np.mean([float(n.get("velocity", 0.8)) for n in notes]))
                default_rms = (
                    float(voice_cfg["target_rms_db"])
                    if voice_cfg.get("target_rms_db") is not None
                    else -21.5 + 5.0 * mean_vel
                )
                target_rms = float(opts.get("target_rms_db", default_rms))
                wav_out = normalize_phrase_rms(wav_out, target_rms)

            out_dir = os.path.dirname(p["output_path"])
            if out_dir:
                os.makedirs(out_dir, exist_ok=True)
            tmp_path = p["output_path"] + ".tmp.wav"
            _write_wav(tmp_path, wav_out, out_sr)
            os.replace(tmp_path, p["output_path"])
            finish_phrase(phrase_id)

            if alignments is not None:
                alignments[phrase_id] = {
                    "model_sha256": model_digest, "prompt_sha256": prompt_digest,
                    "control": control, "fallback": fallback,
                    "notes": aligned_notes(notes, entries, defaults),
                }
            p90_note = f", p90={best_p90:.1f}c" if best_p90 is not None else ""
            log(
                f"[{idx + 1}/{len(phrases)}] {voice_id}#{phrase_index} "
                f"(control={control}, seed={chosen_seed}{p90_note}, "
                f"{len(wav_out) / out_sr:.2f}s in {time.time() - tp0:.1f}s)"
            )
    finally:
        if isinstance(active_prompt, dict):
            active_prompt.clear()
        active_prompt = None
        _release_cuda_cache(torch, device, collect_gc=True)

    log(f"completed {len(rendered)} phrase(s) in {time.time() - t0:.1f}s")
    return rendered


def respond(payload: Dict[str, Any]) -> None:
    """Writes one response line, tagged with the protocol version."""
    print(json.dumps({"protocol": PROTOCOL_VERSION, **payload}), flush=True)


def main(argv: Optional[Sequence[str]] = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--backend",
        default=None,
        help="backend name to log (default: the request's `backend`, the name configured in vocals.json)",
    )
    args = parser.parse_args(argv)

    try:
        req = json.load(sys.stdin)
        if int(req.get("protocol", 2)) not in (2, PROTOCOL_VERSION):
            raise ValueError("unsupported singer protocol: expected v2 or v3")
        if backend := args.backend or req.get("backend"):
            log(f"using {backend}")
        if "phrases" not in req:
            if "notes" not in req:
                raise ValueError("expected a track or batch request")
            respond({"ok": True, "audio_path": str(_render_track(req))})
        else:
            if not isinstance(req["phrases"], list):
                raise ValueError("expected a list of phrases")
            alignments = {} if req.get("return_alignment") else None
            rendered = run_soulx(req, alignments)
            reply = {"ok": True, "rendered": rendered}
            if alignments is not None:
                reply["alignments"] = alignments
            respond(reply)
    except Exception as exc:
        import traceback
        traceback.print_exc(file=sys.stderr)
        respond({"ok": False, "error": str(exc)})
        sys.exit(1)


if __name__ == "__main__":
    os.umask(0o077)
    sys.dont_write_bytecode = True
    main()
