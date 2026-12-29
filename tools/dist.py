#!/usr/bin/env python3
"""Package prebuilt Linux x86-64 BMZ products into a flat, relocatable archive."""

import argparse
import gzip
import hashlib
import io
import mmap
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / 'build'
SHARE = 'share/bmz'
TOOLS = ('juce_state.py', 'pianoteq_state.py', 'package_bmz_clap.py', 'recover_dawproject.py')
SKILLS = ('bmz-ab', 'bmz-note', 'bmz-request', 'bmz-visualizer')
# Publish only public inputs, never a personal score, sample, state or cache
# that happens to sit alongside the examples or library.
MODULES = {
    'std': '''arrange automation checks gestures mix patterns perform physical piano selftest slicer
              strings synthesis vocals voicings wavetables woodwinds''',
    'packs': 'karoryfer plugins sonatina unreal virtuosity_drums vsco2',
    'examples': '''decision/spine decision/tape_warmth chamber_miniature centrifuge_band midnight_arpeggio
                   polyrhythm_etude/bass polyrhythm_etude/drums polyrhythm_etude/lead polyrhythm_etude/spine
                   string_etude_01_cello_one_pitch_four_ways string_etude_02_violin_cantabile_and_shifts
                   string_etude_03_violin_agility_strokes string_etude_04_cello_polyphony_and_pluck
                   string_etude_05_viola_elegy_and_mute string_etude_06_contrabass_scherzo
                   string_etude_07_quartet_and_section_divisi''',
}
RUNPATH = '$ORIGIN/lib:$ORIGIN/../lib'


def command(*args):
    return subprocess.check_output(args, env=dict(os.environ, LC_ALL='C'), text=True)


def native_info(path: Path):
    text = command('readelf', '-WhdV', path)
    if 'ELF64' not in text or not re.search(r'Machine:.*X86-64', text):
        raise ValueError(f'{path.name} is not an x86-64 ELF')
    needed = sorted(re.findall(r'\(NEEDED\).*?\[([^]]+)\]', text))
    runpaths = re.findall(r'\(RUNPATH\).*?\[([^]]*)\]', text)
    desk = path.name == 'bmz-desk'
    if not needed or any('/' in n for n in needed) or '(RPATH)' in text or runpaths != ([RUNPATH] if desk else []):
        raise ValueError(f'{path.name}: missing or non-portable dynamic linkage; rebuild before packaging')
    if desk != ('libwgpu_native.so' in needed):
        raise ValueError(f'{path.name}: unexpected GPU linkage')
    return {'needed': needed, 'runpath': runpaths,
            'symbol_versions': sorted(set(re.findall(r'Name: ([A-Za-z0-9_.-]+)', text)))}


