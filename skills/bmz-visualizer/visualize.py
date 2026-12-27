#!/usr/bin/env python3
"""Draw a title-free PNG sequence and matching master from one BMZ stem pass."""

import argparse
from bisect import bisect_right
from colorsys import hsv_to_rgb
from contextlib import ExitStack
from hashlib import sha256
import json
import math
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import zlib


def bmz(args, command, *options):
    proc = subprocess.run([args.bmz, command, args.piece, '--json', *options],
                          stdin=subprocess.DEVNULL, capture_output=True)
    if proc.returncode:
        raise ValueError(f'bmz {command} failed (exit {proc.returncode}); inspect it privately with --json')
    return json.loads(proc.stdout)


def clock(score, receipt, fps):
    if (receipt['schema'] != 'bmz.stems/1' or receipt['preview'] or receipt['lost'] or
            receipt['fallback'] or receipt['identity'] != score['recording_identity'] or
            receipt['revision'] != score['revision'] or receipt['change'] != score['change']):
        raise ValueError('incomplete, substituted or stale performance; recheck the source and render again')
    rate, start, end = receipt['sample_rate'], receipt['start'], receipt['end']
    if not 0 <= start < end or end - start != receipt['frames']:
        raise ValueError('incorrect recorded interval')

    def at(seconds):
        return math.floor(seconds * rate + 0.5)

    timeline = score['timeline']
    form = []
    chords = []
    roots = ['C', 'Cs', 'D', 'Eb', 'E', 'F', 'Fs', 'G', 'Ab', 'A', 'Bb', 'B']
    for index, section in enumerate(timeline['sections']):
        when = at(section['start_s'])
        form.append([when, index])
        chords.append([when, -1, 0])
        for chord in section['harmony']:
            root = -1 if chord['root'] is None else roots.index(chord['root'])
            chords.append([at(chord['at_s']), root, len(chord['intervals_semitones'] or [])])
    beats = [[at(beat['start_s']), i, bar['meter']['beats'], bar['meter']['unit']]
             for bar in timeline['bars'] for i, beat in enumerate(bar['beats'])]
    accents = [at(point['time_s']) for lane in timeline['automations'] for point in lane['waypoints']]
    players = {plan['name']: plan for plan in score['performed'].values()}
    players.update(score['target_performances'])
    tones = []
    sources = []
    mix = None
    for item in receipt['files']:
        if item['id'] == 'master':
            mix = item
            continue
        layer = len(sources)
        sources.append(item)
        player = score['track_performances'].get(item['id'])
        if player is None:  # Bus taps have audio but no performed part.
            continue
        plan = players[player]
        accents.extend(at(event['time_s']) for event in plan['gestures'])
        for note in plan['tones']:
            onset, release = at(note['onset_s']), at(note['release_s'])
            if release > start and onset < end:
                tones.append([onset, release, note['pitch_midi'], note['velocity'], layer])
    if not sources or mix is None:
        raise ValueError('need at least one non-master tap and the same-pass master')
    return dict(rate=rate, start=start, end=end, fps=fps, frames=((end - start) * fps + rate - 1) // rate,
                sections=form, beats=beats, harmony=chords, accents=sorted(accents), notes=sorted(tones),
                taps=len(sources)), sources, mix


