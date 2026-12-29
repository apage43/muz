#!/usr/bin/env python3
"""Exercise CLAP and VST3 probes through the CLI and, with --desk, private Xvfb."""
import argparse
import base64
import json
import math
import os
from pathlib import Path
import runpy
import struct
import subprocess
import sys
import tempfile


class Devices:
    def __init__(self, exe, root):
        self.exe, self.root = exe, root
        self.env = {'LC_ALL': 'C.UTF-8', 'PATH': os.defpath}
        for key in ('HOME', 'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR', 'XDG_DATA_HOME', 'XDG_CONFIG_HOME'):
            path = root / key
            path.mkdir(mode=0o700)
            self.env[key] = str(path)

    def command(self, *args, **kwargs):
        return self.run('devices', *args, '--no-daemon', **kwargs)

    def run(self, *args, reject=False, json_output=True):
        cmd = [self.exe, *args]
        if json_output:
            cmd.append('--json')
        p = subprocess.run(cmd, input=b'', cwd=self.root, env=self.env,
                           capture_output=True, timeout=15)
        if reject:
            assert 0 < p.returncode < 128, (cmd, p.returncode, p.stdout, p.stderr)
            diagnostic = (p.stdout + p.stderr).decode()
            assert diagnostic.strip(), cmd
            return diagnostic
        assert p.returncode == 0, (cmd, p.returncode, p.stdout, p.stderr)
        return json.loads(p.stdout) if json_output else p.stdout.decode()


def encode(data):
    return base64.b64encode(data).decode('ascii')


def component(payload, kind):
    if kind == 'Vst3':
        assert payload[:4] == b'MZV3', payload[:16]
        length, = struct.unpack_from('<I', payload, 4)
        assert 8 + length <= len(payload)
        return payload[8:8 + length]
    return payload


def expressions(cli):
    # No alias configuration, module, or state file is available to this probe.
    score = cli.root / 'requests.mz'
    score.write_text('use "packs/plugins.mz" as wrappers\nform a:1\n')
    devices = cli.run('eval', score, '''[
        plugin("unconfigured", params = {p7: 0.125, p8: true, Gain: 50%},
               p7 = 0.75, p9 = null, offline = false, state = "private.state").id("wet"),
        clap(id = "instrument", alias = "lead", p2 = false),
        vst3("./private/keys.vst3"),
        plugin("private.CLAP"),
        wrappers.chowtape(mix = 0.5),
        wrappers.chimera("private lyrics", gain_db = -9),
        fx.hp(1kHz)
    ]''')
    assert 'private' not in json.dumps(devices)
    raw, clap, vst, file, tape, singer, native = devices
    for request in devices[:-1]:
        assert request['settings_source'] == 'score_request' and request['hosted'] is False, request
        assert request['resources'] == request['playback'] == 'unverified', request
        assert request['asset_path'] is None, request
        assert all(type(n) in (int, float) for n in request['params'].values()), request
    assert (raw['type_id'], raw['alias'], raw['instance_id']) == ('plugin', 'unconfigured', 'wet'), raw
    assert raw['offline'] is False and raw['params'] == {'p7': 0.75, 'p8': 1, 'Gain': 0.5}, raw
    assert (clap['type_id'], clap['alias'], clap['instance_id']) == ('clap', 'instrument', 'lead'), clap
    assert clap['offline'] is None and clap['params'] == {'p2': 0}, clap
    assert vst['type_id'] == 'vst3' and not vst['params'], vst
    for path in (vst, file):
        assert path['alias'] is None and path['instance_id'] is None, path
    assert tape['alias'] == 'chowtape' and tape['offline'] is True, tape
    assert tape['params']['p2971918811'] == 0.5 and tape['params']['p3117129981'] == 2, tape
    assert singer['alias'] == 'chimera' and singer['params']['Gain'] == 0.5, singer
    assert native == {'kind': 'device', 'type_id': 'fx.hp', 'params': {'cutoff_hz': 1000},
                      'asset_path': None}, native


