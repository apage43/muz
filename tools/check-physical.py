#!/usr/bin/env python3
"""Independent dry-string truth, solo and control-lint probes on BMZ float stems.

Usage: python3 tools/check-physical.py build/bmz (Linux, NumPy). These are
numerical regression gates, not a substitute for listening to the études.
"""

import argparse
from pathlib import Path
import runpy
import subprocess
import tempfile

import numpy as np

from check import ROOT, environment

RATE = 48000
FAMILIES = {'violin': ('a4', 69), 'viola': ('d4', 62), 'cello': ('d3', 50), 'contrabass': ('d2', 38)}
WAV = runpy.run_path(str(ROOT / 'tools/check-record.py'))['wav']


def rms(x, axis=None):
    return np.sqrt(np.mean(x * x, axis=axis))


def db(x):
    return 20 * np.log10(np.maximum(x, 1e-12))


def require(name, **checks):
    failures = [f'{key}={value:.5g} outside [{lo}, {hi}]' for key, (value, lo, hi) in checks.items()
                if not (np.isfinite(value) and lo <= value <= hi)]
    if failures:
        raise ValueError(name + ': ' + '; '.join(failures))


def pitch(x, rate, expected):
    # Locate the fundamental, not necessarily the tallest harmonic. Test
    # the *energy* at the candidate as well so silence and octaves fail.
    n = 1 << (len(x) * 4 - 1).bit_length()
    window = np.hanning(len(x))
    spectrum = np.abs(np.fft.rfft(x * window, n))
    lo, hi = int(expected * 0.90 * n / rate), int(expected * 1.1 * n / rate)
    i = lo + np.argmax(spectrum[lo:hi + 1])
    a, b, c = np.log(np.maximum(spectrum[i - 1:i + 2], 1e-24))
    step = 0.5 * (a - c) / (a - 2 * b + c) if 2 * b > a + c else 0.0
    hz = (i + step) * rate / n
    fundamental = spectrum[i] / max(spectrum.max(), 1e-24)
    partials = np.arange(2, 13) * hz
    bins = np.rint(partials * n / rate).astype(int)
    strength = max(spectrum[j - 3:j + 4].max() for j in bins) / max(spectrum.max(), 1e-24)
    return hz, fundamental, strength


def click(stereo, rate):
    # Either channel may tear. Measure the second finite difference against
    # its *local* 10 ms level, including both sides of note transitions.
    half = rate // 200
    energy = np.vstack((np.zeros(2), np.cumsum(stereo * stereo, axis=0)))
    i = np.arange(1, len(stereo) - 1)
    lo, hi = np.maximum(0, i - half), np.minimum(len(stereo), i + half)
    level = np.sqrt((energy[hi] - energy[lo]) / (hi - lo)[:, None])
    active = level >= max(10 ** (-62 / 20), level.max() * 0.01)
    if not active.any():
        return np.nan
    return (np.abs(np.diff(stereo, n=2, axis=0)) / (level + 1e-4))[active].max()


