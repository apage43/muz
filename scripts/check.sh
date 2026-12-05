#!/usr/bin/env bash
# Local check gate for the muz2 workspace. There is no hosted CI: run this
# before pushing.
#
#   scripts/check.sh           full gate (fmt, clippy, build, tests, python
#                              worker tests, mz check / mz fmt --check over
#                              std/, packs/ and examples/)
#   scripts/check.sh --quick   fmt, clippy, and the tests of the crates that
#                              differ from `main` (committed, staged, unstaged
#                              or untracked)
#
# Environment knobs (all optional):
#   CARGO_BUILD_JOBS         default: one job per ~3 GB of MemAvailable, 1..16
#   CARGO_PROFILE_DEV_DEBUG  default: 0
#   CHECK_NICE               niceness for every step, default: 10
#   CHECK_BASE               ref that --quick diffs against, default: main
#   MZ_DOCS_TESTS            1 (default) checks the ```mz blocks of the docs;
#                            0 skips them
#
# Every step runs headless with a private XDG_RUNTIME_DIR and XDG_CACHE_HOME,
# so the check never touches the user's daemon sockets, shared memory or
# render caches.

set -Eeuo pipefail

usage() {
    sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'
}

quick=0
for arg in "$@"; do
    case "$arg" in
        --quick) quick=1 ;;
        -h | --help) usage; exit 0 ;;
        *) echo "check.sh: unknown argument '$arg'" >&2; usage >&2; exit 2 ;;
    esac
done

# Git hooks run with GIT_DIR (and friends) set; cargo must never see them.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX GIT_COMMON_DIR

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
    avail_kb="$(awk '/^MemAvailable:/ { print $2 }' /proc/meminfo 2>/dev/null || true)"
    jobs=$(( ${avail_kb:-0} / (3 * 1024 * 1024) ))
    if (( jobs < 1 )); then jobs=1; fi
    if (( jobs > 16 )); then jobs=16; fi
    CARGO_BUILD_JOBS="$jobs"
fi
export CARGO_BUILD_JOBS
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-auto}"
nice_level="${CHECK_NICE:-10}"

scratch="$(mktemp -d "${TMPDIR:-/tmp}/mz-check.XXXXXX")"
trap 'rm -rf "$scratch"' EXIT
mkdir -p -m 700 "$scratch/runtime" "$scratch/cache"
export XDG_RUNTIME_DIR="$scratch/runtime"
export XDG_CACHE_HOME="$scratch/cache"

current_step=""
on_error() {
    echo >&2
    echo "check.sh: FAILED at step: $current_step" >&2
}
trap on_error ERR

step() {
    current_step="$1"
    echo
    echo "==> [$current_step]"
}

run() {
    nice -n "$nice_level" "$@"
}

echo "check.sh: root=$root jobs=$CARGO_BUILD_JOBS nice=$nice_level mode=$([[ $quick == 1 ]] && echo quick || echo full)"

step "cargo fmt"
run cargo fmt --all -- --check

step "cargo clippy"
run cargo clippy --workspace --all-targets -- -D warnings

if [[ $quick == 1 ]]; then
    step "changed crates"
    base_ref="${CHECK_BASE:-main}"
    base="$(git merge-base "$base_ref" HEAD)"
    changed_files="$(
        {
            git diff --name-only "$base"
            git ls-files --others --exclude-standard
        } | sort -u
    )"
    whole_workspace=0
    declare -A packages=()
    while IFS= read -r file; do
        [[ -z "$file" ]] && continue
        case "$file" in
            Cargo.toml | Cargo.lock | rust-toolchain* | .cargo/*) whole_workspace=1 ;;
            crates/*/*)
                dir="${file#crates/}"
                dir="crates/${dir%%/*}"
                if [[ -f "$dir/Cargo.toml" ]]; then
                    name="$(sed -n 's/^name *= *"\(.*\)"/\1/p' "$dir/Cargo.toml" | head -n 1)"
                    [[ -n "$name" ]] && packages["$name"]=1
                fi
                ;;
        esac
    done <<< "$changed_files"

    if [[ $whole_workspace == 1 ]]; then
        echo "workspace manifest or lockfile changed since $base_ref: testing every crate"
        step "cargo test (workspace)"
        run cargo test --workspace
    elif (( ${#packages[@]} == 0 )); then
        echo "no crate differs from $base_ref: no tests to run"
    else
        args=()
        for name in $(printf '%s\n' "${!packages[@]}" | sort); do
            args+=(-p "$name")
        done
        echo "crates changed since $base_ref: ${args[*]}"
        step "cargo test (changed crates)"
        run cargo test "${args[@]}"
    fi
    echo
    echo "check.sh: quick checks passed"
    exit 0
fi

step "cargo build"
run cargo build --workspace --all-targets

step "cargo test"
# The docs harness (```mz blocks of README.md and docs/) is on by default;
# MZ_DOCS_TESTS=0 skips it while the docs are being rewritten.
run env MZ_DOCS_TESTS="${MZ_DOCS_TESTS:-1}" cargo test --workspace --no-fail-fast

step "python vocal worker tests"
run python3 scripts/test_mz_vocal_worker.py

target_dir="$(
    cargo metadata --format-version 1 --no-deps |
        python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])'
)"
mz="$target_dir/debug/mz"
[[ -x "$mz" ]] || { echo "check.sh: $mz was not built" >&2; false; }

step "mz check"
# Every std and pack module, every example file and directory, and each part
# file of a multi-file example on its own. A target passes when `mz check`
# exits 0 and prints no warning or error diagnostic.
targets=(std/*.mz packs/*.mz examples/*.mz)
for dir in examples/*/; do
    targets+=("$dir"*.mz "${dir%/}")
done
for target in "${targets[@]}"; do
    current_step="mz check $target"
    if ! run "$mz" check --no-daemon "$target" >"$scratch/check.out" 2>"$scratch/check.err"; then
        cat "$scratch/check.out" "$scratch/check.err"
        false
    fi
    if grep -qE '^(warning|error|Error)' "$scratch/check.err"; then
        cat "$scratch/check.err"
        echo "check.sh: mz check $target printed diagnostics" >&2
        false
    fi
    echo "ok  $target"
done
current_step="mz check"
echo "checked ${#targets[@]} targets"

step "mz fmt --check"
run "$mz" fmt --check std packs examples

current_step=""
echo
echo "check.sh: all checks passed"
