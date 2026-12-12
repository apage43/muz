"""Select and run headless checks. Run via scripts/check.sh from any directory."""

import argparse
import json
import os
import shlex
import subprocess
import sys
from pathlib import Path

# These targets are the slow acoustic batteries. The examples target also
# contains static checks, which run in the quick suite for shipped inputs.
ACOUSTIC = {
    "muz-cli": {"X_cli_examples"},
    "muz-gates": {"M0_string_truth_baseline", "M2_string_instrument_gates"},
    "muz-kernels": {"M1_M2_string_instrument"},
}


def git(*args):
    return os.fsdecode(subprocess.check_output(["git", *args]))


def comparison_base(requested):
    head = git("rev-parse", "HEAD").strip()
    if requested:
        return requested, git("merge-base", requested, head).strip()
    branch = git("branch", "--show-current").strip()
    if branch == "main":
        ref = git("for-each-ref", "--format=%(upstream)", "refs/heads/main").strip()
        candidates = [ref, "origin/main"]
    else:
        candidates = ["main", "origin/main"]
    for ref in candidates:
        if (
            not ref
            or subprocess.run(
                ["git", "rev-parse", "-q", "--verify", ref], stdout=subprocess.DEVNULL, check=False
            ).returncode
        ):
            continue
        base = git("merge-base", ref, head).strip()
        if base != head:
            return ref, base
        # A synchronized checkout still checks its last commit.
        parents = git("show", "-s", "--format=%P", head).split()
        if parents:
            return "HEAD^", parents[0]
        break
    # First commit or no usable reference. Cover all tracked files.
    return "empty tree", git("hash-object", "-t", "tree", "/dev/null").strip()


def changed_paths(base):
    # Keep both ends of moves and the staged side of a reverted local edit.
    output = (
        git("diff", "--name-only", "--no-renames", "-z", base, "--")
        + git("diff", "--cached", "--name-only", "--no-renames", "-z", base, "--")
        + git("ls-files", "--others", "--exclude-standard", "-z")
    )
    return set(output.split("\0")) - {""}


def affected(packages, paths):
    """Return direct owners and their transitive consumers, including dev/build edges."""
    roots = {
        Path(pkg["manifest_path"]).parent.relative_to(Path.cwd()).as_posix(): name
        for name, pkg in packages.items()
    }
    selected = set()
    for path in paths:
        parent = path.split("/", 1)[0]
        root = "/".join(path.split("/")[:2])
        if path in {"Cargo.toml", "Cargo.lock"} or path.startswith(("rust-toolchain", ".cargo/")):
            return set(packages)
        if parent == "crates":
            if root not in roots:  # Removed or moved member.
                return set(packages)
            selected.add(roots[root])
        elif parent in {"std", "packs"}:
            # muz-score/build.rs embeds these modules. CLI help embeds both READMEs.
            selected.update(("muz-score", "muz-cli"))
        elif parent == "examples":
            selected.add("muz-cli")
            if path == "examples/centrifuge_band.mz":
                selected.add("muzdesk")
        elif path.endswith("mz_vocal_worker.py"):
            selected.add("muz-plugins")
        elif parent in {"docs", "skills"} or path.endswith(".md"):
            selected.add("muz-cli")
        elif parent != "scripts":
            return set(packages)
    while True:
        more = {
            name
            for name, pkg in packages.items()
            if name not in selected and any(dep["name"] in selected for dep in pkg["dependencies"])
        }
        if not more:
            return selected
        selected.update(more)


def package_flags(names):
    return [arg for name in sorted(names) for arg in ("-p", name)]


def test_flags(names):
    return [arg for name in sorted(names) for arg in ("--test", name)]


