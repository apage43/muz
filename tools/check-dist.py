#!/usr/bin/env python3
"""Exercise both extracted distributions without a checkout, display, device or ambient registry."""

import argparse
from base64 import b64decode, b64encode
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import wave
import xml.etree.ElementTree as ET
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
DATA = Path('share/bmz')


def extract(source, root, profile):
    digests = {}
    with tarfile.open(source) as archive:
        for member in archive:
            rel = Path(member.name)
            assert member.isfile() and not rel.is_absolute() and '..' not in rel.parts
            assert member.name == rel.as_posix() and member.name not in digests
            assert rel.parts[0] in ('bin', 'lib', 'README.txt', 'share')
            target = root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            digest = hashlib.sha256()
            with archive.extractfile(member) as src, target.open('xb') as dst:
                while chunk := src.read(1 << 20):
                    digest.update(chunk)
                    dst.write(chunk)
            target.chmod(member.mode)
            digests[member.name] = digest.hexdigest()
            if rel.parts[0] == 'share' or target.suffix in ('.txt', '.py'):
                assert os.fsencode(ROOT) not in target.read_bytes(), 'checkout reference in release data'
    manifest = json.loads((root / DATA / 'manifest.json').read_bytes())
    del digests[str(DATA / 'manifest.json')]
    assert manifest['sha256'] == digests and manifest['profile'] == profile
    assert manifest['platform'] == 'linux-x86_64' and manifest['system_libraries']
    assert (root / 'README.txt').is_file() and (root / DATA / 'package.lock').is_file()
    licenses = root / DATA / 'licenses'
    for entry in manifest['toolchain']['dependencies'].values():
        for name in [entry['license'], *entry.get('notices', [])]:
            assert (licenses / name).stat().st_size > 500, name
    assert b'Carnegie Mellon' in (licenses / 'cmudict.LICENSE').read_bytes()
    assert b'muz2 contributors' in (licenses / 'muz2.LICENSE').read_bytes()
    assert b'Steinberg' in (licenses / 'vst3.LICENSE').read_bytes()
    assert b'Permission is hereby granted' in (licenses / 'clap.LICENSE').read_bytes()
    assert len(list((root / DATA / 'std').glob('*.mz'))) == 17
    assert len(list((root / DATA / 'packs').glob('*.mz'))) == 6
    assert len(list((root / DATA / 'examples').rglob('*.mz'))) == 16
    skills = root / DATA / 'skills'
    for name in ('note', 'request', 'ab', 'visualizer'):
        assert (skills / f'bmz-{name}/SKILL.md').is_file()
    assert (skills / 'bmz-visualizer/visualize.py').is_file()
    bins = {'bmz', 'bmz-host', 'soulx_singer.py'}
    libs = {'BMZ.clap'}
    assert ('X11' in manifest['toolchain']['development_libraries']) == (profile == 'full')
    host = manifest['native']['bin/bmz-host']
    assert any(lib.startswith('libX11.') for lib in host['needed']) == (profile == 'full')
    if profile == 'full':
        bins.update(('bmz-desk', 'bmz-output'))
        libs.add('libwgpu_native.so')
        assert (licenses / 'wgpu.LICENSE').is_file()
        assert manifest['native']['bin/bmz-desk']['runpath'] == ['$ORIGIN/lib:$ORIGIN/../lib']
    else:
        assert not any('wgpu' in lib for lib in manifest['system_libraries'])
    assert {p.name for p in (root / 'bin').iterdir()} == bins
    assert {p.name for p in (root / 'lib').iterdir()} == libs
    assert all(os.access(root / 'bin' / p, os.X_OK) for p in bins)
    assert set(manifest['native']) == {f'bin/{p}' for p in bins if not p.endswith('.py')} | {f'lib/{p}' for p in libs}
    return manifest