def toolchain(full: bool):
    versions = {}
    for tool in ('clang', 'clang++', 'cc', 'llvm-link', 'readelf'):
        match = re.search(r'\b\d+\.\d+(?:\.\d+)?\b', command(tool, '--version'))
        if not match:
            raise ValueError(f'cannot identify installed {tool} version')
        versions[tool] = match[0]
    packages = {
        'muz2': {'license': 'muz2.LICENSE', 'source': 'muz2 contributors: modules, examples, wrappers and adapted helpers'},
        'Blood': {'version': '0.0.23', 'source': 'https://github.com/anomalyco/blood/releases/tag/v0.0.23',
                  'archive_sha256': '22bc7b4896607dfc0d69dab91db54416b94367b81646e77d12054f682866ec9a',
                  'license': 'blood.LICENSE', 'notices': ['blood-notices.md', 'UNICODE-LICENSE.txt']},
        'CLAP': {'version': '1.2.6', 'source': 'https://github.com/free-audio/clap/tree/1.2.6',
                 'archive_sha256': '6548b5831ad9e92551c752753e535b18fead4001165ef1df8e643efefa7133b7',
                 'license': 'clap.LICENSE'},
        'VST3 interfaces': {'version': '3.8.0_build_66', 'license': 'vst3.LICENSE',
                            'source': 'https://github.com/steinbergmedia/vst3_pluginterfaces/tree/v3.8.0_build_66',
                            'archive_sha256': 'c922f0a35f2c093dfcb24ccd95282e70d00cc2de42fc0c8ac1577398ffe7b6d4'},
        'CMUdict': {'license': 'cmudict.LICENSE', 'source': 'https://www.speech.cs.cmu.edu/cgi-bin/cmudict'},
    }
    if full:
        packages['Blood UI'] = {'version': '0.0.23', 'license': 'blood.LICENSE',
                                'source': 'https://github.com/anomalyco/blood/tree/f3fc22cb0beab5bef698feaf274a7d472deb61af',
                                'archive_sha256': 'c60354962c04f70e8a442c07977edf244d5383e2d626469df023f9e4fc55b4f9'}
        packages['wgpu-native'] = {'version': '29.0.1.1', 'license': 'wgpu.LICENSE',
                                   'source': 'https://github.com/gfx-rs/wgpu-native/releases/tag/v29.0.1.1',
                                   'archive_sha256': '95a4d90c071005a98d03eab348beaa6b07e16eb00d1dcdb9f8348f75eb97ec5a'}
    return {'installed_tool_versions': versions, 'dependencies': packages,
            'build': 'Blood --release, Clang C/C++, LLVM tools and C headers, Make, Python 3.10+, GNU binutils, curl, tar, unzip',
            'development_libraries': ['LLVM', 'OpenSSL 3', 'WavPack'] +
            (['X11', 'Wayland client', 'xkbcommon', 'XCB/RandR', 'FreeType', 'HarfBuzz', 'Fontconfig', 'D-Bus',
              'PulseAudio headers', 'ALSA', 'PipeWire 0.3 / SPA'] if full else [])}


def inputs(full: bool):
    host = BUILD / 'host' / ('full' if full else 'headless') / 'bmz-host'
    native = {'bin/bmz': BUILD / 'bmz', 'bin/bmz-host': host, 'lib/BMZ.clap': BUILD / 'BMZ.clap'}
    licenses = {
        'muz2.LICENSE': ROOT / 'tools/release/muz2.LICENSE',
        'blood.LICENSE': ROOT / '.tools/blood/LICENSE',
        'blood-notices.md': ROOT / '.tools/blood/THIRD-PARTY-NOTICES.md',
        'UNICODE-LICENSE.txt': ROOT / '.tools/blood/UNICODE-LICENSE.txt',
        'cmudict.LICENSE': ROOT / 'pkg/gate/cmudict.LICENSE',
        'vst3.LICENSE': BUILD / 'host/vst3-3.8.0_build_66/pluginterfaces/LICENSE.txt',
    }
    with tarfile.open(BUILD / 'dsp/clap.tar.gz') as sdk:
        licenses['clap.LICENSE'] = sdk.extractfile('clap-1.2.6/LICENSE').read()
    if full:
        native.update({'bin/bmz-desk': BUILD / 'bmz-desk', 'bin/bmz-output': BUILD / 'bmz-output',
                       'lib/libwgpu_native.so': ROOT / '.tools/wgpu/lib/libwgpu_native.so'})
        licenses['wgpu.LICENSE'] = ROOT / 'tools/release/wgpu.LICENSE'
    files = {**native, 'bin/soulx_singer.py': BUILD / 'soulx_singer.py',
             'README.txt': ROOT / 'tools/release/README.txt', f'{SHARE}/package.lock': ROOT / 'package.lock'}
    files.update({f'{SHARE}/licenses/{name}': source for name, source in licenses.items()})
    for tool in TOOLS:
        files[f'{SHARE}/tools/{tool}'] = ROOT / 'tools' / tool
    for folder, modules in MODULES.items():
        for module in modules.split():
            path = f'{folder}/{module}.mz'
            files[f'{SHARE}/{path}'] = ROOT / path
    skills = ROOT / 'skills'
    for skill in SKILLS:
        if not (skills / skill / 'SKILL.md').is_file():
            raise ValueError(f'missing {skill} recipe')
    if not (skills / 'bmz-visualizer/visualize.py').is_file():
        raise ValueError('missing visualizer helper')
    for path in skills.rglob('*'):
        rel = path.relative_to(ROOT)
        if any(s.startswith('.') or s == '__pycache__' for s in rel.parts) or path.is_dir():
            continue
        if path.suffix in ('.md', '.py', '.js', '.html', '.css', '.sh', '.txt', '.mz'):
            files[f'{SHARE}/{rel.as_posix()}'] = path
    for name, source in files.items():
        if isinstance(source, Path) and (source.resolve() != source or not source.is_file()):
            raise ValueError(f'{name}: expected a regular input, not a symlink or missing file')
    return native, files


