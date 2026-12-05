#!/usr/bin/env python3
"""Package the `muz-clap` cdylib as a `Muz2.clap` plugin a CLAP host loads.

Builds `cargo build -p muz-clap` (release by default) and lays the library out
as CLAP hosts expect on each platform:

* Linux:   ``Muz2.clap`` - the shared object itself, renamed.
* Windows: ``Muz2.clap`` - the DLL itself, renamed.
* macOS:   ``Muz2.clap/`` - a bundle holding ``Contents/Info.plist``,
  ``Contents/PkgInfo`` and the dylib as ``Contents/MacOS/Muz2``.

Hosts scan ``~/.clap`` (Linux), ``~/Library/Audio/Plug-Ins/CLAP`` (macOS) and
``%LOCALAPPDATA%\\Programs\\Common\\CLAP`` (Windows); copy the result there.

    scripts/package_muz2_clap.py                    # build and package
    scripts/package_muz2_clap.py --profile dev      # debug build
    scripts/package_muz2_clap.py --no-build --cdylib target/release/libmuz_clap.so

The packaged path is printed on stdout. Everything runs locally; there is no
hosted CI.
"""

from __future__ import annotations

import argparse
import json
import plistlib
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
BUNDLE = "Muz2.clap"
EXECUTABLE = "Muz2"
BUNDLE_ID = "com.plausiblyreliable.muz2"

# (file name prefix, suffix) of a cdylib built for each platform.
CDYLIB = {
    "linux": ("lib", ".so"),
    "macos": ("lib", ".dylib"),
    "windows": ("", ".dll"),
}


class PackageError(Exception):
    """A build or packaging step failed; the message says which."""


def host_platform() -> str:
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "darwin":
        return "macos"
    if sys.platform in ("win32", "cygwin"):
        return "windows"
    raise PackageError(f"unsupported platform {sys.platform!r}")


def workspace_version() -> str:
    with open(REPO / "Cargo.toml", "rb") as f:
        manifest = tomllib.load(f)
    try:
        return manifest["workspace"]["package"]["version"]
    except KeyError as missing:
        raise PackageError(f"Cargo.toml has no workspace.package.version ({missing})") from None


def target_dir() -> Path:
    """Cargo's target directory as Cargo resolves it: CARGO_TARGET_DIR
    (relative to the workspace), `build.target-dir` in a config file, or
    `target/`."""
    command = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    result = subprocess.run(command, cwd=REPO, capture_output=True, text=True)
    if result.returncode != 0:
        detail = result.stderr.strip()
        raise PackageError(f"{' '.join(command)} exited with {result.returncode}: {detail}")
    return Path(json.loads(result.stdout)["target_directory"])


def build(profile: str) -> None:
    command = ["cargo", "build", "-p", "muz-clap", "--lib", "--profile", profile]
    result = subprocess.run(command, cwd=REPO)
    if result.returncode != 0:
        raise PackageError(f"{' '.join(command)} exited with {result.returncode}")


def built_cdylib(profile: str, platform: str) -> Path:
    # Cargo writes the `dev` profile to `debug/`.
    directory = target_dir() / ("debug" if profile == "dev" else profile)
    prefix, suffix = CDYLIB[platform]
    return directory / f"{prefix}muz_clap{suffix}"


def info_plist(version: str) -> bytes:
    return plistlib.dumps(
        {
            "CFBundleDevelopmentRegion": "English",
            "CFBundleExecutable": EXECUTABLE,
            "CFBundleIdentifier": BUNDLE_ID,
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": EXECUTABLE,
            "CFBundlePackageType": "BNDL",
            "CFBundleShortVersionString": version,
            "CFBundleSignature": "????",
            "CFBundleVersion": version,
        }
    )


def package(cdylib: Path, out: Path, platform: str, version: str) -> Path:
    """Lays `cdylib` out under `out` for `platform`; returns the `.clap` path."""
    if not cdylib.is_file():
        raise PackageError(f"no cdylib at {cdylib}")
    out.mkdir(parents=True, exist_ok=True)
    plugin = out / BUNDLE
    if plugin.is_dir():
        shutil.rmtree(plugin)
    elif plugin.exists():
        plugin.unlink()
    if platform in ("linux", "windows"):
        shutil.copy2(cdylib, plugin)
        return plugin
    contents = plugin / "Contents"
    (contents / "MacOS").mkdir(parents=True)
    shutil.copy2(cdylib, contents / "MacOS" / EXECUTABLE)
    (contents / "Info.plist").write_bytes(info_plist(version))
    (contents / "PkgInfo").write_bytes(b"BNDL????")
    return plugin


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--profile", default="release", help="cargo profile (default: release)")
    parser.add_argument("--no-build", action="store_true", help="package an existing cdylib")
    parser.add_argument("--cdylib", type=Path, help="cdylib to package (default: the profile's build)")
    parser.add_argument("--out", type=Path, help="output directory (default: <target>/<profile>/bundle)")
    parser.add_argument(
        "--platform",
        choices=sorted(CDYLIB),
        help="layout to produce (default: this machine's)",
    )
    args = parser.parse_args(argv)
    try:
        platform = args.platform or host_platform()
        if not args.no_build:
            if platform != host_platform():
                raise PackageError("building for another platform needs --no-build --cdylib")
            build(args.profile)
        cdylib = args.cdylib or built_cdylib(args.profile, platform)
        out = args.out or built_cdylib(args.profile, platform).parent / "bundle"
        plugin = package(cdylib, out, platform, workspace_version())
    except (PackageError, OSError) as error:
        print(f"package_muz2_clap: {error}", file=sys.stderr)
        return 1
    print(plugin)
    return 0


if __name__ == "__main__":
    sys.exit(main())
