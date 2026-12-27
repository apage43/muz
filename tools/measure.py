#!/usr/bin/env python3
"""Measure warm/cold edits, live block deadlines and streamed capture on Linux.

Example: python3 tools/measure.py before.json --fixture 24 --mode edits --runs 2
Repeat with a new output and --compare before.json. Keep the same affinity,
thread count and machine settings. P95 uses nearest rank (max for five runs).
Each observation starts a fresh release process; warm means a prior compiled
score, not warm JIT code. Linux peak RSS is process high water, not the size
of captured audio. The unpaced live timer covers sound.step, including strip
meter outputs, not setup, callback wakeup, driver latency or playback. For
paced output run tools/check-engine.py build/bmz separately after make studio
and make -C pkg/host fixtures. Neither test qualifies a real device or DAW.
"""

import argparse
from array import array
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import wave

from check import MEASURE, ROOT, environment, git

FIXTURES = ('8', '24', '48', 'long', 'generated')
MODES = ('edits', 'live', 'capture')
EDITS = ('comment', 'note', 'table', 'tempo')
RATE = 48000
BLOCK = 256
WORKER = ROOT / 'build/bmz-measure'
PROBE = ROOT / 'build/host/fixtures/Probe.clap'
# Six independent, function-generated 48-bar phrases. The checks force
# evaluation and traversal even though only the eight routed tracks sound.
GENERATED = '''let scale_steps = [60, 64, 67, 69, 74, 71, 65]
fn phrase(v) = seq(map(range(384), fn(i) => note(scale_steps[(i + v) % len(scale_steps)], 0.5beats)))
fn accent(pat, v) = from_notes(map(notes(pat), fn(n) => merge(n, {velocity: 0.7 + 0.1 * sin(n.at / 1beats + v)})), span(pat))
fn in_bar(pat, b) = len(filter(notes(pat), fn(n) => n.at >= b * 4beats && n.at < (b + 1) * 4beats))
'''


def tracks(size):
    return 48 if size == 'long' else 8 if size == 'generated' else int(size)


def score(size, edit='', short=False):
    count = tracks(size)
    bars = 120 if size == 'long' else 2 if short else 8
    tempo = 112 if edit == 'tempo' else 120
    lines = ['piece session_cost', 'meter 4/4', 'tail 0s']
    if size == 'long':
        lines += [f'tempo {tempo}bpm', 'form main:120']
    else:
        lift = 1 if short else 2
        lines += [f'tempo {tempo}bpm, lift#1: ramp({tempo}bpm -> 144bpm)', f'form start:{bars - lift} lift:{lift}']
    if edit == 'comment':
        lines.append('// Editorial change before all instruments and parts')
    gain = 0.6 if edit == 'table' else 0.4
    lines.extend(['patch shaped() : Instrument {', f'  let table = [[-1.0, -0.4], [1.0, {gain}]]',
                  '  out stereo(shape(osc.sine(note.freq), table))', '}'])
    pitches = ('c4', 'e4', 'g4', 'a4', 'd5', 'b4', 'f4')
    for i in range(count - 1):
        music = []
        for b in range(bars):
            if i == count - 2 and b == bars - 1:
                notes = 'd4:w' if edit == 'note' else 'c4:w'
            elif size == 'long' and i == 1 and b:
                notes = 'r:w'
            elif i < 2 or size == 'long':
                notes = pitches[(i + b) % 7] + ':w'
            else:
                notes = ' '.join(pitches[(i + b + n) % 7] + ':e' for n in range(8))
            music.append(notes)
        lines.append('part voice_%d : Mono { score { | %s | } }' % (i, ' | '.join(music)))
    lines.append('bus group = [fx.gain()] -> master')
    for i in range(count):
        device = {1: 'sampler.zones([{path: "tone.wav", keys: [0, 127], root: C4}])',
                  2: 'synth.string_instrument()'}.get(i, 'shaped()')
        insert = 'plugin("latency_probe")' if i == 0 else 'fx.gain()'
        route = 'master' if i % 2 else 'group'
        lines.append(f'track layer_{i} = voice_{max(0, i - 1)} -> {device} -> {insert} -> {route} @ -36dB')
    if size == 'generated':
        lines.append(GENERATED)
        for voice in range(6):
            name = f'generated_{voice}'
            lines.extend([f'let {name} = accent(phrase({voice}), {voice})', f'check span({name}) == 192beats'])
            for bar in range(44, 52):
                lines.append(f'check in_bar({name}, {bar}) == {8 if bar < 48 else 0}')
    lines.append('check master: true_peak(< -1dBTP)')
    return '\n'.join(lines) + '\n'


