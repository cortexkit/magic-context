#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
bun packages/e2e-tests/scripts/select-unit-shard.ts pi-plugin "$UNIT_MODE" "${1:?missing workflow argument}/4" > "$RUNNER_TEMP/unit-files.txt"
mapfile -t files < "$RUNNER_TEMP/unit-files.txt"
test "${#files[@]}" -gt 0
printf '%s\n' "${files[@]}"
watchdog=(python3 scripts/ci/run-unit-shard.py --files "$RUNNER_TEMP/unit-files.txt" --)
junit=(--reporter=junit --reporter-outfile "${UNIT_JUNIT_FILE:-$GITHUB_WORKSPACE/unit-junit.xml}")
if [[ "$UNIT_MODE" == assertions ]]; then
  exec "${watchdog[@]}" env MAGIC_CONTEXT_DEBUG_ASSERTIONS=1 bun run --cwd packages/pi-plugin test --parallel=1 --timeout=60000 "${junit[@]}" "${files[@]}"
fi
exec "${watchdog[@]}" bun run --cwd packages/pi-plugin test "${junit[@]}" "${files[@]}"