def environment(work, install):
    env = {'PATH': str(install / 'bin') + ':' + os.defpath, 'LC_ALL': 'C.UTF-8', 'BMZ_OUTPUT': 'null',
           'PYTHONDONTWRITEBYTECODE': '1'}
    for key in ('HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_STATE_HOME', 'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR', 'TMPDIR'):
        (work / key).mkdir(mode=0o700)
        env[key] = str(work / key)
    return env


def layouts(run, root, work):
    tool = root / DATA / 'tools/package_bmz_clap.py'
    linux = root / 'lib/BMZ.clap'
    for platform in ('linux', 'windows', 'macos'):
        # Non-Linux files test layout only; they are never passed to a loader.
        source = linux if platform == 'linux' else work / ('example.dll' if platform == 'windows' else 'example.dylib')
        if source != linux:
            source.write_bytes(b'layout probe\0' + bytes(range(32)))
        out = work / platform
        cmd = (tool, '--platform', platform, '--out', out, '--cdylib', source, '--version', '2.4.1')
        run(*cmd)
        plugin = out / 'BMZ.clap'
        if platform == 'macos':
            contents = plugin / 'Contents'
            info = plistlib.loads((contents / 'Info.plist').read_bytes())
            assert info['CFBundlePackageType'] == 'BNDL' and info['CFBundleVersion'] == '2.4.1'
            assert info['CFBundleIdentifier'] == 'com.plausiblyreliable.bmz'
            assert (contents / 'PkgInfo').read_bytes() == b'BNDL????'
            plugin = contents / 'MacOS' / info['CFBundleExecutable']
            assert plugin.name == 'BMZ' and os.access(plugin, os.X_OK)
        run(*cmd, reject=True)
        assert plugin.read_bytes() == source.read_bytes()
    run(tool, '--platform', 'linux', '--out', work / 'empty', reject=True)
    assert not (work / 'empty/BMZ.clap').exists()


def juce(run, tools, work):
    tool = tools / 'juce_state.py'
    old, new = b' <a/>\n', b'<preset value="1"/>\r\n'
    xml, state, result = work / 'edit.xml', work / 'input.state', work / 'result.state'
    for form, tag in [('VC2', b'VC2!'), ('VstW', b'VstW'), ('sub3', b'sub3'), ('xml', b'')]:
        def encoded(body, reserved=bytes(range(24))):
            if not tag:
                return body
            return tag + struct.pack('<I', len(body)) + (reserved if form == 'sub3' else b'') + body
        xml.write_bytes(old)
        run(tool, '--wrap', xml, '--magic', form, '--state', result)
        plain = result.read_bytes()
        assert plain == encoded(old, bytes(24)) + (b'\0' if form == 'VC2' else b'')
        # Preserve *nonzero* reserved bytes, a vendor trailer and the controller.
        def frame(body):
            component = encoded(body) + (b'\0\xfftail' if tag else b'')
            return b'MZV3' + struct.pack('<I', len(component)) + component + b'\x01control'
        state.write_bytes(frame(old))
        xml.unlink()
        run(tool, '--unwrap', state, '--payload', xml, '--magic', form)
        assert xml.read_bytes() == old
        run(tool, '--check', state, '--xml', xml)
        xml.write_bytes(new)
        run(tool, '--check', state, '--xml', xml, reject=True)
        run(tool, '--wrap', xml, '--state', result, '--template', state)
        assert result.read_bytes() == frame(new)
    for bad in (b'VC2!', b'sub3' + bytes(10), b'VstW\xff\xff\xff\xff', b'MZV3\x10\0\0\0'):
        state.write_bytes(bad)
        run(tool, '--unwrap', state, '--payload', xml, reject=True)
        assert xml.read_bytes() == new


