#!/usr/bin/env bash
# Build a ck-mc for release or local placement, or exercise the same features in tests.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

features=agent-data,managed-settings,memory-replica
args=(--locked -p mc-module --features "$features")
MC_BUILD_SHA=$(git rev-parse --verify HEAD)
export MC_BUILD_SHA

case "$#:${1:-build}" in
    1:test)
        cargo test "${args[@]}" --profile ci-test --no-fail-fast
        ;;
    0:build|1:build)
        if [[ $(uname -s) == Darwin ]]; then
            export CARGO_PROFILE_RELEASE_STRIP=debuginfo
        fi
        host=$(rustc --print host-tuple | tr -d '\r')
        case "$host" in
            x86_64-pc-windows-msvc|aarch64-pc-windows-msvc)
                # Target the executable explicitly: host-side proc macros must
                # still load in rustc, which uses the dynamic runtime.
                export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-feature=+crt-static"
                cargo build "${args[@]}" --release --bin ck-mc --target "$host"
                ;;
            *) cargo build "${args[@]}" --release --bin ck-mc ;;
        esac
        ;;
    2:build)
        case "$(uname -s):$2:$(rustc --print host-tuple)" in
            Linux:x86_64-unknown-linux-gnu:x86_64-unknown-linux-gnu|Linux:aarch64-unknown-linux-gnu:aarch64-unknown-linux-gnu) ;;
            *) echo "ck-mc-build: Linux release target $2 must match the native Rust host" >&2; exit 1 ;;
        esac
        cargo zigbuild "${args[@]}" --release --bin ck-mc --target "$2.2.28"
        ;;
    *) echo "usage: $0 [build [linux-rust-target] | test]" >&2; exit 2 ;;
esac