def spectra(x, rate, size):
    count = size * rate // RATE
    segments = np.lib.stride_tricks.sliding_window_view(x, count)[::count // 2]
    power = abs(np.fft.rfft(segments * np.hanning(count))) ** 2
    return np.fft.rfftfreq(count, 1 / rate), power


def bands(freq, power, centers):
    # Overlapping third-octave power density; a harmonic is not by itself
    # evidence of a high-Q metallic resonance.
    step = freq[1]
    width = 2 ** (1 / 6)
    return np.stack([power[..., int(c / width / step):int(np.ceil(c * width / step)) + 1].mean(axis=-1)
                     for c in centers], axis=-1)


def resonance(stereo, rate):
    freq, left = spectra(stereo[:, 0], rate, 4096)
    _, right = spectra(stereo[:, 1], rate, 4096)
    power = bands(freq, left + right, np.geomspace(500, 4000, 19))
    ratio = power.max(axis=1) / np.maximum(np.median(power, axis=1), 1e-24)
    return np.percentile(10 * np.log10(np.maximum(ratio, 1e-24)), 95)


def color(x, rate):
    freq, frames = spectra(x, rate, 8192)
    power = frames.mean(axis=0)
    valid = (freq >= 20) & (freq <= 20000)
    centroid = np.average(freq[valid], weights=power[valid])
    centers = np.geomspace(150, 6000, 96)
    envelope = bands(freq, power, centers)
    return centroid, centers[np.argmax(envelope)]


def zipper(x, rate, f0):
    # Welch-averaged Blackman-Harris spectra. Guard harmonic main lobes
    # and the slow pitch motion, but leave gaps for staircase images.
    n = 16384
    t = np.arange(n) * (2 * np.pi / n)
    window = 0.35875 - 0.48829 * np.cos(t) + 0.14128 * np.cos(2*t) - 0.01168 * np.cos(3*t)
    frames = np.lib.stride_tricks.sliding_window_view(x, n)[::n // 2]
    power = (abs(np.fft.rfft(frames * window)) ** 2).mean(axis=0)
    f = np.fft.rfftfreq(n, 1 / rate)
    partial = np.rint(f / f0) * f0
    guard = np.clip(0.02 * partial, 5.5 * rate / n, 0.32 * f0 + rate / n)
    harmonic = (np.abs(f - partial) <= guard) & (partial >= f0)
    spare = (~harmonic) & (f >= 1500) & (f <= 0.48 * rate)
    return 10 * np.log10(max(1e-24, power[spare].max()) / max(1e-24, power[harmonic].max()))


def solo(name, stereo, rate, midi):
    # Held for 1.5 s followed by a half-second rest. Stay well clear of
    # the attack and lift for steady-state intonation and timbre.
    steady = stereo[rate // 4:rate * 5 // 4]
    mid = steady.mean(axis=1)
    side = (steady[:, 0] - steady[:, 1]) * 0.5
    expected = 440 * 2 ** ((midi - 69) / 12)
    hz, fundamental, partials = pitch(mid, rate, expected)
    cents = 1200 * np.log2(hz / expected)
    level = rms(mid)
    # Low strings need at least a period to distinguish a level step from
    # the ordinary envelope of one cycle. At A4 and D4 this remains 5 ms.
    width = max(rate // 200, round(rate / expected))
    levels = rms(steady[:len(steady) // width * width].reshape(-1, width, 2), axis=(1, 2))
    jumps = np.abs(np.diff(db(levels))).max()
    tears = click(stereo, rate)
    ring = resonance(steady, rate)
    image = db(level / max(rms(side), 1e-12))
    # At least one settled period must recur. The fractional lag matters
    # on a bright string: integer rounding decorrelates its upper partials.
    period = rate / hz
    k = int(period)
    previous = mid[:-k-1]
    following = mid[k:-1] * (k + 1 - period) + mid[k+1:] * (period - k)
    clarity = np.mean(previous * following) / max(1e-24, rms(previous) * rms(following))
    first = np.flatnonzero(np.max(np.abs(stereo), axis=1) > max(level * 0.05, 1e-5))
    delay = 1000 * first[0] / rate if len(first) else np.nan
    # Subsonic DC/pressure steps in a sustained bow, not its natural attack.
    freq, power = spectra(mid, rate, 16384)
    rumble = db(np.sqrt(power[:, freq < 25].sum(axis=1) / np.maximum(power.sum(axis=1), 1e-24)).max())
    require(name, rms=(level, 0.005, 1), cents=(cents, -15, 15), fundamental_db=(db(fundamental), -40, 0),
            onset_ms=(delay, 0, 45), clarity=(clarity, 0.85, 1.000001), subsonic_db=(rumble, -240, -8),
            overtone_db=(db(partials), -35, 0), click=(tears, 0, 4),
            level_step_db=(jumps, 0, 12), resonance_db=(ring, 0, 36))
    print(f'{name}: rms={level:.4f} error={cents:+.2f}c mid/side={image:.1f}dB '
          f'onset={delay:.2f}ms clarity={clarity:.3f} sub={rumble:.1f}dB '
          f'click={tears:.2f} step={jumps:.1f}dB resonance={ring:.1f}dB', flush=True)
    return (hz, *color(mid, rate))


def parity(name, a, b):
    cents = 1200 * np.log2(b[0] / a[0])
    centroid = 100 * (b[1] / a[1] - 1)
    peak = 100 * (b[2] / a[2] - 1)
    require(name, drift_cents=(cents, -8, 8), centroid_pct=(centroid, -12, 12), resonance_pct=(peak, -12, 12))
    print(f'{name} 48/96 kHz: pitch={cents:+.2f}c centroid={centroid:+.1f}% resonance={peak:+.1f}%')


def render(binary, root, env, tag, lines, ids, rate=RATE, beats=4, tempo=120):
    header = f'piece physical\nmeter {beats}/4\ntempo {tempo}bpm\nform a:1\ntail 0s\n'
    (root / 'probe.mz').write_text(header + '\n'.join(lines) + '\n')
    command = [binary, 'stems', 'probe.mz', '--no-daemon', '--fresh', '--format', 'wav', '--out-dir', tag,
               '--sample-rate', str(rate), '--block-size', '256']
    subprocess.run(command, env=env, cwd=root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, check=True)
    result = {}
    for name in ids:
        raw = WAV((root / tag / (name + '.wav')).read_bytes(), rate * beats * 60 // tempo, rate, 32)
        pcm = np.frombuffer(raw, dtype='<f4').reshape(-1, 2).astype(np.float64)
        if not np.isfinite(pcm).all() or not pcm.any():
            raise ValueError(f'{tag}/{name}: nonfinite or silent stem')
        result[name] = pcm
    return result


def instrument(family, variant=0, seed=0, extra=''):
    return (f'synth.string_instrument(family = "{family}", tier = "standard", body_variant = {variant}, '
            f'seed = {seed}, vibrato_depth = 0c, dynamic = 70%{extra})')


def sustained(binary, root, env, rate, variants):
    lines, ids = [], {}
    for family, (note, midi) in FAMILIES.items():
        if rate != RATE and family not in ('cello', 'violin'):
            continue
        lines.append(f'part bow_{family} : Mono {{ score {{ | {note}:h.@down@mf r:q | }} with gate(100%) }}')
        for variant in variants:
            name = f'{family}_{variant}'
            ids[name] = midi
            device = instrument(family, variant, variant)
            lines.append(f'track {name} = bow_{family} -> {device} -> master')
    stems = render(binary, root, env, 'solo' + str(rate), lines, ids, rate)
    values = {}
    for name, midi in ids.items():
        values[name] = solo(name + f'/{rate}', stems[name], rate, midi)
        if not name.endswith('_0') and np.array_equal(stems[name], stems[name.rsplit('_', 1)[0] + '_0']):
            raise ValueError(f'{name}: instrument variation had no effect')
    return values


def solo_image(binary, root, env):
    # Directional radiation varies by partial and fingering. The stereo
    # requirement is for the complete dry register traversal, not every
    # stationary open-string note. Each pitch sounds for exactly 600 ms.
    opens = {'violin': (55, 62, 69, 76), 'viola': (48, 55, 62, 69),
             'cello': (36, 43, 50, 57), 'contrabass': (28, 33, 38, 43)}
    names = 'c c# d d# e f f# g g# a a# b'.split()
    lines = []
    for family, tuning in opens.items():
        pitches = [o + step for o in tuning for step in (2, 5, 9)]
        notes = ' '.join(f'{names[p % 12]}{p // 12 - 1}:q' for p in pitches)
        lines.append(f'part arc_{family} : Mono {{ score {{ | ({notes}) | }} with gate(100%) }}')
        lines.append(f'track {family} = arc_{family} -> synth.string_instrument(family = "{family}", vibrato_depth = 18c) -> master')
    stems = render(binary, root, env, 'image', lines, opens, beats=12, tempo=100)
    for name, stereo in stems.items():
        mid, side = stereo[:, 0] + stereo[:, 1], stereo[:, 0] - stereo[:, 1]
        ratio = db(rms(mid) / max(1e-12, rms(side)))
        require(name + ' dry slur', mid_side_db=(ratio, np.nextafter(0.0, 1.0), 240),
                speaking=(rms(stereo.reshape(12, -1, 2), axis=(1, 2)).min(), 0.005, 1))
        print(f'{name} 12-note dry slur: mid/side={ratio:+.2f}dB')


def gestures(binary, root, env):
    # Match the dry player, register and dynamic; only the articulation or
    # moving control changes. A disconnected control cannot pass as smooth.
    lines = ['part picked : Mono { score { | c2:w@pizz@mf | } }',
             'part held : Mono { score { | a4:w@down@mf | } }',
             'part phrase : Mono { score { | (a4:q@down@mp b4:q) a4~:q@down a4:q@up@f | } }',
             'track pluck = picked -> ' + instrument('cello') + ' -> master',
             'track muted = picked -> ' + instrument('cello', extra=', mute_grams = 15') + ' -> master',
             'track turn = phrase -> ' + instrument('violin') + ' -> master']
    dry = instrument('violin', extra=', contact = 35%, rosin = 0')
    lines += [f'track fixed = held -> {dry} -> master', f'track sweep = held -> {dry} -> master',
              'automate sweep.instrument.contact = curve([[0beats, 0.35], [0.9beats, 0.35], [3.1beats, 0.70], [4beats, 0.70]], "linear")']
    audio = render(binary, root, env, 'gesture', lines, ('pluck', 'muted', 'turn', 'fixed', 'sweep'))
    attack = rms(audio['pluck'][:RATE // 10])
    decay = rms(audio['pluck'][RATE:RATE + RATE // 10])
    muted = rms(audio['muted'][RATE:RATE + RATE // 10])
    require('plucked C2', attack=(attack, 0.005, 1), ring=(decay, 1e-6, 0.8 * attack), damped=(muted, 0, decay))
    turn = audio['turn']
    tears = click(turn, RATE)
    require('slur and bow reversal', click=(tears, 0, 4),
            speaking=(rms(turn.reshape(4, RATE // 2, 2), axis=(1, 2)).min(), 0.005, 1))
    sweep = audio['sweep']
    spurs = zipper(sweep[int(0.45 * RATE):int(1.55 * RATE)].mean(axis=1), RATE, 440)
    delta = rms(sweep[RATE:] - audio['fixed'][RATE:]) / rms(sweep[RATE:])
    require('contact sweep', movement=(delta, 0.001, 10), sideband_dbc=(spurs, -240, -55), click=(click(sweep, RATE), 0, 4))
    print(f'Pluck rms={attack:.4f} after 1s={decay:.5f} muted={muted:.5f}; bow change click={tears:.2f}; '
          f'contact sweep Δ={delta:.4f}, worst inharmonic sideband above 1.5 kHz={spurs:.1f}dBc')


def negative_controls():
    # Isolated test tones, not recordings. Require an actual rejection by
    # each detector, not simply a finite reading from the shipped engine.
    t = np.arange(2 * RATE) / RATE
    pure = np.sin(2 * np.pi * 440 * t) * 0.1
    stereo = np.column_stack((pure, pure))
    stereo[RATE, 1] += 0.8
    if click(stereo, RATE) <= 4:
        raise ValueError('missed a one-channel sample tear')
    ringing = np.sin(2 * np.pi * 2080 * t)
    if resonance(np.column_stack((ringing, ringing)), RATE) <= 36:
        raise ValueError('missed an isolated resonance')
    staircase = pure * (0.5 + 0.4 * np.sin(2 * np.pi * 10 * np.floor(t * 1500) / 1500))
    if zipper(staircase, RATE, 440) <= -55 or zipper(pure, RATE, 440) > -55:
        raise ValueError('zipper control discrimination failed')
    try:
        parity('rate drift', (440, 1000, 1800), (445, 1000, 1800))
    except ValueError:
        pass
    else:
        raise ValueError('missed sample-rate pitch drift')
    for name, data in [('sine', pure), ('detuned', np.sin(2 * np.pi * 452 * t) + 0.2 * np.sin(2 * np.pi * 904 * t)),
                       ('scrape', np.random.default_rng(0).normal(0, 0.1, len(t)))]:
        try:
            solo(name, np.column_stack((data, data)), RATE, 69)
        except ValueError:
            continue
        raise ValueError(f'accepted {name} as a solo violin')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error('assertions must be enabled for WAV validation')
    binary = args.binary.resolve(strict=True)
    negative_controls()
    with tempfile.TemporaryDirectory(prefix='bmz-physical-', dir='/tmp') as directory:
        root = Path(directory)
        env = environment(root)
        normal = sustained(binary, root, env, RATE, range(8))
        high = sustained(binary, root, env, 2 * RATE, range(1))
        for name, row in high.items():
            parity(name, normal[name], row)
        gestures(binary, root, env)
        solo_image(binary, root, env)
    print('Physical gates passed: four families × eight bodies, pluck, damping, bow change, sweep and sample-rate parity')


if __name__ == '__main__':
    main()