def piano(run, tools, work, env, bmz, probe):
    tool = tools / 'pianoteq_state.py'
    spec = importlib.util.spec_from_file_location('packaged_piano', tool)
    p = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(p)
    old = b'PrVK\x03\0\0\0old'
    program = b'PrVK\x05\0\0\0probe\0\xff'
    state = bytearray(204) + old + b'bank trailer'
    for at, sig in ((0, b'VstW'), (16, b'CcnK'), (24, b'FBCh'), (32, b'Pt9q'), (176, bytes.fromhex('a09813fe02000000'))):
        state[at:at + len(sig)] = sig
    for at, value in ((20, len(state) - 24), (36, 0x00090204), (172, len(state) - 176)):
        struct.pack_into('>I', state, at, value)
    struct.pack_into('<I', state, 188, len(old) + 12)
    struct.pack_into('<I', state, 200, len(old))
    fxp = bytearray(60) + program
    fxp[:4], fxp[8:12], fxp[16:20], fxp[28:33] = b'CcnK', b'FPCh', b'Pt9q', b'probe'
    struct.pack_into('>I', fxp, 4, len(fxp) - 8)
    struct.pack_into('>I', fxp, 56, len(program))
    assert p.fxp_program(fxp) == (program, 'probe')
    changed = p.with_program(state, program)
    assert p.component_preset(changed) == program and p.with_program(changed, old) == state
    saved = work / 'component.state'
    saved.write_bytes(b'MZV3' + struct.pack('<I', len(changed)) + changed + b'controller')
    run(tool, '--inspect', saved)
    saved.write_bytes(p.with_program(state, program + b'\x0b\0\0\0LEAN-PRESET'))
    run(tool, '--inspect', saved, reject=True)
    for at in (20, 36, 172, 188, 200, 204):
        damaged = bytearray(changed)
        damaged[at] ^= 1
        saved.write_bytes(damaged)
        run(tool, '--inspect', saved, reject=True)

    if probe is None:
        return
    # Drive the exact host command used for commercial captures against the
    # repository's VST3 probe. No proprietary installation or preset is used.
    config = Path(env['XDG_CONFIG_HOME'])
    cls = '112233445566778899AABBCCDDEEFF02'
    # The fixture contains a competing project alias. Resolve in the real
    # private working directory, not in the checkout running this test.
    project = work / 'plugins.json'
    project.write_text(json.dumps({'probe': {'path': str(probe), 'class': 'project'}}))
    selected_by_tool = """import os, runpy, sys
resolve = runpy.run_path(sys.argv[1])['resolve_plugin']
print(resolve('probe', None, os.environ)[1])
"""
    assert run(sys.executable, '-c', selected_by_tool, tool).strip() == b'project'
    for sub, field in [('mz', 'class'), ('bmz', 'plugin_id')]:
        registry = config / sub / 'plugins.json'
        registry.parent.mkdir()
        registry.write_text(json.dumps({'probe': {'path': '../Probe.vst3', field: cls}}))
        plugin, selected, used = p.resolve_plugin('probe', None, env)
        assert plugin.resolve() == probe and selected == cls and used == registry
        assert run(sys.executable, '-c', selected_by_tool, tool).strip() == cls.encode()
    explicit = dict(env, BMZ_PLUGIN_CONFIG=str(config / 'mz/plugins.json'), MZ_PLUGIN_CONFIG=str(registry))
    assert p.resolve_plugin('probe', 'override', explicit)[1:] == ('override', config / 'mz/plugins.json')
    preset = work / 'preset.state'
    preset.write_bytes(struct.pack('<dd', 0.625, 0))
    restored = p.device_state(bmz, plugin, selected, env, work / 'checked.state', preset)
    assert restored == preset.read_bytes()
    assert p.device_state(bmz, plugin, selected, env, work / 'base.state') != restored
    prefs = work / 'test.prefs'
    original = '<PROPERTIES><VALUE name="user_root_folder" val="original"/></PROPERTIES>'
    prefs.write_text(original)
    bad = work / 'probe.fxp'
    bad.write_bytes(fxp)
    prior = saved.read_bytes()
    run(tool, '--plugin', 'probe', '--fxp', bad, '--prefs', prefs, '-o', saved, reject=True)
    assert saved.read_bytes() == prior and prefs.read_text() == original
    assert not list(work.glob('.bmz-piano-*'))


