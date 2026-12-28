#!/usr/bin/env python3
"""Exercise the two repository-built plugin probes through the headless CLI."""
import base64
import json
import os
from pathlib import Path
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
    config.write_text(json.dumps({'probe': alias}))
    d = cli.command('inspect', 'probe')
    assert (d['kind'], d['reference'], d['format'], d['plugin_id']) == (
        'external_plugin', 'probe', kind, effect), d
    assert not d['instrument'] and d['inputs'] and d['outputs'] and d['ports'], d
    fields = {p['key']: p for p in d['params']}
    assert fields['p7']['name'] == 'Gain' and fields['p7']['value'] == 0.375, fields
    assert fields['p8']['is_stepped'] and fields['p8']['id'] == 8, fields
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
    config.write_text(json.dumps({'probe': {**alias, 'params': {'Gain': 'wrong type'}}}))
    assert 'configuration' in cli.command('inspect', 'probe', reject=True)
    with config.open('wb') as f:
        f.truncate((8 << 20) + 1)
    assert 'exceeds' in cli.command('inspect', 'probe', reject=True)
    # A qualified file path, unlike an alias, bypasses a broken alias file.
    assert cli.command('inspect', plugin, '--class', effect)['plugin_id'] == effect
    del cli.env['MZ_PLUGIN_CONFIG']


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    fixtures = Path(sys.argv[2]).resolve(strict=True) if len(sys.argv) > 2 else exe.parent / 'host/fixtures'
    with tempfile.TemporaryDirectory(prefix='bmz-devices-') as tmp:
        cli = Devices(exe, Path(tmp))
        expressions(cli)
        native = cli.command('list')
        assert any(d['type_id'] == 'fx.comp' and d['kind'] == 'builtin' for d in native)
        assert cli.command('inspect', 'comp')['sidechain_in_channels'] == 2
        # Unknown IDs resolve as plugin aliases in the isolated scan worker.
        unknown = json.loads(cli.command('inspect', 'not.a.device', reject=True))['error']
        assert unknown['code'] == 2 and "unknown external plugin alias 'not.a.device'" in unknown['message'], unknown
        qualify(cli, (fixtures / 'Probe.clap').resolve(strict=True), 'Clap',
                'org.bmz.probe.synth', 'org.bmz.probe.effect')
        qualify(cli, (fixtures / 'Probe.vst3').resolve(strict=True), 'Vst3',
                '112233445566778899AABBCCDDEEFF01', '112233445566778899AABBCCDDEEFF02')
    print('devices: isolated CLAP and VST3 discovery, alias defaults and state round-trips passed')


if __name__ == '__main__':
    main()
