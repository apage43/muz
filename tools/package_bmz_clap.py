#!/usr/bin/env python3
"""Lay out a supplied BMZ CLAP library. Does not build, sign, install or run it.

The output is a flat BMZ.clap on Linux or Windows, or a BMZ.clap bundle on
macOS. Supply the library built for that target, not a plugin directory.
"""

import argparse
from pathlib import Path
import plistlib
import re
import shutil
import tempfile


def package(cdylib: Path, out: Path, platform: str, version: str) -> Path:
    if not cdylib.is_file() or not cdylib.stat().st_size:
        raise ValueError('supply a nonempty shared library with --cdylib')
    if not re.fullmatch(r'[0-9]+(?:\.[0-9]+){0,2}', version):
        raise ValueError('expected one to three numeric version components')
    out.mkdir(parents=True, exist_ok=True)
    target = out / 'BMZ.clap'
    if target.exists() or target.is_symlink():
        raise ValueError('BMZ.clap already exists; choose a new output directory')
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        staged = Path(tmp) / target.name
        if platform == 'macos':
            contents = staged / 'Contents'
            binary = contents / 'MacOS/BMZ'
            binary.parent.mkdir(parents=True)
            (contents / 'PkgInfo').write_bytes(b'BNDL????')
            (contents / 'Info.plist').write_bytes(plistlib.dumps({
                'CFBundleDevelopmentRegion': 'English',
                'CFBundleExecutable': 'BMZ',
                'CFBundleIdentifier': 'com.plausiblyreliable.bmz',
                'CFBundleInfoDictionaryVersion': '6.0',
                'CFBundleName': 'BMZ',
                'CFBundlePackageType': 'BNDL',
                'CFBundleShortVersionString': version,
                'CFBundleSignature': '????',
                'CFBundleVersion': version,
            }))
        elif platform in ('linux', 'windows'):
            binary = staged
        else:
            raise ValueError('expected linux, windows or macos')
        shutil.copyfile(cdylib, binary)
        binary.chmod(0o755)
        staged.rename(target)
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--cdylib', type=Path, required=True, help='target .so, .dll, .dylib or flat .clap')
    parser.add_argument('--out', type=Path, required=True, help='directory to receive BMZ.clap')
    parser.add_argument('--platform', choices=('linux', 'windows', 'macos'), required=True)
    parser.add_argument('--version', default='0.1.0', help='plugin version for Info.plist')
    args = parser.parse_args()
    try:
        print(package(args.cdylib, args.out, args.platform, args.version))
    except (OSError, ValueError) as exc:
        parser.exit(1, f'{parser.prog}: {exc}\n')


if __name__ == '__main__':
    main()