def singer(run, root, work, env):
    # Inventory must find the relocated adapter even without any model files.
    song = work / 'voice.mz'
    song.write_text('piece voice\nmeter 4/4\ntempo 120bpm\nform verse:1\ntail 0s\n'
                    'part line in verse : Vocal(voice = "alto", mode = Melody) {\n'
                    '  score { | c5:h d5:h | }\n  lyrics "hold on"\n}\n'
                    'track vox = line -> vocal.synth() -> master\n')
    adapter = root / 'bin/soulx_singer.py'
    other = root / 'other bin'
    settings = {'BMZ_VOCAL_BACKEND': 'soulx', 'PATH': f"{other}:{env['PATH']}"}

    def available():
        report = json.loads(run('bmz', 'check', song, '--inventory', '--no-daemon', '--json', extra=settings))
        voice, = report['vocals']
        assert voice['backend'] == 'external' and 'missing' in voice['dependencies']
        return voice['executable_available']

    assert available()
    moved = adapter.rename(other / adapter.name)
    try:
        assert not available()
    finally:
        moved.rename(adapter)
    # The old track protocol can render an empty track without installed
    # Python packages. Check both the actual duration and the private cache.
    data = json.dumps(dict(protocol=2, sample_rate=24000, total_frames=101, notes=[])).encode()
    reply = json.loads(run(sys.executable, '-S', adapter, payload=data))
    path = Path(reply['audio_path']).resolve(strict=True)
    assert reply['ok'] and reply['protocol'] == 3 and path.is_relative_to(work / 'XDG_CACHE_HOME/bmz')
    with wave.open(str(path), 'rb') as audio:
        assert audio.getparams()[:4] == (1, 2, 24000, 101) and audio.readframes(101) == bytes(202)


def sandbox(work, root, libraries):
    # Give native commands only this extraction, private work and the loader's
    # actual dependency closure. No checkout, system commands or plugin SDK.
    cmd = ['bwrap', '--die-with-parent', '--unshare-all', '--new-session', '--proc', '/proc', '--dev', '/dev',
           '--tmpfs', '/tmp', '--bind', work, work, '--ro-bind', root, root, '--chdir', work,
           '--ro-bind-try', '/etc/ld.so.cache', '/etc/ld.so.cache']
    for library in sorted(libraries):
        cmd.extend(('--ro-bind', library, library))
    return [*cmd, '--']


def portable_revision(run, data, work):
    piece = work / 'portable'
    piece.mkdir()
    score = ('piece portable\nuse "std/mix" as mix\nuse "packs/plugins.mz" as devices\n'
             'form a:1\ntrack tone = note(C4) -> synth.studio() -> master\n')
    (piece / 'spine.mz').write_text(score)
    moved = shutil.copytree(piece, work / 'nested/another depth/copy')

    def evaluate(target, **env):
        return json.loads(run('bmz', 'eval', target, '--json', extra=env))

    installed = evaluate(piece)
    revision = installed['revision']
    modules = [data / 'std/mix.mz', data / 'packs/plugins.mz']
    assert all(str(p) in installed['loaded_files'] for p in modules)
    assert evaluate(moved)['revision'] == evaluate(moved / 'spine.mz')['revision'] == revision
    # Remove each independently: neither the stock std nor pack path may
    # make existing reviews stale when the identical built-in is used.
    for module in modules:
        saved = module.rename(work / module.name)
        try:
            fallback = evaluate(moved)
            assert 'embedded:' + str(module.relative_to(data)) in fallback['loaded_files']
            assert fallback['revision'] == revision
            module.write_bytes(saved.read_bytes() + b'\n')
            assert evaluate(moved)['revision'] != revision
        finally:
            saved.replace(module)

    # A matching filename and identical bytes in an override are not stock.
    override = work / 'other/share/bmz'
    (override / 'std').mkdir(parents=True)
    shutil.copyfile(modules[0], override / 'std/mix.mz')
    assert evaluate(moved, BMZ_STD_DIR=str(override))['revision'] != revision
    (moved / 'spine.mz').write_text(score.replace('C4', 'D4'))
    assert evaluate(moved)['revision'] != revision
    (moved / 'spine.mz').write_text(score)
    assert evaluate(moved)['revision'] == revision
    (moved / 'std').mkdir()
    shutil.copyfile(modules[0], moved / 'std/mix.mz')
    assert b'E0370' in run('bmz', 'eval', moved, '--json', reject=True)