def qualify(cli, plugin, kind, synth, effect):
    root = cli.root
    config = root / 'config' / 'aliases.json'
    config.parent.mkdir(exist_ok=True)
    cli.env['MZ_PLUGIN_CONFIG'] = str(config)
    classes = cli.command('list', '--scan', plugin)
    assert {row['id'] for row in classes} == {synth, effect}, classes
    assert {row['name'] for row in classes} == {'Probe Synth', 'Probe Effect'}, classes
    assert synth in cli.command('list', '--scan', plugin, json_output=False)
    initial = struct.pack('<dd', 0.125, 0.0)
    (config.parent / 'default.state').write_bytes(initial)
    alias = dict(path=os.path.relpath(plugin, config.parent), **{'class': effect},
                 state='default.state', params={'Gain': 0.375, 'p8': False})
    config.write_text(json.dumps({'probe': alias, 'fx.filter': alias}))
    assert cli.command('inspect', 'fx.filter')['plugin_id'] == effect
    d = cli.command('inspect', 'probe')
    assert (d['kind'], d['reference'], d['format'], d['plugin_id']) == (
        'external_plugin', 'probe', kind, effect), d
    assert not d['instrument'] and d['inputs'] and d['outputs'] and d['ports'], d
    fields = {p['key']: p for p in d['params']}
    assert fields['p7']['name'] == 'Gain' and fields['p7']['value'] == 0.375, fields
    assert fields['p8']['is_stepped'] and fields['p8']['id'] == 8, fields
    assert 'normalized_steps' not in fields['p7'], fields
    if kind == 'Vst3':
        assert fields['p8']['normalized_steps'] == 4, fields
    else:
        assert 'normalized_steps' not in fields['p8'], fields
    chosen = cli.command('inspect', 'probe', '--class', synth)
    assert chosen['instrument'] and chosen['plugin_id'] == synth, chosen
    human = cli.command('inspect', plugin, '--class', synth, json_output=False)
    assert 'Probe Synth' in human and 'p7' in human and 'Gain' in human, human
    cli.command('inspect', plugin, '--class', 'not-a-class', reject=True)

    dest = root / 'capture.state'
    report = cli.command('state', 'probe', '-o', dest)
    saved = dest.read_bytes()
    assert report['plugin_id'] == effect and report['state_bytes'] == len(saved), report
    assert component(saved, kind) == struct.pack('<dd', 0.375, 0.0), saved
    # The explicit load happens *after* alias state and parameters.
    replacement = struct.pack('<dd', 0.625, 0.0)
    source = root / 'input.state'
    source.write_text(json.dumps({'state_base64': encode(replacement)}))
    cli.command('state', 'probe', '--load', source, '--out', dest)
    loaded = dest.read_bytes()
    assert component(loaded, kind) == replacement, loaded
    source.write_text(json.dumps({'format': 'mz-plugin-state', 'component': encode(loaded)}))
    cli.command('state', 'probe', '--load', source, '-o', dest)
    assert dest.read_bytes() == loaded
    preset = root / ('voice.vstpreset' if kind == 'Vst3' else 'voice.clap-preset')
    cli.command('state', 'probe', '--load', dest, '-o', preset)
    container = preset.read_bytes()
    if kind == 'Clap':
        assert container == b'clap' + struct.pack('>I', len(effect)) + effect.encode() + replacement
    else:
        assert container[:4] == b'VST3' and container[8:40].decode().upper() == effect.upper()
    cli.command('state', 'probe', '--load', preset, '-o', dest)
    assert dest.read_bytes() == loaded
    cli.command('state', 'probe', '--class', synth, '--load', preset, '-o', dest, reject=True)
    assert dest.read_bytes() == loaded
    preset.write_bytes(container[:7])
    cli.command('state', 'probe', '--load', preset, '-o', dest, reject=True)
    for bad in (b'CcnK', b'{"state_base64":"Zg="}', b'bad state', b'MZV3\xff\xff\xff\xff'):
        source.write_bytes(bad)
        cli.command('state', 'probe', '--load', source, '-o', dest, reject=True)
        assert dest.read_bytes() == loaded
    with source.open('wb') as f:
        f.truncate((256 << 20) + 1)
    assert 'exceeds' in cli.command('state', 'probe', '--load', source, '-o', dest, reject=True)
    assert dest.read_bytes() == loaded
    config.write_text(json.dumps({'probe': {**alias, 'params': {'unknown parameter': 1}}}))
    cli.command('state', 'probe', '-o', dest, reject=True)
    assert dest.read_bytes() == loaded
    config.write_text(json.dumps({'probe': {**alias, 'params': {'Gain': 'wrong type'}}, 'fx.filter': {}}))
    assert 'configuration' in cli.command('inspect', 'probe', reject=True)
    broken = cli.command('inspect', 'fx.filter', reject=True)
    assert 'missing plugin path' in broken and 'devices list' not in broken, broken
    with config.open('wb') as f:
        f.truncate((8 << 20) + 1)
    assert 'exceeds' in cli.command('inspect', 'probe', reject=True)
    # A qualified file path, unlike an alias, bypasses a broken alias file.
    assert cli.command('inspect', plugin, '--class', effect)['plugin_id'] == effect
    del cli.env['MZ_PLUGIN_CONFIG']


