#!/usr/bin/env bash
set -euo pipefail

version="${1:?missing OpenCode version}"
# The upstream installer extracts into TMPDIR and then moves the binary into
# the home. Keep both on the same filesystem so that move is atomic.
mkdir -p "$HOME/.opencode"
scratch="$(mktemp -d "$HOME/.opencode/ci-install.XXXXXXXX")"
trap 'rm -rf -- "$scratch"' EXIT
OPENCODE_VERSION="$version" TMPDIR="$scratch/attempt" GITHUB_ACTIONS=false \
  python3 scripts/ci/retry-install.py --label "OpenCode 1 ($version)" --timeout 120 \
    --no-retry-exit 64 \
    --reset "$scratch/attempt" -- bash -e -c 'mkdir -p "$TMPDIR"; exec bash tests/docker/install-opencode.sh'
