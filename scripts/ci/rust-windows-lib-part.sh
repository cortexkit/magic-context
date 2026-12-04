#!/usr/bin/env bash
set -euo pipefail

logs=target/windows-rust-logs
started=$SECONDS
mkdir -p "$logs"
# Keep the timer outside the test shell so it includes home cleanup even
# when the test shell exits early. The test shell still stops on errors.
set +e
(
    set -e
    source scripts/ci/rust-windows-record.sh
    source scripts/ci/rust-windows-lib-common.sh
    mode=${1:?expected default or live feature set}
    part=${2:?missing library part index}
    parts=${MC_WINDOWS_LIB_PARTS:?missing library part count}
    bounded_minutes=$("$python" -c 'import json, os, sys; print(json.loads(os.environ["MC_WINDOWS_LIB_STEP_CAPS"])[int(sys.argv[1])] - 1)' "$part")
    workspace=$(windows_lib_path)

    windows_lib_remove_compilers
    exclude_cargo=$(windows_lib_inventory --without-cargo-tests)
    record verify-archive verify_windows_lib_archive
    if (( status != 0 )); then cat "$logs/verify-archive.log"; exit "$status"; fi
    if [[ ! -s $archive/lib-$part-names.txt || ! -s $archive/cargo-ignored.txt ]]; then
        printf 'artifact not downloaded: missing libtest inventory for part %s.\n' "$part" >&2
        exit 1
    fi
    start_windows_home
    extract_to=$(windows_lib_extract_path)

    # This archive-only job can give Nextest the disposable home once instead of
    # wrapping each test. The archive discovery checks the package directory, and
    # the same workspace remap gives the test that directory when it runs.
    # Verbose mode logs each START as well as completions so the log identifies
    # in-flight tests even if the outer deadline interrupts the entire part.
    # Leave time for the bounded command to report its timeout before Actions
    # stops the measurement step.
    record lib-run with_windows_test_home bounded "${bounded_minutes}m" "$nextest" nextest run --archive-file "$archive/archive.tar.zst" \
        --workspace-remap "$workspace" --extract-to "$extract_to" \
        --profile ci-windows --no-fail-fast --verbose --color never --show-progress none \
        -E "$exclude_cargo" --partition "hash:$part/$parts"
    finish_windows_home "$status"
)
part_status=$?
set -e
printf '%s\n' "$((SECONDS - started))" > "$logs/lib-step-seconds.txt"
exit "$part_status"
