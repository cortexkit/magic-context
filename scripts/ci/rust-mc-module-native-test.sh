#!/usr/bin/env bash
set -euo pipefail
expected=${1:?expected a native Rust host tuple}
case "$expected" in
    x86_64-*) expected_arch=X64 ;;
    aarch64-*) expected_arch=ARM64 ;;
    *) echo "Unsupported native Rust host $expected" >&2; exit 1 ;;
esac
actual=$(rustc --print host-tuple)
if [[ "$RUNNER_ARCH" != "$expected_arch" || "$actual" != "$expected" ]]; then
    echo "Expected native $expected_arch with Rust host $expected; got $RUNNER_ARCH with $actual" >&2
    exit 1
fi
bash scripts/ck-mc-build.sh test
