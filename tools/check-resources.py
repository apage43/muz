#!/usr/bin/env python3
"""Check R10/O2 with a detached CLI. Installed inputs are strictly opt-in."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import wave


HEADER = 'meter 4/4\ntempo 120bpm\nform verse:1\ntail 0s\n'
PACKS = ('karoryfer', 'sonatina', 'unreal', 'virtuosity_drums', 'vsco2')
PROGRAMS = ('bass', 'violins_1', 'standard_sustain', 'closed_hat', 'cello_section')
KEYS = (40, 67, 40, 42, 43)
PLUGINS = ('pianoteq', 'surge', 'chimera', 'orbitcab', 'chowtape')


class Probe:
    def __init__(self, binary, root):
        self.root = root
        self.exe = shutil.copy2(binary, root / 'bmz')
        self.env = {'PATH': os.defpath, 'LC_ALL': 'C.UTF-8'}
        for name in ('HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_RUNTIME_DIR'):
            path = root / name
            path.mkdir(mode=0o700)
            self.env[name] = str(path)

    def run(self, *args, env=None, installed=False, credentials=None):
        if args[0] in ('check', 'stems'):
            args = (*args, '--no-daemon')
        proc = subprocess.run([self.exe, *args], cwd=self.root, input=b'', capture_output=True,
                              env=self.env | (env or {}), timeout=90 if installed else 20, **(credentials or {}))
        if proc.returncode:
            detail = 'installed probe failed' if installed else (proc.stderr[:1000], proc.stdout[:1000])
            raise AssertionError((args[0], proc.returncode, detail))
        return proc.stdout

    def score(self, name, body, imports=()):
        path = self.root / (name + '.mz')
        modules = ''.join(f'use "packs/{pack}.mz" as {alias}\n' for pack, alias in imports)
        path.write_text(f'piece {name}\n{modules}{HEADER}{body}', encoding='utf-8')
        return path

    def expr(self, path, expr):
        return json.loads(self.run('eval', path, expr, '--json'))

    def inventory(self, path, **kwargs):
        raw = self.run('check', path, '--inventory', '--json', **kwargs)
        self.redacted(raw)
        return json.loads(raw)

    def redacted(self, data):
        for secret in (os.fsencode(self.root), b'hidden', b'private.wav', b'confidential', b'hold on',
                       b'hold', b'worker-secret', b'model-secret', b'sensitive', b'guard.clap', b'vault-key'):
            assert secret not in data, 'private input leaked into resource report'


def recording(path, silent=False):
    with wave.open(str(path), 'wb') as out:
        out.setparams((2, 2, 48000, 0, 'NONE', 'not compressed'))
        # Stereo cancellation must not be mistaken for silence.
        out.writeframes(struct.pack('<hh', 0, 0) * 240 if silent else
                        b''.join(struct.pack('<hh', a, -a) for a in (2000, -2000)) * 120)


def resources(cli):
    root = cli.root
    recording(root / 'private.wav')
    recording(root / 'zero.wav', silent=True)
    path = cli.score('samples', '''track keys = note(C4) -> sampler.sfz("hidden.sfz", {
  articulations: { sensitive: { key: 24, cc: [[1, 70]] } }, default_articulation: "sensitive"
}) -> master
track slices = note(C4) -> sampler.zones([{path: "private.wav", root: C4, keys: [C3, C5], offset_s: 0.001}]) -> master
track pads = note(36) -> kit({kick: {path: "private.wav", midi_note: 36}}) -> master
track wet = note(C4) -> synth.studio() -> fx.convolution("private.wav") -> master
''')
    (root / 'hidden.sfz').write_text('#include "a.inc"\n')
    (root / 'a.inc').write_text('// another source\n#include "b.inc"\n')
    first = cli.inventory(path)['instruments'][0]['inputs'][0]
    assert first['failure'] == {'reason': 'IncludeNotFound', 'source': 1, 'line': 2}, first
    (root / 'b.inc').write_text('''<region> key=60 sw_last=24 sample=PRIVATE.wav
<region> key=61 sample=zero.wav
<region> key=62 sample=*silence
<region> key=63 sample=absent.wav
''')
    report = cli.inventory(path)
    # Pads may follow insert nodes in the routing order.
    inputs = {row['device'].split('.')[0]: row['inputs'][0] for row in report['instruments']}
    assert set(inputs) == {'keys', 'slices', 'pads', 'wet'}
    program, sliced, pad, impulse = (inputs[track] for track in ('keys', 'slices', 'pads', 'wet'))
    assert pad['root_midi'] == 36 and pad['kind'] == 'zone'
    assert [f['kind'] for f in program['sources']] == ['program', 'include', 'include']
    assert program['switches'] == [24] and program['articulations'][0]['cc'] == [[1, 70]]
    live, silent, empty, missing = program['zones']
    assert live['source'] == 2 and live['line'] == 1 and live['range'] == [60, 60, 0, 127]
    assert live['status'] == 'verified' and silent['status'] == empty['status'] == 'silent'
    assert empty['explicit'] and missing['reason'] == 'missing'
    assert len(report['samples']) == 3 and sliced['sample'] == live['sample'] == pad['sample'] == impulse['sample']
    assert sliced['range'] == [48, 72, 0, 127] and sliced['offset_s'] == 0.001 and impulse['kind'] == 'impulse'
    assert report['samples'][live['sample']]['sha256'] == hashlib.sha256((root / 'private.wav').read_bytes()).hexdigest()
    assert all(row['status'] == 'readable' for row in report['sources'])
    assert all(row['end_s'] > row['start_s'] for row in report['tracks'])
    text = cli.run('check', path, '--inventory')
    cli.redacted(text)
    assert b'missing' in text and b'silent' in text and b'phonemes' in text
    (root / 'b.inc').write_text('<region> key=60 sample=private.wav\n')
    overlay = cli.score('overlaid', '''track first = note(C4) -> sampler.sfz("hidden.sfz", {
  source_overlays: {"b.inc": "<region> on_locc3=64 sw_last=56 sw_hikey=48 sample=*silence"}
}) -> master
''')
    hidden = cli.inventory(overlay)['instruments'][0]['inputs'][0]
    assert hidden['sources'][2]['overlay'] and hidden['status'] == 'silent'
    assert not hidden['switches'] and hidden['zones'][0]['range'] is None
    assert hidden['sources'][2]['sha256'] != program['sources'][2]['sha256']
    patch = cli.score('reader', '''patch SamplePatch() : Instrument {
  node signal = zone_reader([{path: "private.wav", root: C4}], channel = 0, speed = 1.0)
  out stereo(signal, signal)
}
track patched = note(C4) -> SamplePatch() -> master
''')
    inputs = cli.inventory(patch)['instruments'][0]['inputs']
    assert len(inputs) == 1 and inputs[0]['kind'] == 'zone' and inputs[0]['status'] == 'verified'
    # A side report must not replace the normal gate array or change its verdict.
    plain = json.loads(cli.run('check', path, '--json'))
    side = root / 'report.json'
    assert isinstance(plain, list) and json.loads(cli.run('check', path, '--resources', side, '--json')) == plain
    cli.redacted(side.read_bytes())
    updated = json.loads(side.read_bytes())['instruments'][0]['inputs'][0]
    assert updated['status'] == 'verified' and updated['sources'][2]['sha256'] != program['sources'][2]['sha256']


def module_access(binary):
    # A privileged test runner can read mode-000 files. Run the detached
    # probe as a regular user in its own disposable home in that case.
    with tempfile.TemporaryDirectory(prefix='bmz-module-access-') as temp:
        root = Path(temp)
        cli = Probe(binary, root)
        denied, empty, unreadable = (root / f'{name}.clap' for name in ('denied', 'empty', 'unreadable'))
        denied.touch()
        empty.touch()
        unreadable.write_bytes(b'not readable')
        denied.chmod(0)
        unreadable.chmod(0)
        (root / 'linked.clap').symlink_to(denied.name)
        (root / 'dangling.clap').symlink_to('absent.clap')
        module = b'module bytes' * 7000
        (root / 'good.clap').write_bytes(module)
        bundle = root / 'Good.vst3/Contents/x86_64-linux'
        bundle.mkdir(parents=True)
        (bundle / 'Good.so').symlink_to('../../../good.clap')
        modules = {'blocked': 'denied.clap', 'zero': 'empty.clap', 'locked': 'unreadable.clap',
                   'linked': 'linked.clap', 'gone': 'dangling.clap', 'valid': 'Good.vst3'}
        score = cli.score('access', ''.join(f'track {name} = note(C4) -> plugin("./{path}") -> master\n'
                                            for name, path in modules.items()))
        credentials = {}
        if os.geteuid() == 0:
            credentials = {'user': 65534, 'group': 65534, 'extra_groups': []}
            for path in (*root.rglob('*'), root):
                os.chown(path, 65534, 65534, follow_symlinks=False)
        report = cli.inventory(score, credentials=credentials)
        rows = {row['device'].split('.')[0]: row for row in report['plugins']}
        assert rows.keys() == modules.keys()
        assert all(not r['hosted'] and r['playback'] == 'unverified' for r in rows.values())
        for name, reason in [('blocked', 'unreadable'), ('zero', 'empty'), ('locked', 'unreadable'),
                             ('linked', 'unreadable'), ('gone', 'missing')]:
            row = rows[name]
            assert (row['status'], row['binary'], row['binary_sha256']) == ('unavailable', reason, None), row
        valid = rows['valid']
        assert valid['binary'] == 'readable' and valid['status'] == 'verified'
        assert valid['binary_sha256'] == hashlib.sha256(module).hexdigest()
        text = cli.run('check', score, '--inventory', credentials=credentials)
        cli.redacted(text)
        assert b'binary unreadable' in text and b'binary empty' in text and b'binary readable' in text


def external(cli):
    root = cli.root
    marker = root / 'started'
    worker = root / 'worker-secret'
    worker.write_text('#!/bin/sh\n: > "' + str(marker) + '"\nexit 1\n')
    worker.chmod(0o700)
    env = {'BMZ_VOCAL_BACKEND': str(worker) + ' --vault-key'}
    # A loader probing even the descriptor would execute this constructor.
    module = root / 'guard.clap'
    code = ('#include <stdio.h>\n__attribute__((constructor)) static void loaded(void) {'
            f'FILE *f=fopen({json.dumps(str(marker))}, "w"); if(f) fclose(f);' + '}')
    subprocess.run(['clang', '-shared', '-fPIC', '-x', 'c', '-', '-o', module],
                   input=code.encode(), check=True, timeout=10)
    cfg = root / 'hidden.json'
    cfg.write_text(json.dumps({'lead_plugin': {'path': 'guard.clap', 'state': 'hidden.state',
                                               'class': 'sensitive display name',
                                               'extra_args': ['--vault-key']}}))
    env['BMZ_PLUGIN_CONFIG'] = str(cfg)
    path = cli.score('external', '''part line in verse : Vocal(voice = "alto", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
}
track vox = line -> vocal.synth(prompt_wav = "private.wav", prompt_text = "confidential") -> master
track lead = note(C4) -> plugin("lead_plugin") -> master
track effect = note(C4) -> synth.studio() -> plugin("./guard.clap", state_nih_json = json_encode({lyrics: "sensitive"})) -> master
''')
    first = cli.inventory(path, env=env)
    file, inline = first['plugins']
    assert not file['hosted'] and file['state']['reason'] == 'missing'
    assert inline['state']['kind'] == 'inline' and inline['state']['status'] == 'verified'
    state = root / 'hidden.state'
    state.write_bytes(b'sensitive')
    changed = cli.inventory(path, env=env)['plugins'][0]
    assert changed['status'] == 'verified' and not changed['hosted']
    assert changed['binary'] == 'readable' and changed['playback'] == 'unverified'
    assert changed['binary_sha256'] == hashlib.sha256(module.read_bytes()).hexdigest()
    assert changed['state']['sha256'] == hashlib.sha256(state.read_bytes()).hexdigest()
    state.write_bytes(b'other')
    assert cli.inventory(path, env=env)['plugins'][0]['state']['sha256'] != changed['state']['sha256']
    state.write_text(json.dumps({'plugin_id': 'sensitive.id', 'state_base64': 'Y29tcA=='}))
    wrapped = cli.inventory(path, env=env)['plugins'][0]
    assert wrapped['status'] == 'readable' and wrapped['state']['class_match'] == 'unverified'
    assert wrapped['state']['sha256'] == hashlib.sha256(b'comp').hexdigest()
    singer, = first['vocals']
    assert singer['executable_available'] and singer['model_pin'] == 'unpinned'
    group, = singer['groups']
    phrase = group['phrases'][0]
    assert group['sample_rate'] == 48000 and group['prompt_available'] and phrase['source'] == 'uncached'
    assert phrase['worker'] is None and phrase['status'] == 'unverified'
    assert phrase['frames'] > 0 and phrase['notes'][0]['onset_s'] < phrase['notes'][0]['release_s']
    assert isinstance(phrase['notes'][0]['tone_id'], int)
    missing = cli.inventory(path, env=env | {'BMZ_VOCAL_BACKEND': 'worker-secret-missing'})['vocals'][0]
    assert not missing['executable_available'] and missing['groups'][0]['phrases'][0]['status'] == 'unavailable'
    fallback = cli.inventory(path)['vocals'][0]
    assert fallback['groups'][0]['phrases'][0]['status'] == 'substituted'
    (root / 'model-secret').write_bytes(b'pin')
    path.write_text(path.read_text().replace('prompt_wav =', 'depends = ["model-secret"], prompt_wav ='))
    pinned = cli.inventory(path, env=env)['vocals'][0]
    assert pinned['model_pin'] == 'declared_inputs' and pinned['dependencies']
    assert not marker.exists() and not (root / 'vocals').exists()


def wrappers(cli):
    path = cli.score('wrappers', '', zip((*PACKS, 'plugins'), ('kar', 'sso', 'gtx', 'dr', 'vs', 'plug')))
    bass, left, right, guitar = cli.expr(path, '''[kar.bass().zones[0], kar.electric_left().zones[0],
        kar.electric_right().zones[0], kar.shinyguitar().defines]''')
    assert (bass['root_midi'], bass['offset_s'], bass['hivel']) == (23, 0.022122, 97)
    assert 'rr1_' in left['path'] and 'rr2_' in right['path'] and guitar['sample_dir'] == '../Samples'
    legato, pizz, cc, ks, voices = cli.expr(path, '''[sso.violins_1_legato(), sso.violins_1_pizzicato(),
        sso.cc_dynamics(200, 2beats), sso.keyswitch(25, 1beats), sso.program("x.sfz", {max_voices: 17}).max_voices]''')
    assert legato['asset_path'].endswith('Violins Legato.sfz') and pizz['asset_path'].endswith('Violins Pizzicato.sfz')
    assert cc == {'cc': 1, 'value': 1, 'at': 2} and voices == 17
    switch, = ks['notes']
    assert (switch['pitch'], switch['at'], switch['dur']) == (25, 1, 0.0625)
    takes, left, right, palm, mute = cli.expr(path, '''[gtx.standard_sustain().zones[0..8],
        gtx.gtx_left().zones[0], gtx.gtx_right().zones[0], gtx.gtx_palm_left().zones[0], gtx.standard_mute()]''')
    assert [Path(z['path']).name for z in takes] == [f'e2_Sus_Down{i}.flac' for i in range(1, 9)]
    assert left['path'].endswith('-1-0.flac') and right['path'].endswith('-1-1.flac') and 'palm_down' in palm['path']
    assert mute['params']['release_s'] == 0.055 and mute['params']['gain_db'] == 8
    kick, room, hats, overhead, mic = cli.expr(path, '''[dr.acoustic().zones[0], dr.room().zones[0],
        dr.closed_hat().zones, dr.overheads().zones[0], dr.room_mic()]''')
    assert kick['gain_db'] == -2 and room['gain_db'] == -7 and '/room/' in room['path']
    assert all(z['choke_group'] == 1 and z['one_shot'] and z['lokey'] == 42 for z in hats)
    assert '/oh/' in overhead['path'] and mic['asset_path'].endswith('07-room-mic.sfz') and mic['params']['gain_db'] == -6
    soft, loud = cli.expr(path, '[vs.soft_layer(vs.cello_zones, 36, 36), vs.loud_layer(vs.cello_zones, 36, 36)]')
    assert (soft[0]['root_midi'], soft[0]['offset_s'], soft[0]['gain_db']) == (36.1641, 0.473873, 8.847811)
    assert loud[0]['root_midi'] == 36.0091 and loud[0]['gain_db'] == -6.433621
    assert all((z['lokey'], z['hikey'], z['lovel'], z['hivel']) == (36, 36, 0, 127) for z in soft + loud)
    aliases, preset, tape, state, body = cli.expr(path, '''[[plug.pianoteq().bundle, plug.surge().bundle,
        plug.chimera().bundle, plug.orbitcab().bundle, plug.chowtape().bundle],
        plug.surge("test.state").state, plug.chowtape_driven().params,
        plug.chimera(lyrics = "unit", child = 1.5, start_syllable = 2.6).state_nih_json,
        plug.chimera(gain_db = -9, params = {Breath: 0.77}).params]''')
    assert aliases == ['default', 'surge', 'chimera', 'orbitcab', 'chowtape'] and preset == 'test.state'
    assert [tape[k] for k in ('p95852938', 'p113638', 'p1222066186', 'p3117129981')] == [0.42, 0.48, 1, 2]
    settings = json.loads(json.loads(state)['fields']['settings'])
    assert settings['lyrics'] == 'unit' and settings['body']['child'] == 1 and settings['startSyllable'] == 3
    assert body['Gain'] == 0.5 and body['Breath'] == 0.77


def installed_packs(cli, available=False):
    home = Path(os.environ['HOME'])
    env = {'XDG_DATA_HOME': os.environ.get('XDG_DATA_HOME') or str(home / '.local/share')}
    programs = list(zip(PACKS, PROGRAMS, KEYS))
    if available:
        programs.append(('unreal', 'sustain_down_0', 40))
    for family, program, note in programs:
        path = cli.score('native', f'track tone = note({note}, 2beats) -> lib.{program}() -> master\n', [(family, 'lib')])
        report = cli.inventory(path, env=env, installed=True)
        if available:
            missing = sum(item.get('reason') == 'missing' for item in report['samples'])
            absent_program = any(item.get('failure', {}).get('reason') == 'ProgramNotFound'
                                 for device in report['instruments'] for item in device['inputs'])
            if (missing and missing == len(report['samples'])) or (absent_program and not report['samples']):
                print(f'{family}.{program}: not installed; skipped')
                continue
        assert report['samples'] and all(s['status'] in ('verified', 'silent') for s in report['samples']), family
        assert any(s['status'] == 'verified' for s in report['samples']), family
        out = cli.root / f'{family}-{program}'
        cli.run('stems', path, '--format', 'wav', '--out-dir', out, env=env, installed=True)
        data = (out / 'tone.wav').read_bytes()
        assert data[48:52] == b'data' and struct.unpack_from('<HH', data, 20) == (3, 2), family
        pcm = memoryview(data)[56:].cast('f')
        assert all(map(math.isfinite, pcm)) and max(map(abs, pcm)) > 1e-6, family
        print(f'{family}.{program}: {len(report["samples"])} installed samples; audible native stem')


def installed_plugins(cli):
    # No hosting or discovery scan. Actual activation is a separate host qualification.
    env = {k: os.environ[k] for k in ('BMZ_PLUGIN_CONFIG', 'MZ_PLUGIN_CONFIG') if k in os.environ}
    env['XDG_CONFIG_HOME'] = os.environ.get('XDG_CONFIG_HOME') or str(Path(os.environ['HOME']) / '.config')
    body = ''.join(f'track unit{i} = note(C4) -> ' + ('synth.studio() -> ' if i >= 3 else '') +
                   f'lib.{name}() -> master\n' for i, name in enumerate(PLUGINS))
    path = cli.score('aliases', body, [('plugins', 'lib')])
    rows = cli.inventory(path, env=env, installed=True)['plugins']
    assert len(rows) == len(PLUGINS)
    missing = []
    for name, row in zip(PLUGINS, rows):
        assert not row['hosted']
        if row['status'] not in ('verified', 'readable'):
            missing.append(name)
    print(f'plugins: {len(rows) - len(missing)} of {len(rows)} local aliases readable without hosting')
    assert not missing, ('unresolved plugin files or state', missing)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--installed', action='store_true', help='also run both installed-input probes')
    parser.add_argument('--installed-packs', action='store_true', help='also render five native installed programs')
    parser.add_argument('--installed-plugins', action='store_true', help='also inspect installed alias files without hosting')
    parser.add_argument('--available-packs', action='store_true', help='render available programs; skip wholly absent packs')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='bmz-resources-') as temp:
        cli = Probe(args.binary.resolve(strict=True), Path(temp))
        resources(cli)
        module_access(args.binary.resolve(strict=True))
        external(cli)
        wrappers(cli)
        print('R10: redacted preflight; O2: six detached wrapper families')
        if args.installed or args.installed_packs or args.available_packs:
            installed_packs(cli, available=args.available_packs and not (args.installed or args.installed_packs))
        if args.installed or args.installed_plugins:
            installed_plugins(cli)


if __name__ == '__main__':
    main()