def recover_project(run, root, work):
    source, dest = work / 'old.dawproject', work / 'copy.dawproject'
    tool = (sys.executable, root / DATA / 'tools/recover_dawproject.py', source, '-o', dest,
            '--bmz', root / 'bin/bmz', '--plugin', root / 'lib/BMZ.clap')
    old = 'com.plausiblyreliable.muz2.instrument'

    def string(text):
        return struct.pack('<I', len(text)) + text

    def preset(kind):
        tail = b'{"voice_mode":"Poly","patch":null,"asset_path":null}'
        return (b'MZDS\x01\0\0\0' + string(kind) + struct.pack('<IH', 1, 0) +
                string(b'gain_db') + struct.pack('<f', -21) + string(tail))

    raw, patch = preset(b'synth.drums'), preset(b'patch.unresolved')
    def write(*, unresolved=False, mirror=-21, state=raw, comment=raw, role='instrument'):
        project = ET.Element('Project', version='1.0')
        device = ET.SubElement(project, 'ClapPlugin', deviceID=old, deviceRole=role,
                               comment='muz2-state:' + b64encode(comment).decode())
        ET.SubElement(device, 'State', path='plugins/old.clap-preset')
        ET.SubElement(ET.SubElement(device, 'Parameters'), 'RealParameter', parameterID='0', id='gain',
                      name='gain_db', unit='decibel', min='-96', max='24', value=str(mirror))
        lane = ET.SubElement(project, 'Points', unit='decibel')
        ET.SubElement(lane, 'Target', parameter='gain')
        ET.SubElement(lane, 'RealPoint', time='1', value='-36', interpolation='linear')
        with ZipFile(source, 'w') as z:
            if unresolved:
                other = ET.SubElement(project, 'ClapPlugin', deviceID=old, deviceRole='instrument',
                                      comment='muz2-state:' + b64encode(patch).decode())
                ET.SubElement(other, 'State', path='plugins/other.clap-preset')
                z.writestr('plugins/other.clap-preset', patch)
            z.writestr('plugins/old.clap-preset', state)
            z.writestr('project.xml', ET.tostring(project))
            z.writestr('audio/stem.wav', b'unrelated data')

    for options in (dict(mirror=-12), dict(state=raw[:-1], comment=raw[:-1]), dict(role='audioFX'),
                    dict(comment=patch), dict(unresolved=True)):
        write(**options)
        run(*tool, reject=True)
        assert not dest.exists()
    original = source.read_bytes()
    assert b'PARTIAL' in run(*tool, '--keep-patches')
    with ZipFile(dest) as z:
        project = ET.fromstring(z.read('project.xml'))
        device, other = project.findall('ClapPlugin')
        assert other.get('deviceID') == old and z.read(other.find('State').get('path')) == patch
        assert z.read('audio/stem.wav') == b'unrelated data' and 'plugins/old.clap-preset' not in z.namelist()
        new = 'com.plausiblyreliable.bmz.instrument'
        state = b64decode(device.attrib['comment'].split(':', 1)[1], validate=True)
        assert device.get('deviceID') == new and state.startswith(b'MZDS\x02' + raw[5:41])
        assert z.read(device.find('State').get('path')) == b'clap' + struct.pack('>I', len(new)) + new.encode() + state
        assert float(device.find('Parameters/RealParameter').get('value')) == .625
        assert project.find('Points').get('unit') == 'normalized'
        assert float(project.find('Points/RealPoint').get('value')) == .5
    saved = dest.read_bytes()
    run(*tool, '--keep-patches', reject=True)
    assert source.read_bytes() == original and dest.read_bytes() == saved


