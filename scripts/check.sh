#!/usr/bin/env bash
# Keep hook variables away from Cargo, and checks away from the live daemon.
set -euo pipefail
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
for dir in runtime cache config data; do
    mkdir -m 700 "$scratch/$dir"
done
export XDG_RUNTIME_DIR="$scratch/runtime"
export XDG_CACHE_HOME="$scratch/cache"
export XDG_CONFIG_HOME="$scratch/config"
export XDG_DATA_HOME="$scratch/data"

nice -n "$nice_level" python3 -B scripts/check.py "$@"
