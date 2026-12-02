#!/usr/bin/env bash
set -euo pipefail

part=${1:?missing library part index}
logs=target/windows-rust-logs
source scripts/ci/rust-windows-lib-common.sh
[[ -f $logs/lib-run.log ]] || exit 1
junit=$logs/junit.xml
source_junit=target/nextest/ci-windows/junit.xml
if [[ -f $source_junit ]]; then
    cp "$source_junit" "$junit"
fi
"$python" scripts/ci/rust-windows-lib-measure.py "$logs" "$junit" "$archive/lib-$part-names.txt"
if [[ ! -f $junit ]]; then
    printf 'No JUnit produced; the in-flight and completed tests above are from the live log.\n' >&2
    exit 1
fi
"$python" scripts/check-nextest-inventory.py --junit "$archive" "lib-$part" "$junit"
