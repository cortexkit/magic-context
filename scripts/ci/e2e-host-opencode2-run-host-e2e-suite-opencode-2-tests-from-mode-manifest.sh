#!/usr/bin/env bash
# Shared by GitHub Actions and scripts/gate.sh; workflow orchestration stays in YAML.
set -euo pipefail
finished=0
cd packages/e2e-tests
set -o pipefail
shard="${1:?missing workflow argument}/3"
files=$(bun scripts/select-host-shard.ts opencode2 "$shard" | tr '\n' ' ')
if [ -z "${files// /}" ]; then echo 'mode manifest selected no files'; exit 1; fi
echo "Running OpenCode 2 host tests from mode manifest: $files"
known=$(bun scripts/select-host-shard.ts opencode2 "$shard" --known-failures "${MC_E2E_OPENCODE2_VERSION:?missing host version}")
if [[ "$known" == '[]' ]]; then
    # shellcheck disable=SC2086 # The repository-controlled file list must expand into Bun arguments.
    exec bun test --timeout 600000 $files
fi

# Never skip known failures. Compare the exact cases Bun reports, including
# unexpected passes and missing results, before deciding the CI exit status.
scratch=$(mktemp -d)
trap 'status=$?
if [ "$status" -eq 0 ] && [ "${finished:-0}" != 1 ]; then
    printf "%s\n" "$0: exited before successful completion" >&2
    status=1
fi
rm -rf "$scratch" || { cleanup_status=$?; [ "$status" -ne 0 ] || status=$cleanup_status; }
exit "$status"' EXIT
printf '%s\n' "$known" > "$scratch/known.json"
status=0
# shellcheck disable=SC2086 # The repository-controlled file list must expand into Bun arguments.
bun test --timeout 600000 --reporter=junit --reporter-outfile="$scratch/results.xml" $files || status=$?
verdict=0
python3 ../../scripts/ci/adjudicate-oc2-junit.py "$scratch/known.json" "$scratch/results.xml" "$status" || verdict=$?
finished=1
exit "$verdict"
