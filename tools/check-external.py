#!/usr/bin/env python3
"""Qualify score-to-worker audio with the repository's two isolated probes."""

import json
from pathlib import Path
import runpy
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile


record = runpy.run_path(str(Path(__file__).with_name('check-record.py')))
Cli = record['Cli']
FLAGS = ('--no-daemon', '--fresh', '--profile', '--sample-rate=8000')
SCORE = '''piece outside
meter 7/4
tempo 97bpm
form a:1
tail 0s
part line in a : Poly { score { | c4:q@cc(1,50%)@ks(C2)@bend(-30c) d4:q r:w r:q | } }
patch detector() { out stereo(0, 0.25) }
track key = line -> detector() -> master @ 0dB
track lead = line -> {fmt}("lead_voice", p7 = 0.75) -> plugin("aux", id = "room", sidechain = "key", params = {Gain: 0.25}) -> master @ 0dB
automate lead.room.Gain = curve([[0, 0.25], [0.25beats, 0.75]], "step")
'''


def rejected(cli, *, fault='', words):
    output = cli.root / 'rejected.wav'
    output.unlink(missing_ok=True)
    result = subprocess.run([cli.exe, 'render', 'song.mz', '--no-daemon', '--fresh', '--json', '-o', output],
                            cwd=cli.root, env=cli.env | {'BMZ_PROBE_FAULT': fault}, input=b'',
                            capture_output=True, timeout=20)
    detail = (result.stdout + result.stderr).decode().lower()
    assert 0 < result.returncode < 128 and not output.exists(), (fault, result.returncode, detail)
    assert all(word in detail for word in words), detail


def swapped_module(cli, module, config, settings):
    # Swap at worker exec: after score preparation, before the first command.
    # Both images are valid modules of identical size. An ELF constructor
    # witnesses even a dlopen that never gets as far as factory discovery.
    original = module / 'Contents/x86_64-linux/Probe.so' if module.is_dir() else module
    alias = cli.root / ('Renamed' + module.suffix)
    target = alias / 'Contents/x86_64-linux/Other.so' if module.is_dir() else alias
    target.parent.mkdir(parents=True, exist_ok=True)
    image = original.read_bytes()
    target.write_bytes(image + b'A')
    replacement = cli.root / 'replacement'
    replacement.write_bytes(image + b'B')
    config.write_text(json.dumps({k: entry | {'path': str(alias)} for k, entry in settings.items()}))
    witness = cli.root / 'loaded'
    cli.env['BMZ_PROBE_LOADED'] = str(witness)
    worker = cli.root / 'bmz-host'
    real = worker.rename(cli.root / 'bmz-host.real')
    try:
        worker.write_text('#!/bin/sh\nset -eu\n' + shlex.join(['mv', str(replacement), str(target)]) +
                          '\nexec ' + shlex.quote(str(real)) + '\n')
        worker.chmod(0o700)
        rejected(cli, words=['plugin', 'module changed'])
        assert not replacement.exists() and not witness.exists(), 'replacement executed before verification'
    finally:
        real.replace(worker)
    # A fresh preparation now fingerprints the new image and proves the
    # constructor witness works, including the noncanonical VST3 file name.
    cli.export('reloaded', *FLAGS)
    assert witness.read_text().count('loaded') >= 2
    del cli.env['BMZ_PROBE_LOADED']
    config.write_text(json.dumps(settings))


