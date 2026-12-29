#!/usr/bin/env python3
"""Select local gates. Default: full local release, not attended DAW/device qualification."""

import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BC = ['.tools/blood/blood', '--db', 'build/db', '--frozen']
MEASURE = [*BC, 'build', 'measure.main', '--release', '-o', 'build/bmz-measure']
HELPERS = ['python3', '-B', 'tools/test-check.py']
RELEASE = ['check', 'test-examples', 'test-physical', 'test-dsp', 'test-cutover', 'test-windows']
FORMAT = ['build/bmz', 'fmt', '--check', 'std', 'packs', 'examples']
ORACLES = ('projects', 'events', 'schedule', 'corpus-audio')
PACKAGING = ('tools/dist.py', 'tools/release/', 'tools/juce_state.py',
             'tools/pianoteq_state.py', 'tools/package_bmz_clap.py', 'tools/recover_dawproject.py')


def environment(root):
    # In particular, a pre-push environment can redirect Git, Make and the
    # daemon. Do not reuse user audio profiles, plugin paths or credentials.
    env = {'PATH': os.environ.get('PATH', os.defpath), 'LC_ALL': 'C.UTF-8',
           'PYTHONDONTWRITEBYTECODE': '1'}
    for key in ('HOME', 'XDG_RUNTIME_DIR', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME',
                'XDG_DATA_HOME', 'XDG_STATE_HOME', 'TMPDIR'):
        directory = root / key
        directory.mkdir(mode=0o700)
        env[key] = str(directory)
    return env


def git(*args, optional=False, root=ROOT):
    env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
    r = subprocess.run(['git', *args], cwd=root, env=env, stdout=subprocess.PIPE,
                       stderr=subprocess.DEVNULL if optional else None)
    if optional and r.returncode:
        return ''
    r.check_returncode()
    return os.fsdecode(r.stdout)


def comparison_base(requested, root=ROOT):
    def commit(ref):
        return git('rev-parse', '--verify', '--quiet', '--end-of-options', ref + '^{commit}',
                   optional=True, root=root).strip()
    head = commit('HEAD')
    if requested:
        target = commit(requested)
        if not target or not head:
            raise ValueError('Cannot resolve requested comparison ref and HEAD')
        return git('merge-base', target, head, root=root).strip()
    if head:
        branch = git('branch', '--show-current', root=root).strip()
        refs = ('@{upstream}', 'origin/main') if branch == 'main' else ('main', 'origin/main')
        for ref in refs:
            target = commit(ref)
            if not target:
                continue
            base = git('merge-base', target, head, optional=True, root=root).strip()
            if base:
                return base if base != head else commit('HEAD^') or None
    return None  # First commit or no usable comparison: cover the whole tree.


def changed_paths(base, root=ROOT):
    def names(*args):
        return set(git(*args, root=root).split('\0')) - {''}
    paths = names('ls-files', '--others', '--exclude-standard', '-z')
    if not base:
        return paths | names('ls-files', '--cached', '-z') | names('diff', '--cached', '--name-only', '--no-renames', '-z')
    # Include both ends of moves, even if a staged edit was then undone only
    # in the working tree. NUL delimiters preserve whitespace in paths.
    for flags in ([], ['--cached']):
        paths.update(names('diff', *flags, '--name-only', '--no-renames', '-z', base, '--'))
    return paths


def dependencies():
    graph = {}
    for file in sorted((ROOT / 'pkg').glob('*/package.blood')):
        text = re.sub(r'//[^\n]*', '', file.read_text())
        name = file.parent.name
        if not re.search(r'Package\s*\{\s*name:\s*"' + re.escape(name) + '"', text):
            raise ValueError(f'Unrecognized package declaration: pkg/{name}')
        deps = re.findall(r'\bDep\s*\{\s*name:\s*"([^"]+)"', text)
        if len(deps) != len(re.findall(r'\bDep\s*\{', text)):
            raise ValueError(f'Unrecognized dependency: pkg/{name}')
        graph[name] = set(deps)
    if not graph:
        raise ValueError('No workspace packages found')
    return graph


def affected(graph, paths):
    owners = set()
    for path in paths:
        parts = path.split('/')
        if parts[0] == 'pkg':
            if len(parts) < 3 or parts[1] not in graph:
                return set(graph)
            owners.add(parts[1])
        elif parts[0] in ('std', 'packs') or path == 'tools/embed_book.py':
            owners.add('book')
        elif parts[0] == 'examples':
            owners.update(('bmz', 'desk'))
        elif path.startswith(PACKAGING):
            continue  # Consumed by the distribution gate, not by the compiler.
        elif parts[0] in ('docs', 'skills') or path.endswith('.md'):
            owners.add('bmz')
        elif path.startswith(('tools/measure', 'tools/test-measure')):
            owners.add('measure')
        elif path.startswith(('tools/check-', 'tools/test-check', 'tools/install-hooks', 'tools/check.py')):
            continue  # Independent executable checks selected below.
        else:
            return set(graph)  # Workspace, toolchain, packaging and unknown inputs.
    while True:
        more = {name for name, deps in graph.items() if deps & owners} - owners
        if not more:
            return owners & graph.keys()
        owners.update(more)