def duet(low='', high=''):
    return f'''piece duet
tempo 120bpm
form a:1
tail 0s
track low = note(A4, 4beats) -> plugin("voice"{low}) -> master @ -12dB
track high = note(A5, 4beats) -> plugin("voice"{high}) -> master @ -12dB
'''


def rebind(cli, score, presets):
    # Deliberate score edits, not an automatic side effect of Write. Different
    # pitches make swapping the presets audible even though the sum of gains
    # stays the same. Read the WAVs, not just reported hashes or descriptors.
    wav = runpy.run_path(str(Path(__file__).with_name('check-record.py')))['wav']

    def pcm(name, source):
        score.write_text(source)
        output = score.with_name(name + '.wav')
        job = cli.run('render', score, '--fresh', '--no-daemon', '--sample-rate=8000', '-o', output)
        return wav(output.read_bytes(), job['frames'], 8000, 32)

    expected = pcm('reference', duet(', p7 = 0.25', ', p7 = 0.75'))
    assert any(expected) and pcm('swapped', duet(', p7 = 0.75', ', p7 = 0.25')) != expected
    score_args = [f', state = "{preset.name}"' for preset in presets]
    assert pcm('reopened', duet(*score_args)) == expected, 'written presets did not reproduce their instances'


def desk_pair(cli, windows, plugin, synth):
    root = cli.root / plugin.suffix[1:]
    root.mkdir()
    config = root / 'plugins.json'
    config.write_text(json.dumps({'voice': {'path': str(plugin), 'class': synth}}))
    score = root / 'duet.mz'
    score.write_text(duet())
    extension = '.clap-preset' if plugin.suffix == '.clap' else '.vstpreset'
    low, high = (root / (name + extension) for name in ('low', 'high'))
    log, loaded = root / 'signal', root / 'loaded'
    until = windows['until']
    with windows['display'](root) as env:
        env.update(BMZ_PLUGIN_CONFIG=str(config), BMZ_PROBE_FIRST_SAMPLE=str(log), BMZ_PROBE_LOADED=str(loaded))

        def x(*args, check=True):
            return subprocess.run(['xdotool', *args], cwd=root, env=env, text=True, capture_output=True,
                                  check=check, timeout=6).stdout.strip()

        def window(title):
            return x('search', '--onlyvisible', '--name', f'^{title}$', check=False)

        def keys(*names):
            x('windowraise', main, 'windowfocus', '--sync', main, 'key', '--delay', '200', *names)

        def load(key):
            n = loaded.stat().st_size if loaded.exists() else 0
            keys(key)
            until(lambda: loaded.exists() and loaded.stat().st_size > n, f'{key}: no editor host started')
            x('sleep', '.25')

        def capture(pos):
            load('l')
            keys('e')
            editor = until(lambda: window('Probe Synth'), 'native editor did not open')
            x('windowraise', editor, 'mousemove', '--window', editor, str(pos), '10', 'click', '1', 'sleep', '.20')
            keys('t')
            until(lambda: not window('Probe Synth'), 'Stop did not hide the editor')
            keys('c', 'x')
            assert not low.exists() and not high.exists() and score.read_text() == duet()

        def performance(key, expected):
            log.write_text('')
            keys(key)
            until(lambda: len(log.read_text().splitlines()) >= 2, f'{key}: no complete duet for {expected}')
            rows = [row.split() for row in log.read_text().splitlines()]
            assert len(rows) == 2 and rows[0][0] != rows[1][0], rows
            # Probe logs its first nonzero sample per instance. At the same
            # velocity, dividing by gain identifies A4 and A5 independently.
            pair = sorted(((float(gain), float(pcm)) for _, gain, pcm in rows), key=lambda r: r[1] / r[0])
            assert tuple(g for g, _ in pair) == expected, (expected, pair)
            ratio = (pair[1][1] / pair[1][0]) / (pair[0][1] / pair[0][0])
            assert math.isclose(ratio, 2 * math.cos(math.tau * 440 / 48000), rel_tol=1e-5), pair
            if key == 'space':
                until(lambda: windows['players'](desk.pid), 'no paced silent output')
                keys('space')

        def restore_and_write(dest, without):
            load('l')
            keys('x')
            performance('space', without)
            load('r')
            # Capture again from the newly restored host. Replacing an
            # unwritten capture needs a second explicit C.
            keys('t', 'c', 'c', 'x')
            assert not dest.exists()
            # At 1080×700 the closed-host row follows the shell, title and worker.
            preset_y = str(36 + 46 + 32 + 38 + 38 + 20)
            x('mousemove', '--window', main, '420', preset_y, 'click', '1')
            x('type', '--delay', '4', str(dest))
            x('mousemove', '--window', main, '980', preset_y, 'click', '1')
            until(dest.exists, f'no preset written for {dest.name}')
            assert score.read_text() == duet()

        cmd = [windows['DESK'], score, '--silent', '--no-daemon', '--patch', '--size', '1080x700']
        with subprocess.Popen(cmd, cwd=root, env=env) as desk:
            try:
                main = until(lambda: window('BMZ Desk'), 'no Desk window')
                capture(75)
                keys('Escape', '3', 'Down', 'p')
                capture(225)
                performance('space', (.25, .75))
                restore_and_write(high, (.25, .5))
                keys('Escape', 'Up', 'p')
                restore_and_write(low, (.5, .75))
                performance('space', (.25, .75))
                # Restore closes the paused output. A fresh player must then
                # come from a completed, selectable memory take, not Live.
                load('r')
                keys('x', 'Escape', '8')
                until(lambda: not windows['players'](desk.pid), 'old output still running')
                performance('w', (.25, .75))

                def play_take():
                    if not windows['players'](desk.pid):
                        keys('k')  # Only bound after the recording has finished.
                    return windows['players'](desk.pid)

                until(play_take, 'private bounce was not playable')
                assert len(log.read_text().splitlines()) == 2, 'playing the take reopened live voices'
                assert not list(root.rglob('*.take')), 'a private editor mix was published'
            finally:
                if desk.poll() is None:
                    desk.terminate()
                desk.wait(timeout=5)
    cli.env['BMZ_PLUGIN_CONFIG'] = str(config)
    rebind(cli, score, (low, high))
    del cli.env['BMZ_PLUGIN_CONFIG']


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('bmz', type=Path)
    parser.add_argument('fixtures', type=Path, nargs='?')
    parser.add_argument('--desk', action='store_true', help='also drive two instances of each editor on private Xvfb')
    args = parser.parse_args()
    exe = args.bmz.resolve(strict=True)
    fixtures = (args.fixtures or exe.parent / 'host/fixtures').resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='bmz-devices-') as tmp:
        cli = Devices(exe, Path(tmp))
        expressions(cli)
        native = cli.command('list')
        assert any(d['type_id'] == 'fx.comp' and d['kind'] == 'builtin' for d in native)
        assert cli.command('inspect', 'comp')['sidechain_in_channels'] == 2
        assert cli.command('inspect', 'filter.lp')['type_id'] == 'fx.lp'
        for name, examples in [('fx.filter', ('fx.lp', 'fx.hp')), ('synth.drum', ('synth.drums',))]:
            error = json.loads(cli.command('inspect', name, reject=True))['error']
            assert error['code'] == 2 and 'bmz devices list' in error['message'], error
            assert all(f'`{example}`' in error['message'] for example in examples), error
            assert 'external plugin' not in error['message'] and 'plugins.json' not in error['message'], error
        for request in [('inspect', 'fx.filter', '--class', 'external'), ('inspect', 'fx.filter/path'),
                        ('list', '--scan', 'fx.filter')]:
            error = cli.command(*request, reject=True)
            assert 'unknown external plugin alias' in error and 'devices list' not in error, error
        # Unknown IDs resolve as plugin aliases in the isolated scan worker.
        unknown = json.loads(cli.command('inspect', 'not.a.device', reject=True))['error']
        assert unknown['code'] == 2 and "unknown external plugin alias 'not.a.device'" in unknown['message'], unknown
        assert 'devices list' not in unknown['message'], unknown
        if args.desk:
            argv = sys.argv
            try:
                sys.argv = [argv[0], str(exe)]
                windows = runpy.run_path(str(Path(__file__).with_name('check-windows.py')))
            finally:
                sys.argv = argv
        for kind, synth, effect in (
            ('Clap', 'org.bmz.probe.synth', 'org.bmz.probe.effect'),
            ('Vst3', '112233445566778899AABBCCDDEEFF01', '112233445566778899AABBCCDDEEFF02'),
        ):
            plugin = (fixtures / ('Probe.' + kind.lower())).resolve(strict=True)
            qualify(cli, plugin, kind, synth, effect)
            if args.desk:
                desk_pair(cli, windows, plugin, synth)
    print('devices: isolated CLAP and VST3 discovery, alias defaults and state round-trips passed')
    if args.desk:
        print('devices: paired native captures, simultaneous audition, restore, private bounce and explicit preset rebind passed')


if __name__ == '__main__':
    main()
