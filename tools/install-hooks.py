#!/usr/bin/env python3
"""Opt in to BMZ's local quick pre-push check; --remove undoes installation."""

import argparse
import os
from pathlib import Path
import stat
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
HOOK = b'''#!/bin/sh
# Installed by BMZ tools/install-hooks.py. Skip once with git push --no-verify.
set -eu
top=$(git rev-parse --show-toplevel)
exec python3 -B "$top/tools/check.py" --quick </dev/null
'''


def hook_dir():
    # Never install into a shared/global or user-managed hooksPath. A linked
    # worktree uses its repository's common Git directory, just like Git.
    env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
    def git(*args):
        return subprocess.run(['git', *args], cwd=ROOT, env=env, capture_output=True)
    if git('config', '--get', 'core.hooksPath').returncode != 1:
        raise ValueError('Cannot use a custom or unreadable core.hooksPath')
    top = git('rev-parse', '--show-toplevel')
    if top.returncode or Path(os.fsdecode(top.stdout.rstrip(b'\n'))).resolve() != ROOT:
        raise ValueError('Run from a BMZ working tree')
    result = git('rev-parse', '--path-format=absolute', '--git-common-dir')
    if result.returncode:
        raise ValueError('Cannot locate Git common directory')
    return Path(os.fsdecode(result.stdout.rstrip(b'\n'))) / 'hooks'


def update(directory, remove):
    if directory.is_symlink():
        raise ValueError('Refusing a symlinked hooks directory')
    hook = directory / 'pre-push'
    try:
        info = hook.lstat()
    except FileNotFoundError:
        if remove:
            return 'No BMZ pre-push hook installed'
    else:
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or hook.read_bytes() != HOOK:
            raise ValueError('Refusing to replace or remove a foreign or modified pre-push hook')
        if remove:
            hook.unlink()
            return 'Removed BMZ pre-push hook'
        if not os.access(hook, os.X_OK):
            raise ValueError('BMZ hook is not executable; remove it before reinstalling')
        return 'BMZ pre-push hook already installed'
    directory.mkdir(exist_ok=True)
    # Publish a complete executable, without a replace-if-exists race.
    with tempfile.NamedTemporaryFile(dir=directory) as staged:
        staged.write(HOOK)
        staged.flush()
        os.fchmod(staged.fileno(), 0o755)
        os.link(staged.name, hook)
    return 'Installed BMZ pre-push hook'


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--remove', action='store_true', help='remove only the unmodified BMZ hook')
    args = parser.parse_args()
    try:
        print(update(hook_dir(), args.remove))
    except (OSError, ValueError) as error:
        parser.exit(1, f'{error}\n')
