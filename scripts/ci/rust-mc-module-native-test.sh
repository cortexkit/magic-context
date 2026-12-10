#!/usr/bin/env bash
set -euo pipefail
expected=${1:?expected a native Rust host tuple}
actual=$(rustc --print host-tuple)
if [[ "$RUNNER_ARCH" != ARM64 || "$actual" != "$expected" ]]; then
    echo "Expected native ARM64 with Rust host $expected; got $RUNNER_ARCH with $actual" >&2
    exit 1
fi
bash scripts/ck-mc-build.sh test