def prepare(root):
    # An integer triangle and decay; no recordings or user libraries.
    length = 4 * RATE
    samples = array('h', ((abs(i % 192 - 96) - 48) * 300 * (length - i) // length for i in range(length)))
    with wave.open(str(root / 'tone.wav'), 'wb') as wav:
        wav.setparams((1, 2, RATE, 0, 'NONE', 'not compressed'))
        wav.writeframes(samples)
    settings = {'latency_probe': {'path': str(PROBE.resolve(strict=True)), 'class': 'Probe Effect'}}
    (root / 'plugins.json').write_text(json.dumps(settings))


def observe(root, env, size, mode):
    # wait4 gives the peak of this child (including reaped children), unlike
    # RUSAGE_CHILDREN, which can keep a previous build's larger maximum.
    with tempfile.TemporaryFile(dir=root) as out:
        with subprocess.Popen([WORKER], cwd=root, env=dict(env, BMZ_MEASURE=mode, BMZ_PROBE_FAULT='settle'),
                              stdin=subprocess.DEVNULL, stdout=out) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
        if child.returncode:
            raise ValueError(f'{size}.{mode}: measurement failed (exit {child.returncode})')
        out.seek(0)
        row = json.load(out)
    row['peak_kib'] = usage.ru_maxrss
    if row['tracks'] != tracks(size) or row['frames'] <= 0 or row['latency'] != (5 if mode == 'live' else 6):
        raise ValueError(f'{size}.{mode}: wrong fixture dimensions or bypassed delay probe')
    if mode == 'live':
        if not (0 < row['p50_ns'] <= row['p95_ns'] <= row['p99_ns'] <= row['max_ns'] == row['worst'][0]['ns']
                and 0 <= row['overruns'] <= row['blocks'] and row['peak'] > 0):
            raise ValueError('Invalid live observations')
    if mode in ('live', 'capture'):
        # A stationary latency priming quantum precedes the output grid.
        if row['blocks'] != 1 + math.ceil(row['frames'] / BLOCK):
            raise ValueError('Incomplete producer timings')
        if size == 'long' and row['frames'] != 240 * RATE:
            raise ValueError('Long fixture did not cover four minutes')
    if mode == 'capture':
        if not (0 < row['final_signal_bytes'] <= row['max_signal_bytes'] <= BLOCK * 8
                and row['max_signal_bytes'] <= row['master_capacity_bytes'] <= 2 * BLOCK * 8
                and row['stem_capacity_bytes'] == 0
                and len(row['telemetry']) == 9 and all(math.isfinite(v) for v in row['telemetry'])
                and row['telemetry'][2] == row['true_peak'] < -1):
            raise ValueError('Invalid capture or telemetry')
    return row


def run(root, env, size, mode, short):
    source = root / 'piece.mz'
    base = score(size, short=short)
    if mode != 'edits':
        source.write_text(base)
        return {mode: observe(root, env, size, mode)}
    (root / 'base.mz').write_text(base)
    result = {}
    for edit in EDITS:
        source.write_text(score(size, edit, short))
        warm, cold = (observe(root, env, size, kind) for kind in ('warm', 'cold'))
        # Locations in diagnostics can include this run's scratch directory:
        # compare within the pair, not against a different checkout or root.
        if warm.pop('identity') != cold.pop('identity') or warm['frames'] != cold['frames']:
            raise ValueError(f'{size}.{edit}: incremental and cold results differ')
        if cold['reused_parts'] or (edit == 'note' and not 0 < warm['reused_parts'] < tracks(size) - 1):
            raise ValueError(f'{size}.{edit}: wrong reuse of prior score')
        result[edit + '.warm'] = warm
        result[edit + '.cold'] = cold
    return result


def timed(key):
    return key.endswith(('_ns', '_kib')) or key == 'overruns'


def summary(rows):
    if not rows or any(row.keys() != rows[0].keys() for row in rows):
        raise ValueError('Missing measurements')
    result = {}
    for key in rows[0]:
        values = [row[key] for row in rows]
        if key == 'worst':
            result[key] = values  # Per-run, with the original block start.
        elif timed(key):
            ordered = sorted(values)
            n = len(ordered)
            result[key] = {'runs': values, 'p50': ordered[math.ceil(0.5 * n) - 1],
                           'p95': ordered[math.ceil(0.95 * n) - 1]}
        else:
            if any(v != values[0] for v in values):
                raise ValueError(f'Non-reproducible {key}')
            result[key] = values[0]
    return result


def compare(base, report):
    if base['machine'] != report['machine'] or base['protocol'] != report['protocol']:
        raise ValueError('Incompatible machine, build settings or measurement protocol')
    findings = []
    for name, data in report['measurements'].items():
        if name not in base['measurements']:
            raise ValueError(f'Missing baseline for {name}')
        old = base['measurements'][name]
        for key, current in data.items():
            if key == 'worst':
                continue
            if key not in old:
                findings.append(f'{name} {key}: no baseline')
            elif timed(key):
                before = old[key]
                limit = before['p95'] + 2 * (before['p95'] - before['p50'])
                if current['p95'] > limit:
                    findings.append(f"{name} {key}: p95 {current['p95']} > review threshold {limit}")
            elif current != old[key]:
                findings.append(f'{name} {key} changed')
    return findings


def digest(path):
    h = hashlib.sha256()
    with path.open('rb') as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b''):
            h.update(chunk)
    return h.hexdigest()


def machine(env):
    model = next(line.split(':', 1)[1].strip() for line in Path('/proc/cpuinfo').read_text().splitlines()
                 if line.startswith('model name'))
    cpus = sorted(os.sched_getaffinity(0))
    governors = [Path(f'/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_governor') for i in cpus]
    return {'cpu': model, 'affinity': cpus, 'kernel': platform.release(), 'arch': platform.machine(),
            'governors': [g.read_text().strip() if g.exists() else None for g in governors],
            'blood_sha256': digest(ROOT / '.tools/blood/blood'),
            'threads': env.get('BLOOD_THREADS', 'auto'), 'profile': 'release', 'sample_rate': RATE,
            'block': BLOCK, 'deadline_ns': BLOCK * 1e9 / RATE, 'interactive_target_ns': BLOCK * 0.75e9 / RATE}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('output', type=Path, nargs='?', help='new JSON report; existing files never replaced')
    parser.add_argument('--compare', type=Path, help='review p95 and deterministic output against another report')
    parser.add_argument('--fixture', choices=FIXTURES, action='append')
    parser.add_argument('--mode', choices=MODES, action='append')
    parser.add_argument('--runs', type=int, help='default: 20 edit repetitions, 5 live and capture')
    parser.add_argument('--smoke', action='store_true', help='gate only: prebuilt helper, short fixtures, no published report')
    args = parser.parse_args()
    if args.smoke:
        if any(v is not None for v in (args.output, args.runs, args.mode, args.fixture, args.compare)):
            parser.error('--smoke must be used alone')
    elif not args.output or args.output.exists():
        parser.error('choose a new output path')
    if args.runs is not None and args.runs < 1:
        parser.error('--runs must be positive')
    with tempfile.TemporaryDirectory(prefix='bmz-cost-', dir='/tmp') as scratch:
        root = Path(scratch)
        env = environment(root)
        if 'BLOOD_THREADS' in os.environ:
            env['BLOOD_THREADS'] = os.environ['BLOOD_THREADS']
        if not args.smoke:
            for command in (['make', 'load', 'worker'], ['make', '-C', 'pkg/host', 'fixtures'], MEASURE):
                subprocess.run(command, cwd=ROOT, env=env, check=True, stdin=subprocess.DEVNULL)
        prepare(root)
        measurements = {}
        if args.smoke:
            # Compile and prepare the expensive shapes without rendering
            # the four-minute song or publishing scaled-down timing data.
            for size in ('24', '48', 'long'):
                (root / 'piece.mz').write_text(score(size))
                row = observe(root, env, size, 'cold')
                if size == 'long' and row['frames'] != 240 * RATE:
                    raise ValueError('Long fixture is not four minutes')
                if size != 'long' and not 15 * RATE < row['frames'] < 16 * RATE:
                    raise ValueError('Missing acceleration over the last two bars')
        report = {} if args.smoke else {
                  'protocol': 'bmz.session-cost.v1', 'machine': machine(env),
                  'engine': git('rev-parse', 'HEAD').strip(), 'dirty': bool(git('status', '--porcelain')),
                  'executable_sha256': digest(WORKER),
                  'measurements': measurements}
        base = json.loads(args.compare.read_text()) if args.compare else None
        if base is not None:
            compare(base, report)  # Reject incompatible machines before a long run.
        for size in dict.fromkeys(args.fixture or (('8', 'generated') if args.smoke else FIXTURES)):
            for mode in dict.fromkeys(args.mode or MODES):
                if args.smoke and size == 'generated' and mode != 'edits':
                    continue
                count = 1 if args.smoke else args.runs or (20 if mode == 'edits' else 5)
                print(f'{size} {mode} × {count}', file=sys.stderr, flush=True)
                rows = [run(root, env, size, mode, args.smoke) for _ in range(count)]
                for key in rows[0]:
                    measurements[f'{size}.{key}'] = summary([r[key] for r in rows])
                if mode == 'live':
                    print(f"producer blocks/run={rows[0][mode]['blocks']} "
                          f"p99_ns={[r[mode]['p99_ns'] for r in rows]} overruns={[r[mode]['overruns'] for r in rows]}",
                          file=sys.stderr)
        if base is not None:
            report['review'] = compare(base, report)
            for finding in report['review']:
                print(finding, file=sys.stderr)
        if not args.smoke:
            text = json.dumps(report, indent=2, sort_keys=True, allow_nan=False)
            with args.output.open('x') as out:
                out.write(text + '\n')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        sys.exit(f'measure: {error}')