def add(archive, name, source, executable):
    member = tarfile.TarInfo(name)
    member.mode = 0o755 if executable else 0o644
    if isinstance(source, Path) and name.startswith(('bin/', 'lib/')) and not name.endswith('.py'):
        with source.open('rb') as binary, mmap.mmap(binary.fileno(), 0, access=mmap.ACCESS_READ) as data:
            member.size = len(data)
            archive.addfile(member, data)
            return hashlib.sha256(data).hexdigest()
    if isinstance(source, Path):
        source = source.read_bytes()
    if not source:
        raise ValueError(f'empty input for {name}')
    if os.fsencode(ROOT) in source:
        raise ValueError(f'checkout path in {name}')
    member.size = len(source)
    archive.addfile(member, io.BytesIO(source))
    return hashlib.sha256(source).hexdigest()


def package(profile: str, out: Path):
    full = profile == 'full'
    native, files = inputs(full)
    linkage = {name: native_info(path) for name, path in native.items()}
    if full != any(lib.startswith('libX11.') for lib in linkage['bin/bmz-host']['needed']):
        raise ValueError(f'bmz-host: wrong editor linkage for {profile}')
    bundled = {p.name for p in native.values() if '.so' in p.name}
    external = sorted({lib for obj in linkage.values() for lib in obj['needed']} - bundled)
    if not full:
        desktop = [s for s in external if s.startswith(('libX11.', 'libxcb', 'libwayland-', 'libxkbcommon',
                                                        'libwgpu', 'libasound.', 'libpipewire-', 'libpulse'))]
        if desktop:
            raise ValueError(f'headless product requires desktop libraries: {desktop}')
    manifest = {
        'product': 'BMZ', 'version': '0.1.0', 'platform': 'linux-x86_64', 'profile': profile,
        'distribution': 'Local/internal use; no public redistribution grant.',
        'toolchain': toolchain(full), 'native': linkage, 'system_libraries': external,
        'optional': ['Python 3.10+ for tools; offline SoulX-Singer environment for external singing'] +
                    (['libpulse-simple.so.0 for PulseAudio', 'GPU driver with Vulkan or GLES support'] if full else []),
        'sha256': {},
    }
    out.mkdir(parents=True, exist_ok=True)
    target = out / f'bmz-linux-x86_64-{profile}.tar.gz'
    # Publish only a complete archive; omit host timestamps, prefixes, uid and owner names.
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        staged = Path(tmp) / target.name
        with staged.open('wb') as stream, \
                gzip.GzipFile(filename='', fileobj=stream, mode='wb', mtime=0, compresslevel=5) as gz, \
                tarfile.open(fileobj=gz, mode='w|') as archive:
            for name, source in sorted(files.items()):
                execute = name.startswith('bin/') or name.endswith(('.py', '.sh'))
                manifest['sha256'][name] = add(archive, name, source, execute)
            add(archive, f'{SHARE}/manifest.json', (json.dumps(manifest, indent=2, sort_keys=True) + '\n').encode(), False)
        staged.replace(target)
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('profile', choices=('headless', 'full'))
    parser.add_argument('--out', type=Path, default=BUILD / 'dist', help='destination directory')
    args = parser.parse_args()
    try:
        print(package(args.profile, args.out).name)
    except (ValueError, OSError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f'{parser.prog}: {exc}\n')


if __name__ == '__main__':
    main()