class Stereo:
    """Read only the current video interval; verify the captured float WAV as we go."""

    def __init__(self, stream, item, timing):
        self.stream = stream
        self.hasher = sha256()
        self.expected = item['file_sha256']
        header = self.read(12)
        if header[:4] != b'RIFF' or header[8:] != b'WAVE':
            raise ValueError('expected RIFF/WAVE')
        rate = timing['rate']
        valid = False
        while True:
            tag, size = struct.unpack('<4sI', self.read(8))
            if tag == b'data':
                if not valid or size != 8 * (timing['end'] - timing['start']):
                    raise ValueError('stem rate, format or length differs from the recording')
                break
            raw = self.read(size + size % 2)
            if tag == b'fmt ':
                valid = struct.unpack_from('<HHIIHH', raw) == (3, 2, rate, 8 * rate, 8, 32)
        self.level = 0.0
        self.rate = rate

    def read(self, n):
        data = self.stream.read(n)
        if len(data) != n:
            raise ValueError('truncated BMZ audio')
        self.hasher.update(data)
        return data

    def envelope(self, size):
        samples = self.read(size * 8)
        energy = sum(l * l + r * r for l, r in struct.iter_unpack('<ff', samples))
        if not math.isfinite(energy):
            raise ValueError('non-finite stem samples')
        rms = math.sqrt(energy / (size * 2))
        target = min(1.0, math.sqrt(rms * 3.0))
        tau = 0.012 if target > self.level else 0.21
        self.level += (target - self.level) * -math.expm1(-size / (tau * self.rate))
        return self.level

    def finish(self):
        if self.stream.read(1) or self.hasher.hexdigest() != self.expected:
            raise ValueError('stem content differs from the recording')


def chunk(tag, data):
    return struct.pack('>I', len(data)) + tag + data + struct.pack('>I', zlib.crc32(data, zlib.crc32(tag)))


class Canvas:
    def __init__(self, width, height):
        self.w, self.h = width, height
        self.unit = min(width, height)
        self.stride = 1 + width * 3
        self.pixels = bytearray(b'\0' + bytes((10, 16, 26)) * width) * height

    def light(self, angle, distance, radius, hue, brightness):
        x = round(self.w / 2 + math.cos(angle) * distance * self.unit)
        y = round(self.h / 2 + math.sin(angle) * distance * self.unit)
        r = max(1, round(self.unit * radius))
        rgb = bytes(round(c * 255) for c in hsv_to_rgb(hue % 1, 0.56, min(brightness, 0.88)))
        for dy in range(-r, r + 1):
            dx = math.isqrt(r * r - dy * dy)
            left, right = max(0, x - dx), min(self.w, x + dx + 1)
            if left < right and 0 <= y + dy < self.h:
                a = (y + dy) * self.stride + 1 + 3 * left
                self.pixels[a:a + 3 * (right - left)] = rgb * (right - left)

    def save(self, dest):
        header = struct.pack('>IIBBBBB', self.w, self.h, 8, 2, 0, 0, 0)
        dest.write_bytes(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', header) +
                         chunk(b'IDAT', zlib.compress(self.pixels, 2)) + chunk(b'IEND', b''))


