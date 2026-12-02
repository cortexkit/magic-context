#!/usr/bin/env bash
set -euo pipefail

mode=${1:?expected default or live feature set}
lane=${2:?expected non-lib, scenarios or cargo-lib lane}
logs=target/windows-rust-logs
case "$lane" in
    non-lib|scenarios) ;;
    cargo-lib) logs+=/cargo-lib ;;
    *) printf 'Expected non-lib, scenarios or cargo-lib lane, got %s.\n' "$lane" >&2; exit 2 ;;
esac
source "$(dirname -- "${BASH_SOURCE[0]}")/rust-windows-record.sh"
windows_features "$mode"

test_module_binary() {
    local label=$1 limit=$2
    shift 2
    record "module-$mode-test-$label" bounded "$limit" cargo test --locked -p mc-module \
        "${features[@]}" "$@" --no-fail-fast -- --nocapture
}

test_cargo_dependent_lib() {
    source scripts/ci/rust-windows-lib-common.sh
    local names test_name label output index=0
    names=$(windows_lib_inventory --cargo-tests) || return
    while IFS= read -r test_name; do
        index=$((index + 1))
        label=cargo-test-$index
        record "$label" bounded 14m cargo test --locked -p mc-module --lib \
            "${features[@]}" -- --exact "$test_name"
        output=$logs/$label.log
        if [[ $(grep -Ec '^running [0-9]+ tests?[[:space:]]*$' "$output") != 1 ||
              $(grep -Ec '^running 1 test[[:space:]]*$' "$output") != 1 ||
              $(tr -d '\r' < "$output" | grep -Fxc "test $test_name ... ok") != 1 ]]; then
            cat "$output"
            printf 'Expected exactly one successful execution of %s.\n' "$test_name" >&2
            status=1
        else
            printf 'Ran exactly one Cargo-dependent library test: %s\n' "$test_name"
        fi
    done <<< "$names"
}

record toolchain toolchain
if (( status != 0 )); then exit "$status"; fi
if [[ $mode == default && $lane == non-lib ]]; then
    record fixture-eol bounded 2m git ls-files --eol -- \
        crates/mc-module/testdata/mc-app-read-samples-v5/SHA256SUMS \
        crates/mc-module/testdata/role-lease-v1.5/ \
        crates/mc-module/assets/catalog_tools_only.txt
fi

start_windows_home "$MC_WINDOWS_TARGET"
if [[ $lane == cargo-lib ]]; then
    test_cargo_dependent_lib
    finish_windows_home "$status"
fi
if [[ $lane == scenarios ]]; then
    record "module-$mode-test-compile" bounded 20m cargo test --locked -p mc-module \
        "${features[@]}" --no-run --test scenarios
    # The 40-round head-session scenario alone took 335s on x64.
    test_module_binary integration-scenarios 10m --test scenarios
    finish_windows_home "$status"
fi

record "module-$mode-build" bounded 18m cargo build --locked -p mc-module "${features[@]}" --lib --bins --examples
integration_targets=() integration_args=()
for test_file in crates/mc-module/tests/*.rs; do
    test_name=${test_file##*/}
    test_name=${test_name%.rs}
    if [[ $test_name == scenarios ]]; then continue; fi
    integration_targets+=("$test_name")
    integration_args+=(--test "$test_name")
done
# Limit this compile to the binary and integration targets. The separate
# Cargo-dependent library step links libtest only for its exact filters.
record "module-$mode-test-compile" bounded 20m cargo test --locked -p mc-module \
    "${features[@]}" --no-run --bin ck-mc "${integration_args[@]}"

# Keep collecting each executable's result if an earlier test times out.
test_module_binary bin 3m --bin ck-mc
for test_name in "${integration_targets[@]}"; do
    test_module_binary "integration-$test_name" 5m --test "$test_name"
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