def quick_tests(packages, paths):
    owners = affected(packages, paths)
    if not owners:
        return
    flags = package_flags(owners)
    yield [
        "cargo",
        "clippy",
        "--locked",
        *flags,
        "--all-targets",
        "--no-deps",
        "--",
        "-D",
        "warnings",
    ]
    tests = set()
    kinds = set()
    for name in owners:
        for target in packages[name]["targets"]:
            kinds.update(target["kind"])
            if "test" not in target["kind"]:
                continue
            source = Path(target["src_path"]).relative_to(Path.cwd()).as_posix()
            if target["name"] not in ACOUSTIC.get(name, ()) or source in paths:
                tests.add(target["name"])
    unit = []
    if kinds.intersection({"lib", "rlib", "cdylib", "proc-macro"}):
        unit.append("--lib")
    if "bin" in kinds:
        unit.append("--bins")
    yield ["cargo", "test", "--locked", "--no-fail-fast", *flags, *unit, *test_flags(tests)]
    if "muz-cli" in owners and "X_cli_examples" not in tests:
        # Scope the filter to this harness. Custom harnesses parse filters differently.
        yield [
            "cargo",
            "test",
            "--locked",
            "-p",
            "muz-cli",
            "--test",
            "X_cli_examples",
            "--",
            "--skip",
            "X_cli_acoustic_",
        ]


def checks(mode, metadata, paths):
    packages = {p["name"]: p for p in metadata["packages"]}
    if mode == "acoustic":
        yield [
            "cargo",
            "test",
            "--locked",
            "--no-fail-fast",
            *package_flags(ACOUSTIC),
            *test_flags(set.union(*ACOUSTIC.values())),
        ]
        return

    yield ["cargo", "fmt", "--all", "--", "--check"]
    yield ["python3", "-B", "scripts/test_check.py"]
    yield ["python3", "-B", "scripts/test_measure.py"]
    if mode == "release" or any(
        p.startswith("crates/muz-render/examples/session_cost/") or p == "scripts/measure.py"
        for p in paths
    ):
        fixture = ["--locked", "-p", "muz-render", "--features", "testing", "--example", "session_cost"]
        yield ["cargo", "clippy", *fixture, "--no-deps", "--", "-D", "warnings"]
        yield ["cargo", "test", *fixture]
    yield ["python3", "-B", "scripts/test_mz_vocal_worker.py"]
    if mode == "quick":
        yield from quick_tests(packages, paths)
    else:
        yield [
            "cargo",
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]
        yield ["cargo", "build", "--locked", "--workspace", "--all-targets"]
        # Exercise the CLI without unifying its features with Desk in the workspace build.
        yield [
            "cargo", "test", "--locked", "-p", "muz-cli", "--no-default-features",
            "--bin", "mz", "--test", "X_cli_std_embedded", "--test", "X_cli_build",
        ]
        # Includes the X_cli_examples JSON judge for every shipped source.
        yield ["cargo", "test", "--locked", "--workspace", "--no-fail-fast"]

    if mode == "release" or any(p.startswith(("std/", "packs/", "examples/")) for p in paths):
        # Never judge formatting with a stale binary.
        yield [
            "cargo",
            "run",
            "--locked",
            "-p",
            "muz-cli",
            "--bin",
            "mz",
            "--",
            "fmt",
            "--check",
            "std",
            "packs",
            "examples",
        ]


def main():
    parser = argparse.ArgumentParser(
        prog="scripts/check.sh", description="Run the full release gate by default."
    )
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument(
        "--quick",
        action="store_const",
        dest="mode",
        const="quick",
        help="check changed files and downstream consumers since CHECK_BASE",
    )
    modes.add_argument(
        "--acoustic",
        action="store_const",
        dest="mode",
        const="acoustic",
        help="run the string batteries and shipped examples",
    )
    parser.set_defaults(mode="release")
    parser.add_argument(
        "--list", action="store_true", help="print the selection without running checks"
    )
    args = parser.parse_args()
    paths = set()
    if args.mode == "quick":
        label, base = comparison_base(os.getenv("CHECK_BASE"))
        paths = changed_paths(base)
        print(f"Comparing against {label} ({base}), {len(paths)} changed paths")
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version", "1", "--no-deps"]
        )
    )
    commands = list(checks(args.mode, metadata, paths))
    print(f"Selected {args.mode} checks:")
    for command in commands:
        print(" ", shlex.join(command))
    if args.list:
        return 0
    failed = []
    for command in commands:
        print(f"\n==> {shlex.join(command)}", flush=True)
        if subprocess.run(command, check=False).returncode:
            failed.append(shlex.join(command))
    if failed:
        print(f"Failed {args.mode} checks:", *failed, sep="\n  ", file=sys.stderr)
        return 1
    print(f"{args.mode} checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
