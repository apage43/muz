#!/usr/bin/env python3
"""Run the real Keys producer, graph and paced null worker without hardware."""
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile


# No sound until 600 ms after each attack. A loop of an initial half-second,
# the wrong gate, or an isolated Studio substitution cannot pass this check.
SCORE = '''piece growing
meter 2/4
tempo 120bpm
form song:1
tail 0s
patch late() : Instrument {
  node amp = env.mseg([[600ms, 0], [1ms, 1]], [[120ms, 0]], 1)
  out stereo(note.velocity * amp * 0.25)
}
track lead = note(C4, 2beats) -> late() -> keys_bus @ 0dB
bus keys_bus = [fx.gain(-6dB)] -> master @ 0dB
'''

# A shared nonlinear insert must square the sum, not sum two squares.
CHORD = '''piece overlap
meter 2/4
tempo 120bpm
form song:1
tail 0s
patch strike() : Instrument { out stereo(note.velocity * 0.25) }
patch square() : Fx { out stereo(audio.in_l * audio.in_l) }
track lead = note(C4, 2beats) -> strike() -> keys_bus @ 0dB
bus keys_bus = [square()] -> master @ 0dB
'''


# The right channel carries only the first voice. Its level reveals whether
# the limiter follows both voices plus the live key, or two separate mixes.
LIMITED = '''piece together
meter 2/4
tempo 120bpm
form song:1
tail 0s
patch voice_a() : Instrument { out stereo(note.gate * 0.4, note.gate * 0.2) }
patch voice_b() : Instrument { out stereo(note.gate * 0.4, 0) }
track lead = note(C4, 2beats) -> voice_a() -> master @ 0dB
track second = note(C4, 2beats) -> voice_b() -> master @ 0dB
bus master = [fx.limiter(ceiling_db = -6.020599913279624dB, release_ms = 4ms, lookahead_ms = %dms)]
'''


def check(exe):
    with tempfile.TemporaryDirectory(prefix='bmz-keys-') as folder:
        root = Path(folder)
        env = {'PATH': os.defpath, 'LC_ALL': 'C.UTF-8', 'BMZ_OUTPUT': 'null', 'BMZ_PROFILE': 'offline'}
        for name in ('HOME', 'XDG_CACHE_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME',
                     'XDG_CONFIG_HOME', 'XDG_RUNTIME_DIR'):
            private = root / name
            private.mkdir(mode=0o700)
            env[name] = str(private)

        def probe(score):
            (root / 'held.mz').write_text(score)
            result = subprocess.run([exe, 'desk', 'held.mz', '--check-engine', '--period', '480', '--json'],
                                    cwd=root, env=env, stdin=subprocess.DEVNULL, capture_output=True,
                                    text=True, timeout=10)
            assert result.returncode == 0, (result.returncode, result.stderr)
            return json.loads(result.stdout)

        report = probe(SCORE)
        expected = .35 * (110 / 127) * .25 * 10 ** (-6 / 20)
        assert math.isclose(report['noodle_peak'], expected, rel_tol=1e-5), report
        assert not report['replayed_frames'] and report['paused_periods'] >= 6, report
        report = probe(CHORD)
        for field, strength in [('noodle_peak', 110), ('chord_peak', 174), ('survivor_peak', 64)]:
            assert math.isclose(report[field], .35 * (.25 * strength / 127) ** 2, rel_tol=1e-5), (field, report)
        for lookahead in (0, 2, 20):
            report = probe(LIMITED % lookahead)
            right = .5 * (.2 + .35 * .2) / (.8 + .35 * .4)
            for field, expected in [('along_left', .5), ('along_right', right), ('along_released', .125)]:
                assert math.isclose(report[field], expected, rel_tol=1e-4), (lookahead, field, report)
        print('monitor: delayed attack, shared chord, independent lifts and live master limiting over a sounding score passed')


if __name__ == '__main__':
    check(Path(sys.argv[1]).resolve(strict=True))
