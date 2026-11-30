"""Time headless end-to-end renders. Pass one or more release mz executable paths."""
import argparse
import hashlib
import json
import math
from pathlib import Path
import statistics
import struct
import subprocess
import tempfile
import time
import wave


def fixture(root, tracks, plugin=None):
    header = """piece bench
meter 4/4
tempo 120bpm
form passage:8
part notes in passage : Poly {
  score { | [c4 e4 g4]:q [d4 f4 a4]:q [e4 g4 b4]:q [c4 e4 g4]:q | * 8 }
}
"""
    if tracks == 16:
        header += """patch voice() : Instrument {
  oversample(2)
  node osc1 = osc.saw(note.freq)
  node lp = filter.svf_lp(osc1, 1800Hz, q = 0.8)
  out stereo(tanh(lp) * env.adsr(8ms, 80ms, 65%, 120ms))
}
let chain = rack([[hp(80Hz)], [fx.allpass(frequency_hz = 600Hz, stages = 4)]], mix = 0.7)
"""
        chain = "voice() -> chain"
    else:
        with wave.open(str(root / "cycle.wav"), "wb") as wav:
            wav.setparams((1, 2, 48000, 0, "NONE", ""))
            wav.writeframes(b"".join(struct.pack("<h", int(2048 * math.sin(i * math.tau / 120))) for i in range(48000)))
        (root / "voice.sfz").write_text("<region> sample=cycle.wav pitch_keycenter=60 ampeg_release=0.02\n")
        chain = 'sampler.sfz("voice.sfz", {max_voices: 256}) -> [hp(80Hz), fx.gain(gain_db = -3dB)]'
    path = root / "bench.mz"
    lines = [header]
    for i in range(tracks):
        devices = chain
        if plugin and i < 4:
            devices = chain[:-1] + f", plugin({json.dumps(str(plugin))}, {{}})]"
        lines.append(f"track t{i} = notes -> {devices} -> master @ -32dB\n")
    path.write_text("".join(lines))
    return path


def main(binaries, plugin):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        cases = [(16, None), (25, None)]
        if plugin:
            cases.append((25, plugin))
        for tracks, insert in cases:
            score = fixture(root, tracks, insert)
            for binary in binaries:
                times = []
                for _ in range(3):
                    start = time.perf_counter()
                    result = subprocess.run([binary, "render", score], cwd=root, check=True,
                                            capture_output=True, text=True)
                    if result.stderr or "peak 0.0000" in result.stdout:
                        raise RuntimeError(result.stderr or result.stdout)
                    times.append(time.perf_counter() - start)
                audio = (root / "bench.wav").read_bytes()
                print(tracks, "hybrid" if insert else "native", binary, "seconds", times, "median", statistics.median(times),
                      "sha256", hashlib.sha256(audio).hexdigest(), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+", type=Path)
    parser.add_argument("--plugin", type=Path, help="Add a 25-track case with four hosted effect instances")
    args = parser.parse_args()
    main([binary.resolve(strict=True) for binary in args.binaries],
         args.plugin.resolve(strict=True) if args.plugin else None)
