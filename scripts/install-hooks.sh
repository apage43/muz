#!/usr/bin/env bash
# Installs an optional pre-push git hook that runs `scripts/check.sh --quick`.
#
#   scripts/install-hooks.sh           install (refuses to replace another hook)
#   scripts/install-hooks.sh --force   replace an existing pre-push hook
#   scripts/install-hooks.sh --remove  remove the hook this script installed
#
# Skip the hook for one push with `git push --no-verify`.

set -euo pipefail

mode=install
for arg in "$@"; do
    case "$arg" in
        --force) mode=force ;;
        --remove) mode=remove ;;
        -h | --help) sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "install-hooks.sh: unknown argument '$arg'" >&2; exit 2 ;;
    esac
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
hooks_dir="$(git rev-parse --path-format=absolute --git-path hooks)"
hook="$hooks_dir/pre-push"
marker="# installed by scripts/install-hooks.sh"

if [[ $mode == remove ]]; then
    if [[ -f "$hook" ]] && grep -qF "$marker" "$hook"; then
        rm -f "$hook"
        echo "removed $hook"
    else
        echo "no pre-push hook from scripts/install-hooks.sh at $hook"
    fi
    exit 0
fi

if [[ -e "$hook" && $mode != force ]] && ! grep -qF "$marker" "$hook"; then
    echo "install-hooks.sh: $hook already exists; rerun with --force to replace it" >&2
    exit 1
fi

mkdir -p "$hooks_dir"
cat > "$hook" <<EOF
#!/usr/bin/env bash
$marker
# Runs the quick local checks before every push (skip with --no-verify).
set -euo pipefail
top="\$(git rev-parse --show-toplevel)"
exec "\$top/scripts/check.sh" --quick < /dev/null
EOF
chmod +x "$hook"
echo "installed $hook"