def qualify(archive, profile, work, *, headless_only, isolated):
    unpacked = work / 'unpacked'
    manifest = extract(archive, unpacked, profile)
    root = work / 'moved installation'
    unpacked.rename(root)
    env = environment(work, root)
    prefix = []

    def run(*args, reject=False, extra=None, payload=b''):
        if prefix and args[0] == 'bmz':
            args = (*prefix, root / 'bin/bmz', *args[1:])
        result = subprocess.run(args, cwd=work, env={**env, **(extra or {})}, input=payload, capture_output=True, timeout=30)
        if reject:
            assert 0 < result.returncode < 128 and b'Traceback' not in result.stderr, Path(args[0]).name
        else:
            assert result.returncode == 0, (Path(args[0]).name, str(args[1]), result.returncode,
                                            result.stderr.replace(os.fsencode(work), b'<test>')[:300])
        return result.stdout

    libraries = set()
    for name in manifest['native']:
        links = run('ldd', root / name)
        assert b'not found' not in links and os.fsencode(ROOT) not in links, name
        if profile == 'headless':
            for row in links.decode().splitlines():
                entry = row.strip().rsplit(' (', 1)[0]
                assert not entry.startswith(('libX11.', 'libxcb', 'libxkbcommon', 'libwayland-', 'libwgpu',
                                             'libvulkan.', 'libasound.', 'libpipewire-', 'libpulse', 'libjack.')), row
                # Some loaders show the interpreter's absolute name and
                # its resolved path on opposite sides of the arrow.
                libraries.update(path for path in entry.split(' => ') if path.startswith('/'))
        if name == 'bin/bmz-desk':
            line = next(s for s in links.decode().splitlines() if 'libwgpu_native.so =>' in s)
            assert Path(line.split('=> ', 1)[1].rsplit(' (', 1)[0]).resolve() == root / 'lib/libwgpu_native.so'
    if isolated:
        prefix = sandbox(work, root, libraries)

    # A working copy on PATH must not hide a broken sibling installation.
    spare = root / 'other bin'
    spare.mkdir()

    def unavailable(name, *args):
        sibling, displaced = root / 'bin' / name, spare / name
        if sibling.exists():
            sibling.rename(displaced)
        try:
            error = json.loads(run('bmz', *args, '--json', reject=True, extra={'PATH': f"{spare}:{env['PATH']}"}))
            assert name in error['error']['message'], error
        finally:
            if displaced.exists():
                displaced.rename(sibling)

    assert b'BMZ' in run('bmz', 'docs')
    assert b'std/selftest.mz' in run('bmz', 'docs', 'std')
    data = root / DATA
    portable_revision(run, data, work)
    # This module cannot be satisfied by the compiler's embedded copy.
    (data / 'std/install_probe.mz').write_text('let marker = 314\n')
    source = work / 'install_test.mz'
    source.write_text('piece install_test\nuse "std/install_probe" as probe\nform a:1\ncheck probe.marker == 314\n')
    run('bmz', 'check', source, '--no-daemon')
    for path in ('examples/polyrhythm_etude', 'std/selftest.mz', 'packs/plugins.mz'):
        rows = json.loads(run('bmz', 'check', data / path, '--no-daemon', '--json'))
        assert all(row['status'] not in ('Failed', 'Warned') for row in rows)
    scan = ('devices', 'list', '--scan', root / 'lib/BMZ.clap', '--no-daemon')
    unavailable('bmz-host', *scan)
    descriptors = json.loads(run('bmz', *scan, '--json'))
    assert {row['id'] for row in descriptors} == {'com.plausiblyreliable.bmz.instrument', 'com.plausiblyreliable.bmz.fx'}
    instrument = json.loads(run('bmz', 'devices', 'inspect', root / 'lib/BMZ.clap', '--class',
                                'com.plausiblyreliable.bmz.instrument', '--no-daemon', '--json'))
    assert instrument['instrument'] and instrument['outputs'] and not instrument['editor']
    recover_project(run, root, work)
    probe = None
    if not headless_only:
        # Only these third-party test modules themselves need X11. Neither
        # ships in an archive nor participates in the isolated Linux proof.
        fixtures = ROOT / 'build/host/fixtures'
        config = Path(env['XDG_CONFIG_HOME'])
        probe = shutil.copytree(fixtures / 'Probe.vst3', config / 'Probe.vst3')
        for plugin in (probe, shutil.copyfile(fixtures / 'Probe.clap', config / 'Probe.clap')):
            info = json.loads(run('bmz', 'devices', 'inspect', plugin, '--no-daemon', '--json'))
            assert info['name'] == 'Probe Synth' and info['editor'] == (profile == 'full'), info
    score = work / 'signal.mz'
    score.write_text('piece signal\nmeter 1/4\ntempo 240bpm\nform test:1\ntail 0s\n'
                     'track tone = note(C4, 1beats) -> synth.studio() -> master @ -6dB\n')
    report = json.loads(run('bmz', 'render', score, '--no-daemon', '-o', 'signal.wav', '--json'))
    raw = (work / 'signal.wav').read_bytes()
    assert report['frames'] == 12000 and hashlib.sha256(raw).hexdigest() == report['files'][0]['file_sha256']
    assert max(map(abs, memoryview(raw)[-12000 * 8:].cast('f'))) > 0
    unavailable('bmz-desk', 'desk', score, '--check-engine')
    if profile == 'full':
        unavailable('bmz-output', 'desk', score, '--check-engine')
        playback = json.loads(run('bmz', 'desk', score, '--check-engine', '--period', '512', '--json',
                                  extra={'BMZ_PROFILE': 'play'}))
        assert playback['seek']['outcome'] == 'live' and playback['frames'] > 0
        assert playback['reference_blake3'] == playback['pcm_blake3'] and playback['sink_peak'] > 0
    else:
        singer(run, root, work, env)
        layouts(run, root, work)
        juce(run, data / 'tools', work)
        piano(run, data / 'tools', work, env, root / 'bin/bmz', probe)
    print(f'{profile}: moved archive, native dependencies, manual, render, CLAP and missing siblings passed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dir', type=Path, default=ROOT / 'build/dist')
    parser.add_argument('--headless-only', action='store_true', help='no Desk archive or X11-linked test fixtures')
    parser.add_argument('--isolated', action='store_true', help='run headless native commands under Bubblewrap')
    args = parser.parse_args()
    if args.isolated and not args.headless_only:
        parser.error('--isolated requires --headless-only')
    directory = args.dir.resolve()
    original = Path.cwd()
    sys.dont_write_bytecode = True
    for profile in (('headless',) if args.headless_only else ('headless', 'full')):
        with tempfile.TemporaryDirectory(prefix='bmz release ') as tmp:
            work = Path(tmp).resolve()
            try:
                os.chdir(work)
                qualify(directory / f'bmz-linux-x86_64-{profile}.tar.gz', profile, work,
                        headless_only=args.headless_only, isolated=args.isolated)
            finally:
                os.chdir(original)
    if args.headless_only:
        print('Headless only' + (' (native commands isolated)' if args.isolated else '') +
              ': singer adapter, JUCE, offline Pianoteq framing and CLAP layouts passed; external probes and Desk not run')
    else:
        print('Singer adapter, JUCE, offline Pianoteq framing, probe VST3 state, editor capabilities, paced output and CLAP layouts passed; '
              'commercial capture, foreign runtimes and hardware not tested')


if __name__ == '__main__':
    main()
