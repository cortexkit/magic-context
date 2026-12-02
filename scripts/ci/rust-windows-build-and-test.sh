#!/usr/bin/env bash
set -euo pipefail

logs=target/windows-rust-logs
source "$(dirname -- "${BASH_SOURCE[0]}")/rust-windows-record.sh"
mode=${1:?expected default or live feature set}
windows_features "$mode"

test_module_binary() {
    local label=$1 limit=$2
    shift 2
    record "module-$mode-test-$label" bounded "$limit" cargo test --locked -p mc-module \
        "${features[@]}" "$@" --no-fail-fast -- --nocapture
}

record toolchain toolchain
if (( status != 0 )); then exit "$status"; fi
if [[ $mode == default ]]; then
    record fixture-eol bounded 2m git ls-files --eol -- \
        crates/mc-module/testdata/mc-app-read-samples-v5/SHA256SUMS \
        crates/mc-module/testdata/role-lease-v1.5/ \
        crates/mc-module/assets/catalog_tools_only.txt
fi

start_windows_home "$MC_WINDOWS_TARGET"
record "module-$mode-build" bounded 18m cargo build --locked -p mc-module "${features[@]}" --lib --bins --examples
# Cargo's unqualified --no-run would also link the libtest executable. The
# archive jobs are the only jobs that build it.
record "module-$mode-test-compile" bounded 20m cargo test --locked -p mc-module \
    "${features[@]}" --no-run --bin ck-mc --test '*'

# Keep collecting each executable's result if an earlier test times out.
test_module_binary bin 3m --bin ck-mc
for test_file in crates/mc-module/tests/*.rs; do
    test_name=${test_file##*/}
    test_name=${test_name%.rs}
    limit=5m
    if [[ $test_name == scenarios ]]; then
        # The long-head test alone took 335s on Windows x64. Allow for the
        # other scenarios running alongside it and for slower ARM64 runners.
        limit=10m
    fi
    test_module_binary "integration-$test_name" "$limit" --test "$test_name"
done
test_module_binary doc 5m --doc

if [[ $mode == default ]]; then
    for package in mc-mock-runner mc-tokenizer; do
        record "$package-build" bounded 8m cargo build --locked -p "$package"
        record "$package-test-compile" bounded 4m cargo test --locked -p "$package" --no-run
        record "$package-test" bounded 5m cargo test --locked -p "$package" --no-fail-fast
    done
fi

finish_windows_home "$status"