def draw(target, timing, taps, size):
    rate, fps, start = timing['rate'], timing['fps'], timing['start']
    active, cursor = [], 0
    notes = timing['notes']
    positions = {key: [row[0] for row in timing[key]] for key in ('sections', 'beats', 'harmony')}

    def current(key, when, default):
        i = bisect_right(positions[key], when) - 1
        return timing[key][i] if i >= 0 else default

    with (target / 'levels.jsonl').open('w', encoding='ascii') as log:
        for i in range(timing['frames']):
            a = start + i * rate // fps
            b = min(timing['end'], start + (i + 1) * rate // fps)
            levels = [tap.envelope(b - a) for tap in taps]
            log.write(json.dumps([a, b, *[round(x, 6) for x in levels]]) + '\n')
            canvas = Canvas(*size)
            _, section = current('sections', a, [0, 0])
            _, root, density = current('harmony', a, [0, -1, 0])
            attack, beat, count, unit = current('beats', a, [-rate, 0, 1, 4])
            pulse = math.exp(-(a - attack) / (rate * 0.16))
            hue = 0.48 + 0.09 * section + (root / 12 if root >= 0 else 0)
            phase = math.tau * (a / rate * 0.021 + 0.06 * section)
            for j in range(count):
                lit = pulse if j == beat else 0
                canvas.light(math.tau * j / count - math.pi / 2, 0.441, 0.006 + 0.009 * lit,
                             hue + unit / 40, 0.28 + 0.4 * lit)
            for j, level in enumerate(levels):
                angle = phase + math.tau * j / len(levels)
                for k in range(12):
                    glow = max(0.0, min(1.0, level * 12 - k))
                    canvas.light(angle + 0.025 * k, 0.29 + 0.011 * k, 0.004 + 0.003 * glow,
                                 hue + j / len(levels), 0.18 + glow * 0.61)
            active = [note for note in active if note[1] > a]
            while cursor < len(notes) and notes[cursor][0] < b:
                active.append(notes[cursor])
                cursor += 1
            for onset, release, pitch, velocity, layer in active:
                fraction = max(0.0, (a - onset) / max(1, release - onset))
                angle = phase + math.tau * (pitch / 12 + fraction * 0.07)
                canvas.light(angle, 0.08 + 0.17 * min(1.0, max(0.0, pitch / 110)),
                             0.009 + 0.015 * velocity, hue + layer / len(levels),
                             0.33 + 0.25 * levels[layer] + 0.23 * (1 - fraction))
            event = bisect_right(timing['accents'], a)
            accent = math.exp(-(a - timing['accents'][event - 1]) / (rate * 0.18)) if event else 0
            canvas.light(0, 0, 0.028 + 0.007 * pulse + min(density, 8) * 0.002, hue, 0.28 + 0.24 * accent)
            canvas.save(target / f'{i + 1:06d}.png')


def render(args):
    if args.out.exists() or args.out.is_symlink():
        raise ValueError('choose a new output directory')
    score = bmz(args, 'eval')
    with tempfile.TemporaryDirectory(dir=args.out.parent) as scratch:
        work = Path(scratch).resolve()
        dest = work / 'sequence'
        dest.mkdir()
        selection = ['--section', args.section] if args.section else []
        receipt = bmz(args, 'stems', '--buses', '--format', 'wav', '--out-dir', work / 'audio', *selection)
        timing, sources, mix = clock(score, receipt, args.fps)
        with ExitStack() as stack:
            taps = [Stereo(stack.enter_context(Path(item['path']).open('rb')), item, timing) for item in sources]
            draw(dest, timing, taps, args.size)
            for tap in taps:
                tap.finish()
        master = Path(mix['path'])
        digest = sha256()
        with master.open('rb') as stream:
            while data := stream.read(1024 * 1024):
                digest.update(data)
        if digest.hexdigest() != mix['file_sha256']:
            raise ValueError('master differs from the recording')
        master.rename(dest / 'mix.wav')
        (dest / 'timing.json').write_text(json.dumps(timing, allow_nan=False) + '\n', encoding='ascii')
        dest.rename(args.out)
    print(f"{timing['frames']} PNG frames, {timing['taps']} stem envelopes, {timing['rate']} Hz stereo")


def dimensions(text):
    w, h = map(int, text.lower().split('x'))
    if not (64 <= min(w, h) and max(w, h) <= 4096):
        raise argparse.ArgumentTypeError('width and height must be 64..4096')
    return w, h


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('piece', type=Path)
    parser.add_argument('--bmz', default='bmz')
    parser.add_argument('--out', required=True, type=Path, help='new directory for images, mix and anonymous timing')
    parser.add_argument('--section', help='exact occurrence, e.g. a#2; default: whole piece')
    parser.add_argument('--size', type=dimensions, default='1280x720', metavar='WIDTHxHEIGHT')
    parser.add_argument('--fps', type=int, default=30)
    args = parser.parse_args()
    if not 1 <= args.fps <= 120:
        parser.error('--fps must be 1..120')
    try:
        render(args)
    except (ValueError, KeyError, struct.error) as error:
        sys.exit(f'visualizer: {error}')
    except OSError as error:
        sys.exit(f'visualizer: {error.strerror}; check the executable and output directory')