def quick(owners, paths):
    goals = set()
    scripts = []
    shipped = any(p.startswith(('examples/', 'std/', 'packs/')) for p in paths)
    if 'bmz' in owners or shipped:
        goals.add('test-writing')
    if 'session' in owners:
        goals.update(('test-decision', 'test-interchange'))
    if 'desk' in owners or 'sink' in owners:
        goals.add('studio')
    if 'dsp' in owners:
        goals.add('test-dsp')
    if 'clap' in owners:
        goals.add('test-clap')
    if 'measure' in owners:
        goals.add('worker')
    if any(p.startswith(('docs/', 'skills/')) or p.endswith('.md') for p in paths):
        goals.add('test-docs')
    if any(p.startswith(PACKAGING) for p in paths):
        goals.add('test-dist')
    mapping = {'writing': 'test-writing', 'decision': 'test-decision', 'interchange': 'test-interchange',
               'windows': 'test-windows', 'examples': 'test-examples', 'physical': 'test-physical',
               'docs': 'test-docs', 'clap-chain': 'test-clap', 'cutover': 'test-cutover', 'dist': 'test-dist'}
    for path in sorted(paths):
        match = re.fullmatch(r'tools/check-([a-z-]+)\.py', path)
        if not match:
            continue
        kind = match[1]
        if kind in mapping:
            goals.add(mapping[kind])
        elif kind in ORACLES:
            scripts.append(['python3', path, '--self-check'])
        elif kind == 'audio-compat':
            # Exercise probe discovery without claiming a reference render.
            scripts.append(['python3', path, '--list'])
            goals.add('test-record')
        elif kind == 'midi-events':
            goals.add('headless')
            scripts.append(['make', '-C', 'pkg/host', 'fixtures'])
            scripts.append(['python3', path, 'build/bmz'])
        elif kind == 'events-selfcheck':
            scripts.append(['python3', 'tools/check-events.py', '--self-check'])
        elif kind in ('jit', 'kernels', 'record', 'acoustic', 'routing-compat'):
            goals.add('headless')
            scripts.append(['python3', path, 'build/bmz'])
        else:
            goals.add('test-studio')
    if 'test-studio' not in goals and any(p.startswith('pkg/session/migrate') for p in paths):
        goals.add('headless')
        scripts.append(['python3', 'tools/check-migration.py', 'build/bmz'])
    if owners:
        goals.add('load')
    if goals:
        yield ['make', *sorted(goals)]
    # Only packages with tests are Blood test roots. Other owners still get
    # built via their consumers (CLAP and the timing probe have custom hosts).
    roots = ['pkg/' + n for n in sorted(owners) if n not in ('clap', 'dsp', 'measure', 'sink', 'ui', 'roll')]
    if roots:
        yield ['env', 'BLOOD_CC=tools/cc', *BC, 'test', *roots] if 'desk' in owners else [*BC, 'test', *roots]
    if 'measure' in owners:
        yield ['make', '-C', 'pkg/host', 'fixtures']
        yield MEASURE
        if any(p.startswith(('pkg/measure/', 'tools/measure')) for p in paths):
            yield ['python3', '-B', 'tools/measure.py', '--smoke']
    yield from scripts
    if shipped:
        yield FORMAT


def commands(mode, owners, paths):
    if mode == 'acoustic':
        yield ['make', 'test-sound', 'test-record', 'test-physical', 'test-examples']
        return
    yield HELPERS
    if mode == 'quick':
        yield from quick(owners, paths)
    else:
        yield ['make', *RELEASE]
        for name in ORACLES:
            yield ['python3', f'tools/check-{name}.py', '--self-check']
        for name in ('routing-compat', 'midi-events'):
            yield ['python3', f'tools/check-{name}.py', 'build/bmz']
        yield FORMAT
        yield MEASURE
        yield ['python3', '-B', 'tools/measure.py', '--smoke']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    for mode, desc in [('quick', 'changed packages and transitive consumers'),
                       ('acoustic', 'native audio, solo strings, physical lint and all shipped targets'),
                       ('release', 'all local gates, including the paced null sink and virtual display')]:
        modes.add_argument('--' + mode, dest='mode', action='store_const', const=mode, help=desc)
    parser.set_defaults(mode='release')
    parser.add_argument('--base', help='--quick merge-base reference (default CHECK_BASE or upstream/main)')
    parser.add_argument('--list', '--dry-run', action='store_true', help='show the plan without building or testing')
    args = parser.parse_args()
    if args.base is not None and (args.mode != 'quick' or not args.base):
        parser.error('--base needs --quick and a nonempty ref')
    paths, owners = set(), set()
    if args.mode == 'quick':
        try:
            base = comparison_base(args.base or os.getenv('CHECK_BASE'))
            paths = changed_paths(base)
            owners = affected(dependencies(), paths)
        except (ValueError, subprocess.CalledProcessError) as error:
            parser.error(str(error))
        print(f'Base: {base or "whole tree"}, {len(paths)} changed paths')
        print('Affected packages:', ' '.join(sorted(owners)) or '(none)')
    plan = list(commands(args.mode, owners, paths))
    print(f'Selected {args.mode} checks:')
    for command in plan:
        print(' ', shlex.join(command))
    print('Separate attended qualification: real DAW import/reopen and physical device playback (not tested).', flush=True)
    if args.list:
        return 0
    with tempfile.TemporaryDirectory(prefix='bmz-check-', dir='/tmp') as scratch:
        env = environment(Path(scratch))
        for command in plan:
            print('==>', shlex.join(command), flush=True)
            if subprocess.run(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL).returncode:
                return 1  # Never continue into a stale executable after a failed build.
    print(f'{args.mode} checks passed')
    return 0


if __name__ == '__main__':
    sys.exit(main())
