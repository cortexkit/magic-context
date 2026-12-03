#!/usr/bin/env bash
set -euo pipefail

version="${1:?missing OpenCode version}"
# The upstream installer extracts into TMPDIR and then moves the binary into
# the home. Keep both on the same filesystem so that move is atomic.
mkdir -p "$HOME/.opencode"
scratch="$(mktemp -d "$HOME/.opencode/ci-install.XXXXXXXX")"
finished=0
# Remove the scratch folder on every exit, and never let an early exit that
# skipped the install read as success.
cleanup() {
    local status=$?
    trap - EXIT
    if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
        printf "%s\n" "$0: exited before successful completion" >&2
        status=1
    fi
    rm -rf -- "$scratch" || { if (( status == 0 )); then status=1; fi; }
    exit "$status"
}
trap cleanup EXIT
OPENCODE_VERSION="$version" TMPDIR="$scratch/attempt" GITHUB_ACTIONS=false \
  python3 scripts/ci/retry-install.py --label "OpenCode 1 ($version)" --timeout 120 \
    --no-retry-exit 64 \
    --reset "$scratch/attempt" -- bash -e -c 'mkdir -p "$TMPDIR"; exec bash tests/docker/install-opencode.sh'
finished=1
