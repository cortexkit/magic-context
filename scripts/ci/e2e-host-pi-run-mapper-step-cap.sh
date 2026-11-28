#!/usr/bin/env bash
set -euo pipefail
finished=0

mkdir -p "${TMPDIR:-/tmp}/magic-context/mapper-step-cap"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/magic-context/mapper-step-cap/pi-XXXXXXXX")
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf -- "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT
export TMPDIR="$scratch" HOME="$scratch/home"
export XDG_DATA_HOME="$scratch/data" XDG_CONFIG_HOME="$scratch/config"
export XDG_STATE_HOME="$scratch/state" XDG_RUNTIME_DIR="$scratch/runtime" XDG_CACHE_HOME="$scratch/cache"
export OPENCODE_DB="$XDG_DATA_HOME/opencode/opencode.db" MAGIC_CONTEXT_STORAGE_DIR="$scratch/context"
export PI_CODING_AGENT_DIR="$scratch/pi" MC_E2E_MAPPER_STEP_PROBE=1
mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR" "$XDG_CACHE_HOME" "$MAGIC_CONTEXT_STORAGE_DIR" "$PI_CODING_AGENT_DIR"
cd packages/e2e-tests
status=0
bun test --timeout 600000 tests/dreamer-mapper-step-cap-pi.test.ts || status=$?
finished=1
exit "$status"