def qualify(cli, build, fmt):
    module = (build / 'host' / 'fixtures' / ('Probe.' + fmt)).resolve(strict=True)
    config = cli.root / 'plugins.json'
    settings = {'lead_voice': {'path': str(module), 'class': 'Probe Synth', 'params': {'Gain': 0.125},
                               'bend_range': {'up': 2, 'down': 4}},
                'aux': {'path': str(module), 'class': 'Probe Effect'}}
    config.write_text(json.dumps(settings))
    score = SCORE.replace('{fmt}', fmt)
    cli.score(score)
    # Neither structural checks nor inventory may start a host or load a module.
    worker = cli.root / 'bmz-host'
    witness = cli.root / 'loaded'
    cli.env['BMZ_PROBE_LOADED'] = str(witness)
    worker.write_text('#!/bin/sh\ntouch "$BMZ_PROBE_LOADED"\nexit 1\n')
    worker.chmod(0o700)
    cli.run('check', '--no-daemon')
    cli.run('check', '--inventory', '--no-daemon')
    assert not witness.exists()
    shutil.copy2(build / 'bmz-host', worker)
    swapped_module(cli, module, config, settings)
    cli.env['BMZ_PROBE_FAULT'] = 'transport'
    flags = (*FLAGS, '--only=lead')
    report, first = cli.export('small', *flags, '--block-size=127')
    _, large = cli.export('large', *flags, '--block-size=5003')
    assert first == large, 'audio changed across uneven host quanta'
    profiles = {p['path']: p for p in report['profiles']}
    for path in ('lead.instrument', 'lead.room'):
        profile = profiles[path]
        assert profile['backend'] == fmt and profile['frames'] == report['frames'], profile
        assert profile['tail'] == 32 and profile['lost'] == 0, profile
    # The probe adds a quarter of the detector, and no dry key. The named
    # automation increases the right and left synth components threefold.
    samples = first.cast('f')
    for frame in (10, 126, 127, 2000, 3801):
        delta = samples[frame * 2 + 1] - samples[frame * 2]
        assert abs(delta - 0.0625) < 1e-6, (frame, delta)
    early = max(map(abs, samples[0:2000:2]))
    later = max(map(abs, samples[3000:7000:2]))
    assert early > 0.01 and abs(later / early - 3) < 0.01, (early, later)
    # Each fixture advertises 19 frames without delaying its own samples:
    # the engine must drain both delays in addition to the requested form.
    cli.env['BMZ_PROBE_FAULT'] = 'latency'
    delayed, data = cli.export('aligned', *flags)
    assert delayed['latency'] == 38 and delayed['frames'] == report['frames']
    assert data.cast('f')[0:100:2] == samples[76:176:2]
    # The instrument grows from zero to three frames; the insert falls
    # from 39 to six after its second stationary block. Both really delay
    # their audio, so the entire automated, sidechained mix must null.
    cli.env['BMZ_PROBE_FAULT'] = 'settle'
    for block in (127, 5003):
        settled, actual = cli.export(f'settled-{block}', *flags, f'--block-size={block}')
        assert settled['latency'] == 9 and settled['frames'] == report['frames'], settled
        record['same'](actual, first, 'startup delay compensation')
    rejected(cli, fault='unsettled', words=['plugin', 'did not settle'])
    rejected(cli, fault='live-change', words=['lead.room', 'latency changed', 'exact rendering'])
    cli.env['BMZ_PROBE_FAULT'] = 'restart'
    restarted, _ = cli.export('restart', *flags)
    assert restarted['restarts'] >= 2, restarted['profiles']
    del cli.env['BMZ_PROBE_FAULT']
    cli.run('check', '--audio', '--no-daemon')
    _, stems = cli.export('stems', *flags, '--format=wav', stems=True)
    assert len(stems) == 1 and next(iter(stems.values())) == first
    rejected(cli, fault='process', words=['plugin', 'crash'])
    cli.score(score.replace('room.Gain', 'room.Unknown'))
    rejected(cli, words=['unknown', 'room'])
    expresser = score.replace('track lead = line', 'track lead = note(C4, 2beats).express(pressure = 0.25)')
    cli.score(expresser)
    clean, pressure = cli.export('pressure', *flags)
    assert clean['lost'] == 0
    cli.score(expresser.replace('pressure = 0.25', 'pressure = 1.0'))
    _, normal = cli.export('full-pressure', *flags)
    fg = pressure.cast('f')[::2]
    assert max(map(abs, fg)) > 0.01
    if fmt == 'clap':
        assert max(abs(4 * a - b) for a, b in zip(fg, normal.cast('f')[::2], strict=True)) < 1e-6
    else:
        assert pressure == normal, 'VST3 must not convert an expression lane into polyphonic key pressure'
    # Note metadata does not address a plugin knob, even if names match.
    cli.score(expresser.replace('(pressure = 0.25)', '({ unknown_control: 0.25, Gain: 0.25 })'))
    ignored, unchanged = cli.export('metadata', *flags)
    assert ignored['lost'] == 0 and unchanged == normal, ignored['profiles']
    cli.score(expresser.replace('pressure = 0.25', 'volume = 0.25'))
    quieter, quarter = cli.export('volume', *flags)
    assert quieter['lost'] == 0
    assert max(abs(4 * a - b) for a, b in zip(quarter.cast('f')[::2], normal.cast('f')[::2], strict=True)) < 1e-6
    # Both probes now emit the actual note pair on their output port.
    # The audio-only route has no consumer for either returned event.
    cli.env['BMZ_PROBE_FAULT'] = 'note-output'
    missing, echoed = cli.export('unrouted', *flags)
    del cli.env['BMZ_PROBE_FAULT']
    assert echoed == quarter and missing['lost'] == 2 and not missing['reviewable'], missing['profiles']
    assert missing['input_coverage'] == 'unverified'
    assert {p['path']: p['lost'] for p in missing['profiles'] if p['lost']} == {'lead.instrument': 2}
    assert any('lead.instrument' in w and 'lost 2' in w for w in missing['warnings']), missing['warnings']
    # A raw component state is restored before alias/score settings. Replace
    # it under the same path; both formats must follow the new bytes.
    settings['lead_voice'].pop('params')
    settings['lead_voice']['state'] = 'voice.raw'
    config.write_text(json.dumps(settings))
    cli.score(score.replace(', p7 = 0.75', ''))
    state = cli.root / 'voice.raw'
    state.write_bytes(struct.pack('<dd', .25, 0))
    _, soft = cli.export('soft', *flags)
    state.write_bytes(struct.pack('<dd', .5, 0))
    _, loud = cli.export('loud', *flags)
    quiet = soft.cast('f')[::2]
    assert max(map(abs, quiet)) > .01
    assert max(abs(2 * a - b) for a, b in zip(quiet, loud.cast('f')[::2], strict=True)) < 1e-6
    state.write_bytes(b'invalid component')
    rejected(cli, words=['plugin', 'state'])
    state.unlink()
    rejected(cli, words=['plugin', 'voice.raw'])
    _, selected = cli.export('independent', '--no-daemon', '--sample-rate=8000', '--only=key')
    assert selected.cast('f')[1] == .25


if __name__ == '__main__':
    binary = Path(sys.argv[1]).resolve(strict=True)
    for name in ('clap', 'vst3'):
        with tempfile.TemporaryDirectory(prefix='bmz-external-') as directory:
            qualify(Cli(Path(directory), binary), binary.parent, name)
    print('Hosted instruments, inserts, transport, state and failure isolation passed')
