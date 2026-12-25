#!/usr/bin/env python3
"""Pure-Python unit tests for `scripts/mz_vocal_worker.py`.

Runs entirely offline with temporary directories and mocked SoulX/torch modules
(no GPU, pretrained weights, or audio hardware required).
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from typing import Any, Dict, Optional, Sequence, Tuple
from unittest import mock

import numpy as np

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import mz_vocal_worker as worker


def _write_test_wav(path: Path, duration_s: float = 0.25, sr: int = worker.SOULX_SR) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    n = max(1, int(round(duration_s * sr)))
    t = np.arange(n, dtype=np.float32) / float(sr)
    sig = (0.2 * np.sin(2.0 * np.pi * 220.0 * t)).astype(np.float32)
    worker._write_wav(str(path), sig, sr)


class _FakeTensor:
    """Minimal stand-in for a torch.Tensor returned by model.infer / DataProcessor."""

    def __init__(self, arr: np.ndarray) -> None:
        self._arr = np.asarray(arr, dtype=np.float32)
        self.shape = self._arr.shape

    def clamp(self, lo: int, hi: int) -> "_FakeTensor":
        return _FakeTensor(np.clip(self._arr, lo, hi))

    def squeeze(self) -> "_FakeTensor":
        return _FakeTensor(np.squeeze(self._arr))

    def float(self) -> "_FakeTensor":
        return self

    def cpu(self) -> "_FakeTensor":
        return self

    def numpy(self) -> np.ndarray:
        return self._arr.copy()


class _FakeSoulXEnv:
    """Context manager installing a fake SoulX checkout, fake `torch`, and fake `soulxsinger`/`cli` modules."""

    def __init__(
        self,
        tmp_dir: Path,
        *,
        cuda_available: bool = True,
        infer_fn=None,
    ) -> None:
        self.tmp_dir = tmp_dir
        self.soulx_dir = tmp_dir / "SoulX-Singer"
        self.cuda_available = cuda_available
        self.infer_fn = infer_fn

        self.empty_cache_calls = 0
        self.manual_seeds: list[int] = []
        self.dp_prompt_calls: list[tuple[dict, str]] = []
        self.dp_target_calls: list[dict] = []
        self.infer_calls: list[dict] = []
        self.created_prompt_items: list[dict] = []

        self._saved_modules: dict[str, types.ModuleType | None] = {}
        self._orig_soulx_dir = worker.SOULX_DIR

    def _build_fake_modules(self) -> dict[str, types.ModuleType]:
        env = self

        # Fake torch
        torch_mod = types.ModuleType("torch")
        cuda_mod = types.SimpleNamespace()
        cuda_mod.is_available = lambda: env.cuda_available

        def _empty_cache() -> None:
            env.empty_cache_calls += 1

        cuda_mod.empty_cache = _empty_cache
        torch_mod.cuda = cuda_mod
        torch_mod.manual_seed = lambda seed: env.manual_seeds.append(int(seed))
        torch_mod.no_grad = contextlib.nullcontext

        # Fake soulxsinger.utils.file_utils
        soulxsinger_pkg = types.ModuleType("soulxsinger")
        utils_pkg = types.ModuleType("soulxsinger.utils")
        file_utils = types.ModuleType("soulxsinger.utils.file_utils")
        file_utils.load_config = lambda _path: types.SimpleNamespace(
            audio=types.SimpleNamespace(hop_size=worker.SOULX_HOP, sample_rate=worker.SOULX_SR)
        )

        # Fake soulxsinger.utils.data_processor
        data_proc_mod = types.ModuleType("soulxsinger.utils.data_processor")

        class _FakeDataProcessor:
            def __init__(self, **_kwargs) -> None:
                pass

            def process(self, meta: dict, wav_path: str | None) -> dict:
                n_tok = max(1, len(str(meta.get("phoneme", "en_AA1")).split()))
                item = {
                    "phoneme": _FakeTensor(np.zeros((1, n_tok), dtype=np.float32)),
                    "mel2note": _FakeTensor(np.arange(n_tok, dtype=np.float32)),
                    "meta": dict(meta),
                    "wav_path": wav_path,
                }
                if wav_path is not None:
                    env.dp_prompt_calls.append((dict(meta), wav_path))
                    env.created_prompt_items.append(item)
                else:
                    env.dp_target_calls.append(dict(meta))
                return item

        data_proc_mod.DataProcessor = _FakeDataProcessor

        # Fake cli.inference
        cli_pkg = types.ModuleType("cli")
        cli_inf = types.ModuleType("cli.inference")

        class _FakeModel:
            def infer(self, payload: dict, **kwargs) -> _FakeTensor:
                env.infer_calls.append({"payload": payload, "kwargs": dict(kwargs)})
                if env.infer_fn is not None:
                    arr = env.infer_fn(payload, kwargs)
                    return _FakeTensor(arr)
                durs = [float(x) for x in str(payload["target"]["meta"]["duration"]).split()]
                n_samp = max(240, int(round(sum(durs) * worker.SOULX_SR)))
                t = np.arange(n_samp, dtype=np.float32) / float(worker.SOULX_SR)
                return _FakeTensor(0.25 * np.sin(2.0 * np.pi * 261.63 * t))

        cli_inf.build_model = lambda *_args, **_kwargs: _FakeModel()

        return {
            "torch": torch_mod,
            "soulxsinger": soulxsinger_pkg,
            "soulxsinger.utils": utils_pkg,
            "soulxsinger.utils.file_utils": file_utils,
            "soulxsinger.utils.data_processor": data_proc_mod,
            "cli": cli_pkg,
            "cli.inference": cli_inf,
        }

    def __enter__(self) -> "_FakeSoulXEnv":
        phoneset_path = self.soulx_dir / "soulxsinger/utils/phoneme/phone_set.json"
        phoneset_path.parent.mkdir(parents=True, exist_ok=True)
        phoneset = [
            "en_AA1", "en_AE1", "en_AH0", "en_AH1", "en_B", "en_D", "en_ER1",
            "en_G", "en_HH", "en_IY1", "en_L", "en_N", "en_OW0", "en_OW1", "en_R", "en_S", "en_T",
        ]
        phoneset_path.write_text(json.dumps(phoneset), encoding="utf-8")

        fake_mods = self._build_fake_modules()
        for name, mod in fake_mods.items():
            self._saved_modules[name] = sys.modules.get(name)
            sys.modules[name] = mod
        worker.SOULX_DIR = self.soulx_dir
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        worker.SOULX_DIR = self._orig_soulx_dir
        for name, prev in self._saved_modules.items():
            if prev is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = prev


class TestVoicePromptResolution(unittest.TestCase):
    def test_voices_json_string_and_dict_with_relative_and_tilde_paths(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home_dir = root / "home"
            xdg_cfg = root / "xdg_cfg"
            mz_cfg = xdg_cfg / "mz"
            mz_cfg.mkdir(parents=True)

            tilde_wav = home_dir / "prompts" / "alto.wav"
            rel_wav = mz_cfg / "refs" / "tenor.wav"
            _write_test_wav(tilde_wav)
            _write_test_wav(rel_wav)

            voices_cfg = {
                "alto_warm": "~/prompts/alto.wav",
                "tenor_lead": {"prompt": "refs/tenor.wav", "text": "hold"},
            }
            (mz_cfg / "voices.json").write_text(json.dumps(voices_cfg), encoding="utf-8")

            env_patch = {
                "HOME": str(home_dir),
                "XDG_CONFIG_HOME": str(xdg_cfg),
            }
            with mock.patch.dict(os.environ, env_patch, clear=False):
                os.environ.pop("MZ_VOCAL_CONFIG", None)
                os.environ.pop("MZ_VOCAL_PROMPTS_DIR", None)

                w1, t1 = worker.resolve_voice_prompt("alto_warm", None, None)
                self.assertEqual(Path(w1).resolve(), tilde_wav.resolve())
                self.assertEqual(t1, "ah")

                w2, t2 = worker.resolve_voice_prompt("tenor_lead", None, None)
                self.assertEqual(Path(w2).resolve(), rel_wav.resolve())
                self.assertEqual(t2, "hold")

    def test_vocals_json_voices_section_string_and_dict(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home_dir = root / "home"
            xdg_cfg = root / "xdg_cfg"
            mz_cfg = xdg_cfg / "mz"
            mz_cfg.mkdir(parents=True)

            studio_dir = home_dir / "studio_prompts"
            soprano_wav = studio_dir / "soprano.wav"
            baritone_wav = studio_dir / "baritone.wav"
            _write_test_wav(soprano_wav)
            _write_test_wav(baritone_wav)

            vocals_cfg = {
                "backends": {"soulx": {"command": ["python3", "worker.py"]}},
                "default_prompt_dir": "~/studio_prompts",
                "voices": {
                    "soprano_air": "soprano.wav",
                    "baritone_dry": {
                        "prompt": "~/studio_prompts/baritone.wav",
                        "text": "light",
                        "cfg": 3.2,
                    },
                },
            }
            (mz_cfg / "vocals.json").write_text(json.dumps(vocals_cfg), encoding="utf-8")

            env_patch = {
                "HOME": str(home_dir),
                "XDG_CONFIG_HOME": str(xdg_cfg),
            }
            with mock.patch.dict(os.environ, env_patch, clear=False):
                os.environ.pop("MZ_VOCAL_CONFIG", None)
                os.environ.pop("MZ_VOCAL_PROMPTS_DIR", None)

                w1, t1 = worker.resolve_voice_prompt("soprano_air", None, None)
                self.assertEqual(Path(w1).resolve(), soprano_wav.resolve())
                self.assertEqual(t1, "ah")

                w2, t2 = worker.resolve_voice_prompt("baritone_dry", None, None)
                self.assertEqual(Path(w2).resolve(), baritone_wav.resolve())
                self.assertEqual(t2, "light")

                with self.assertRaises(FileNotFoundError):
                    worker.resolve_voice_prompt("unknown_voice", None, None)


class TestPromptMetaSidecar(unittest.TestCase):
    def test_auto_discovers_sibling_meta_json_and_loads_wrapped_meta(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            wav_path = root / "studio_lead.wav"
            meta_path = root / "studio_lead.meta.json"
            _write_test_wav(wav_path)

            payload = {
                "meta": {
                    "duration": [0.10, 0.30, 0.10],
                    "phoneme": ["<SP>", "en_HH-OW1-L-D", "<SP>"],
                    "note_pitch": [0, 64, 0],
                    "note_type": [1, 2, 1],
                    "f0": [0.0] * 25,
                }
            }
            meta_path.write_text(json.dumps(payload), encoding="utf-8")

            discovered = worker.prompt_meta_path(str(wav_path), None)
            self.assertEqual(discovered, str(meta_path))

            loaded = worker.load_prompt_meta(discovered, str(wav_path))
            self.assertEqual(loaded["phoneme"], "<SP> en_HH-OW1-L-D <SP>")
            self.assertEqual(loaded["note_pitch"], "0 64 0")
            self.assertEqual(loaded["note_type"], "1 2 1")
            self.assertEqual(loaded["time"], [0, 500])


class TestMelismaCodaShift(unittest.TestCase):
    VALID_EN = {
        "en_AA1", "en_B", "en_D", "en_ER1", "en_G", "en_HH", "en_L", "en_N", "en_OW1",
    }

    def test_batched_stress_overrides_reach_the_model_alignment(self) -> None:
        notes = [
            {"lyric": "hel-", "phonemes": "HH-AH0"},
            {"lyric": "lo2", "phonemes": "L-OW2"},
            {"lyric": "hold1", "phonemes": "HH-OW1"},
            {"lyric": "~", "phonemes": "OW1-L-D", "slur": True},
        ]
        for i, note in enumerate(notes):
            note.update(start_s=i * 0.25, end_s=(i + 1) * 0.25, pitch=60)
        with mock.patch.object(worker, "get_g2p", side_effect=AssertionError):
            resolved = worker.resolve_phrase_phonemes(notes, self.VALID_EN | {"en_AH0", "en_OW2"})
        entries = worker.layout_phrase(notes, resolved, 1.35, 0.35, {})
        rows = worker.aligned_notes(notes, entries, set())
        self.assertEqual(
            [row["phones"] for row in rows],
            [["HH", "AH0"], ["L", "OW2"], ["HH", "OW1"], ["OW1", "L", "D"]],
        )
        self.assertEqual([row["selection"] for row in rows], ["override"] * 4)

    def test_an_unavailable_stress_is_not_replaced_with_primary_or_bare_vowel(self) -> None:
        for stress in ("0", "2"):
            with self.subTest(stress=stress), self.assertRaisesRegex(ValueError, f"OW{stress}"):
                worker.resolve_phrase_phonemes(
                    [{"lyric": f"go{stress}", "phonemes": f"G-OW{stress}"}],
                    self.VALID_EN | {"en_OW"},
                )

    def test_single_slur_shifts_coda_to_final_note(self) -> None:
        notes = [
            {"lyric": "hold", "phones": ["HH", "OW1", "L", "D"], "slur": False},
            {"lyric": "~", "slur": True},
        ]
        res = worker.resolve_phrase_phonemes(notes, self.VALID_EN)
        self.assertEqual(res, [["HH", "OW1"], ["OW1", "L", "D"]])

    def test_multi_note_melisma_sustains_vowel_and_lands_coda_on_end(self) -> None:
        notes = [
            {"lyric": "burn", "phones": ["B", "ER1", "N"], "slur": False},
            {"lyric": "~", "slur": True},
            {"lyric": "~", "slur": True},
        ]
        res = worker.resolve_phrase_phonemes(notes, self.VALID_EN)
        self.assertEqual(res, [["B", "ER1"], ["ER1"], ["ER1", "N"]])

    def test_open_vowel_slur_has_no_coda_to_shift(self) -> None:
        notes = [
            {"lyric": "go", "phones": ["G", "OW1"], "slur": False},
            {"lyric": "~", "slur": True},
        ]
        res = worker.resolve_phrase_phonemes(notes, self.VALID_EN)
        self.assertEqual(res, [["G", "OW1"], ["OW1"]])

    def test_explicit_slur_phoneme_override_is_preserved(self) -> None:
        notes = [
            {"lyric": "hold", "phones": ["HH", "OW1", "L", "D"], "slur": False},
            {"lyric": "~", "phones": ["OW1", "D"], "slur": True},
        ]
        res = worker.resolve_phrase_phonemes(notes, self.VALID_EN)
        self.assertEqual(res, [["HH", "OW1", "L", "D"], ["OW1", "D"]])


class TestSoftTailTrim(unittest.TestCase):
    def test_fades_and_zeroes_trailing_sp_pad_after_hold(self) -> None:
        sr = worker.SOULX_SR
        durs = [0.20, 0.50, 0.35]  # last_end_s = 0.70, trailing <SP> = 0.35 > 0.12
        ntypes = [1, 2, 1]
        wav = np.ones(int(round(sum(durs) * sr)), dtype=np.float32)

        trimmed = worker.soft_tail_trim(wav, durs, ntypes, sr=sr)

        keep_idx = int(round((0.70 + worker.DEFAULT_TAIL_HOLD_S) * sr))
        end_fade = keep_idx + int(round(worker.DEFAULT_TAIL_FADE_S * sr))

        # Audio through last_end_s + hold_s stays intact
        self.assertTrue(np.allclose(trimmed[:keep_idx], 1.0))
        # Fade window monotonically decreases from ~1.0 to ~0.0
        fade_seg = trimmed[keep_idx:end_fade]
        self.assertGreater(fade_seg[0], 0.99)
        self.assertLess(fade_seg[-1], 0.01)
        self.assertTrue(np.all(np.diff(fade_seg) <= 1e-6))
        # Everything after the fade window is silenced
        self.assertTrue(np.all(trimmed[end_fade:] == 0.0))

    def test_noop_without_trailing_sp(self) -> None:
        sr = worker.SOULX_SR
        wav = np.ones(int(0.5 * sr), dtype=np.float32)
        trimmed = worker.soft_tail_trim(wav, [0.5], [2], sr=sr)
        self.assertTrue(np.array_equal(trimmed, wav))


class TestResponseProtocol(unittest.TestCase):
    """Every response line carries the worker protocol version."""

    def _run_main(self, request: Dict[str, Any], argv: Sequence[str] = ()) -> Tuple[Dict[str, Any], Optional[int]]:
        out = io.StringIO()
        code: Optional[int] = None
        with mock.patch.object(sys, "stdin", io.StringIO(json.dumps(request))), \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            try:
                worker.main(list(argv))
            except SystemExit as exit_:
                code = int(exit_.code or 0)
        lines = [line for line in out.getvalue().splitlines() if line.strip()]
        self.assertEqual(len(lines), 1, out.getvalue())
        return json.loads(lines[0]), code

    def test_batched_response_carries_protocol_and_accepts_any_configured_name(self) -> None:
        request = {"protocol": 3, "backend": "my-singer", "sample_rate": 48000, "phrases": [{"id": "a"}]}
        with mock.patch.object(worker, "run_soulx", return_value=["a"]) as run:
            response, code = self._run_main(request)
        run.assert_called_once()
        self.assertIsNone(code)
        self.assertEqual(response, {"protocol": worker.PROTOCOL_VERSION, "ok": True, "rendered": ["a"]})
        self.assertEqual(worker.PROTOCOL_VERSION, 3)

    def test_newer_protocol_is_refused_with_a_versioned_error(self) -> None:
        request = {"protocol": 99, "backend": "x", "sample_rate": 48000, "phrases": [{"id": "a"}]}
        with mock.patch.object(worker, "run_soulx") as run:
            response, code = self._run_main(request)
        run.assert_not_called()
        self.assertEqual(code, 1)
        self.assertFalse(response["ok"])
        self.assertEqual(response["protocol"], worker.PROTOCOL_VERSION)
        self.assertIn("unsupported protocol 99", response["error"])

    def test_failures_carry_protocol(self) -> None:
        request = {"protocol": 3, "phrases": [{"id": "a"}]}
        with mock.patch.object(worker, "run_soulx", side_effect=RuntimeError("no gpu")):
            response, code = self._run_main(request)
        self.assertEqual(code, 1)
        self.assertEqual(response, {"protocol": worker.PROTOCOL_VERSION, "ok": False, "error": "no gpu"})


class TestProtocolV2AndVramHygiene(unittest.TestCase):
    def test_protocol_v2_resolves_none_prompt_per_phrase_and_loads_meta_sidecar(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            xdg_cfg = root / "xdg_cfg"
            mz_cfg = xdg_cfg / "mz"
            mz_cfg.mkdir(parents=True)

            alto_wav = root / "prompts" / "alto.wav"
            alto_meta = root / "prompts" / "alto.meta.json"
            _write_test_wav(alto_wav)
            alto_meta.write_text(
                json.dumps({
                    "duration": "0.25",
                    "phoneme": "en_AA1",
                    "note_pitch": "64",
                    "note_type": "2",
                    "f0": " ".join(["329.6"] * 12),
                }),
                encoding="utf-8",
            )

            vocals_cfg = {
                "voices": {
                    "alto_warm": {"prompt": str(alto_wav), "text": "ah"},
                }
            }
            (mz_cfg / "vocals.json").write_text(json.dumps(vocals_cfg), encoding="utf-8")

            out_wav = root / "out" / "p0.wav"
            req = {
                "protocol": 2,
                "backend": "soulx",
                "sample_rate": 24000,
                "voice_id": "alto_warm",
                "prompt_wav": None,
                "phrases": [
                    {
                        "id": "p0",
                        "output_path": str(out_wav),
                        "track": "alto_warm",
                        "phrase_index": 0,
                        "prompt": None,
                        "control": "score",
                        "cfg": 3.5,
                        "steps": 40,
                        "seed": 42,
                        "pad_lead_s": 0.20,
                        "pad_tail_s": 0.35,
                        "duration_s": 1.15,
                        "options": {},
                        "notes": [
                            {
                                "start_s": 0.20,
                                "end_s": 0.80,
                                "pitch": 64,
                                "velocity": 0.85,
                                "lyric": "hold",
                                "slur": False,
                                "phones": ["HH", "OW1", "L", "D"],
                                "expr": {},
                            }
                        ],
                    }
                ],
            }

            with mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(xdg_cfg)}, clear=False):
                os.environ.pop("MZ_VOCAL_CONFIG", None)
                with _FakeSoulXEnv(root, cuda_available=False) as env:
                    with mock.patch.object(worker, "build_clean_prompt_meta") as mock_clean:
                        rendered = worker._run_soulx_locked(req)
                        mock_clean.assert_not_called()

            self.assertEqual(rendered, ["p0"])
            self.assertTrue(out_wav.is_file())
            self.assertEqual(len(env.dp_prompt_calls), 1)
            self.assertEqual(env.dp_prompt_calls[0][1], str(alto_wav))
            self.assertEqual(env.infer_calls[0]["kwargs"]["control"], "score")

    def test_cuda_cache_eviction_on_prompt_switch_and_between_phrases(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            xdg_cfg = root / "xdg_cfg"
            mz_cfg = xdg_cfg / "mz"
            mz_cfg.mkdir(parents=True)

            wav_a = root / "prompts" / "voice_a.wav"
            wav_b = root / "prompts" / "voice_b.wav"
            for wav in (wav_a, wav_b):
                _write_test_wav(wav)
                wav.with_suffix(".meta.json").write_text(
                    json.dumps({
                        "duration": "0.25",
                        "phoneme": "en_AA1",
                        "note_pitch": "60",
                        "note_type": "2",
                        "f0": " ".join(["261.6"] * 12),
                    }),
                    encoding="utf-8",
                )

            (mz_cfg / "voices.json").write_text(
                json.dumps({"voice_a": str(wav_a), "voice_b": str(wav_b)}),
                encoding="utf-8",
            )

            def _make_phrase(pid: str, voice: str, idx: int) -> dict:
                return {
                    "id": pid,
                    "output_path": str(root / "out" / f"{pid}.wav"),
                    "track": voice,
                    "phrase_index": idx,
                    "control": "score",
                    "duration_s": 0.90,
                    "notes": [
                        {
                            "start_s": 0.15,
                            "end_s": 0.55,
                            "pitch": 62,
                            "velocity": 0.8,
                            "lyric": "go",
                            "slur": False,
                            "phones": ["G", "OW1"],
                            "expr": {},
                        }
                    ],
                }

            req = {
                "protocol": 2,
                "backend": "soulx",
                "sample_rate": 24000,
                "report_progress": True,
                "phrases": [
                    _make_phrase("p0", "voice_a", 0),
                    _make_phrase("p1", "voice_b", 1),
                    _make_phrase("p2", "voice_b", 2),
                ],
            }

            with mock.patch.dict(os.environ, {"XDG_CONFIG_HOME": str(xdg_cfg)}, clear=False):
                os.environ.pop("MZ_VOCAL_CONFIG", None)
                with _FakeSoulXEnv(root, cuda_available=True) as env:
                    progress = io.StringIO()
                    with mock.patch.object(worker.gc, "collect") as mock_gc, contextlib.redirect_stdout(progress):
                        rendered = worker._run_soulx_locked(req)

            self.assertEqual(rendered, ["p0", "p1", "p2"])
            self.assertEqual(
                [json.loads(line) for line in progress.getvalue().splitlines()],
                [{"protocol": worker.PROTOCOL_VERSION, "phrase_done": pid} for pid in rendered],
            )
            # Only 2 prompt encodings (voice_a, then voice_b reused for p2).
            self.assertEqual(len(env.dp_prompt_calls), 2)
            self.assertEqual(env.dp_prompt_calls[0][1], str(wav_a))
            self.assertEqual(env.dp_prompt_calls[1][1], str(wav_b))
            # Evicted prompt dicts were explicitly cleared to release CUDA tensors.
            self.assertEqual(env.created_prompt_items[0], {})
            self.assertEqual(env.created_prompt_items[1], {})
            # torch.cuda.empty_cache() called on prompt switch, after each infer, between phrases, and finally.
            self.assertGreaterEqual(env.empty_cache_calls, 7)
            # gc.collect() called on prompt switch, between phrases, and finally.
            self.assertGreaterEqual(mock_gc.call_count, 5)

    def test_psola_noop_without_parselmouth_and_outlier_seed_retry(self) -> None:
        wav = np.linspace(-0.2, 0.2, 2400, dtype=np.float32)
        with mock.patch.object(worker, "_import_parselmouth", return_value=(None, None)):
            out = worker.psola_pitch_center(wav, worker.SOULX_SR, [0.1], [60], [2], strength=0.88)
            self.assertTrue(np.array_equal(out, wav))
            self.assertIsNone(worker.measure_p90_pitch_err_cents(wav, [0.1], [60], [2]))

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            prompt_wav = root / "lead.wav"
            _write_test_wav(prompt_wav)
            prompt_wav.with_suffix(".meta.json").write_text(
                json.dumps({
                    "duration": "0.25",
                    "phoneme": "en_AA1",
                    "note_pitch": "60",
                    "note_type": "2",
                    "f0": " ".join(["261.6"] * 12),
                }),
                encoding="utf-8",
            )
            out_wav = root / "out.wav"
            req = {
                "protocol": 2,
                "backend": "soulx",
                "sample_rate": 24000,
                "phrases": [
                    {
                        "id": "retry-test",
                        "output_path": str(out_wav),
                        "track": "lead",
                        "phrase_index": 0,
                        "prompt": str(prompt_wav),
                        "control": "score",
                        "seed": 100,
                        "duration_s": 0.90,
                        "options": {"normalize": False, "soft_tail_trim": False},
                        "notes": [
                            {
                                "start_s": 0.15,
                                "end_s": 0.55,
                                "pitch": 60,
                                "velocity": 0.8,
                                "lyric": "go",
                                "slur": False,
                                "phones": ["G", "OW1"],
                                "expr": {},
                            }
                        ],
                    }
                ],
            }

            amplitudes = [0.10, 0.40, 0.20]
            call_idx = {"n": 0}

            def _infer_distinct(_payload, _kwargs):
                amp = amplitudes[call_idx["n"]]
                call_idx["n"] += 1
                return np.full(21600, amp, dtype=np.float32)

            # Attempt 0 -> 45c (retry), Attempt 1 -> 14c (<= 28c, stop early & keep amp=0.40).
            with _FakeSoulXEnv(root, cuda_available=False, infer_fn=_infer_distinct) as env:
                with mock.patch.object(worker, "measure_p90_pitch_err_cents", side_effect=[45.0, 14.0]):
                    rendered = worker._run_soulx_locked(req)

            self.assertEqual(rendered, ["retry-test"])
            self.assertEqual(env.manual_seeds, [100, 137])
            rendered_wav, sr = worker._read_wav(str(out_wav))
            self.assertEqual(sr, 24000)
            self.assertAlmostEqual(float(np.median(rendered_wav[1000:-1000])), 0.40, places=2)

            # Another take of the phrase starts from another seed.
            req["phrases"][0]["take"] = 2
            with _FakeSoulXEnv(root, cuda_available=False, infer_fn=lambda *_: wav) as env:
                with mock.patch.object(worker, "measure_p90_pitch_err_cents", return_value=14.0):
                    worker._run_soulx_locked(req)
            self.assertEqual(env.manual_seeds, [100 + 2 * worker.TAKE_SEED_STEP])

    def test_score_mode_falls_back_cleanly_to_melody_on_unsupported_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            prompt_wav = root / "lead.wav"
            _write_test_wav(prompt_wav)
            prompt_wav.with_suffix(".meta.json").write_text(
                json.dumps({
                    "duration": "0.25",
                    "phoneme": "en_AA1",
                    "note_pitch": "60",
                    "note_type": "2",
                    "f0": " ".join(["261.6"] * 12),
                }),
                encoding="utf-8",
            )
            out_wav = root / "fallback.wav"
            req = {
                "protocol": 2,
                "backend": "soulx",
                "sample_rate": 24000,
                "phrases": [
                    {
                        "id": "fb-test",
                        "output_path": str(out_wav),
                        "track": "lead",
                        "phrase_index": 0,
                        "prompt": str(prompt_wav),
                        "control": "score",
                        "duration_s": 0.90,
                        "options": {"seed_retry": False},
                        "notes": [
                            {
                                "start_s": 0.15,
                                "end_s": 0.55,
                                "pitch": 64,
                                "velocity": 0.85,
                                "lyric": "go",
                                "slur": False,
                                "phones": ["G", "OW1"],
                                "expr": {},
                            }
                        ],
                    }
                ],
            }

            def _reject_score(_payload, kwargs):
                if kwargs.get("control") == "score":
                    raise ValueError("score control not supported")
                return np.full(21600, 0.2, dtype=np.float32)

            with _FakeSoulXEnv(root, cuda_available=False, infer_fn=_reject_score) as env:
                alignments = {}
                rendered = worker._run_soulx_locked(req, alignments)

            self.assertEqual(alignments["fb-test"]["fallback"], "score_unsupported")
            self.assertEqual(alignments["fb-test"]["control"], "melody")
            self.assertEqual(alignments["fb-test"]["notes"][0]["phones"], ["G", "OW1"])
            self.assertNotIn(str(root), json.dumps(alignments))
            self.assertEqual(rendered, ["fb-test"])
            self.assertEqual([c["kwargs"]["control"] for c in env.infer_calls], ["score", "melody"])
            # Second target build should have non-zero melody F0 frames.
            melody_f0 = [float(x) for x in env.dp_target_calls[-1]["f0"].split()]
            self.assertTrue(any(v > 0.0 for v in melody_f0))
            self.assertTrue(out_wav.is_file())

    def test_resolve_phrase_prompt_fallback_fields_and_protocol_v1_compat(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            xdg_cfg = root / "xdg_cfg"
            mz_cfg = xdg_cfg / "mz"
            mz_cfg.mkdir(parents=True)
            cache_dir = root / "cache"

            alto_wav = root / "prompts" / "alto.wav"
            top_wav = root / "prompts" / "top.wav"
            _write_test_wav(alto_wav)
            _write_test_wav(top_wav)

            (mz_cfg / "vocals.json").write_text(
                json.dumps({"voices": {"alto_warm": {"prompt": str(alto_wav), "text": "ah"}}}),
                encoding="utf-8",
            )

            env_patch = {
                "XDG_CONFIG_HOME": str(xdg_cfg),
                "MZ_VOCAL_CACHE_DIR": str(cache_dir),
            }
            with mock.patch.dict(os.environ, env_patch, clear=False):
                os.environ.pop("MZ_VOCAL_CONFIG", None)
                os.environ.pop("MZ_VOCAL_PROMPTS_DIR", None)

                # Fallback chain: p["voice"] when p["track"] absent
                vid, pwav, ptxt, _, _ = worker._resolve_phrase_prompt(
                    {"voice": "alto_warm", "prompt": None}, {}
                )
                self.assertEqual(vid, "alto_warm")
                self.assertEqual(pwav, str(alto_wav))
                self.assertEqual(ptxt, "ah")

                # Fallback chain: req["track"] / top-level req["prompt"]
                vid2, pwav2, _, _, _ = worker._resolve_phrase_prompt(
                    {}, {"track": "alto_warm", "prompt": str(top_wav)}
                )
                self.assertEqual(vid2, "alto_warm")
                self.assertEqual(pwav2, str(top_wav))

                # Protocol v1 request adapter backward compatibility
                v1_req = {
                    "request_digest": "abc123",
                    "voice_id": "alto_warm",
                    "sample_rate": 24000,
                    "total_frames": 24000,
                    "prompt_wav": None,
                    "notes": [
                        {
                            "onset_s": 0.1,
                            "release_s": 0.6,
                            "pitch_midi": 64.0,
                            "phones": ["G", "OW1"],
                            "velocity": 0.85,
                            "lyric": "go",
                            "slur": False,
                        }
                    ],
                }
                v2_req, placements, out_wav, sr, total_frames = worker.adapt_muz2_request(v1_req)
                self.assertEqual(sr, 24000)
                self.assertEqual(len(v2_req["phrases"]), 1)
                self.assertEqual(v2_req["phrases"][0]["prompt"], str(alto_wav))
                self.assertIsNone(v2_req["phrases"][0]["take"])
                v1_req["notes"][0]["take"] = 2
                self.assertEqual(worker.adapt_muz2_request(v1_req)[0]["phrases"][0]["take"], 2)
                self.assertEqual(len(placements), 1)
                self.assertGreaterEqual(total_frames, 24000)

                # Stitch rendered phrase back into track WAV
                _write_test_wav(Path(placements[0][0]), duration_s=0.6, sr=24000)
                stitched = worker.stitch_phrases(placements, out_wav, sr, total_frames)
                self.assertTrue(stitched.is_file())
                stitched_audio, stitched_sr = worker._read_wav(str(stitched))
                self.assertEqual(stitched_sr, 24000)
                self.assertEqual(len(stitched_audio), total_frames)


def fixture_worker() -> None:
    """Drive the production JSON protocol with CPU doubles for model and lexicon."""
    with tempfile.TemporaryDirectory() as tmp, _FakeSoulXEnv(Path(tmp), cuda_available=False) as env:
        for relative in ("pretrained_models/SoulX-Singer/model.pt", "soulxsinger/config/soulxsinger.yaml"):
            path = env.soulx_dir / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fixture")
        dictionary = {"hold": ["HH", "OW1", "L", "D"], "hello": ["HH", "AH0", "L", "OW1"]}
        with mock.patch.object(worker, "get_g2p", return_value=lambda w: dictionary.get(w, [])), \
                mock.patch.object(worker, "build_clean_prompt_meta", return_value={}), \
                mock.patch.object(worker, "_import_parselmouth", return_value=None), \
                mock.patch.object(worker, "_resolve_phrase_prompt", side_effect=lambda p, req: (
                    "test", p["prompt"], "", None, {}
                )):
            worker.main([])


if __name__ == "__main__":
    if sys.argv[1:] == ["--fixture-worker"]:
        fixture_worker()
    else:
        unittest.main()
