#!/usr/bin/env bash
set -euo pipefail

part=${1:?missing library part index}
logs=target/windows-rust-logs
source scripts/ci/rust-windows-lib-common.sh

check_results() (
    set -e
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
)

# GitHub's job API can lag after the runner finishes. Publish the runner's
# test and inventory outcomes even if the tests were skipped or the check fails.
check_status=0
export MC_WINDOWS_LIB_CHECK=skipped
case ${MC_WINDOWS_LIB_OUTCOME:-} in
    success|failure|cancelled)
        set +e
        check_results
        check_status=$?
        set -e
        MC_WINDOWS_LIB_CHECK=failure
        if (( check_status == 0 )); then MC_WINDOWS_LIB_CHECK=success; fi
        ;;
esac
"$python" scripts/ci/rust-windows-lib-outcome.py "$MC_WINDOWS_LIB_MODE" "$part"
exit "$check_status"
