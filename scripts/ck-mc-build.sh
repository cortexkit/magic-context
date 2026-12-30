#!/usr/bin/env bash
# Build a ck-mc for release or local placement, or exercise the same features in tests.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

features=agent-data,managed-settings,memory-replica
args=(--locked -p mc-module --features "$features")
MC_BUILD_SHA=$(git rev-parse --verify HEAD)
export MC_BUILD_SHA

# Panic messages carry source paths. Replace the build machine's folders in
# them, so that no user name or private folder ships in the program.
# CARGO_ENCODED_RUSTFLAGS separates flags with \x1f, so a folder may have a
# space in its name; it also replaces RUSTFLAGS, which is taken over first.
folders=()
flags=()
windows=''
remap() { # <folder> <name in the program>
    local folder resolved
    # On a fresh computer, Cargo's home appears only with the first download.
    mkdir -p "$1"
    # A folder behind a symbolic link can show up under both names.
    resolved=$(cd "$1" && pwd -P)
    folder=$(cd "$1" && pwd)
    hide "$resolved" "$2"
    if [[ "$folder" != "$resolved" ]]; then hide "$folder" "$2"; fi
}
hide() { # <absolute folder> <name in the program>
    local folder=$1
    if [[ -n "$windows" ]]; then folder=$(cygpath -w "$folder"); fi
    folders+=("$folder")
    flags+=("--remap-path-prefix=$folder=$2")
}
hide_build_folders() { # <rust target>
    local flag
    case "$1" in *-windows-msvc) windows=1 ;; esac
    for flag in ${RUSTFLAGS:-}; do flags+=("$flag"); done
    remap "${RUSTUP_HOME:-$HOME/.rustup}" /rustup
    remap "${CARGO_HOME:-$HOME/.cargo}" /cargo
    remap . /magic-context
    # rustc uses the last matching prefix, and the output folder is usually
    # inside the checkout.
    remap "${CARGO_TARGET_DIR:-target}" /target
    if [[ -n "$windows" ]]; then hide_from_c "$1"; fi
    local IFS=$'\x1f'
    export CARGO_ENCODED_RUSTFLAGS="${flags[*]}"
}
# aws-lc-sys renames its own C source paths everywhere except on Windows. The
# crate passes Windows's short paths (C:\Users\RUNNER~1) to the compiler, and
# files that those include appear under their long path, so both forms of
# Cargo's home must go. x64 uses
# Microsoft's compiler, where -d1trimfile cuts a prefix off; Arm64 uses
# clang-cl, which knows Clang's option.
hide_from_c() { # <rust target>
    local long short
    long=$(cygpath -w "${CARGO_HOME:-$HOME/.cargo}")
    short=$(cygpath -d "${CARGO_HOME:-$HOME/.cargo}")
    folders+=("$short")
    if [[ "$long" == *' '* ]]; then
        echo "ck-mc-build: Cargo's home folder must not have a space in its name" >&2
        exit 1
    fi
    if [[ "$1" == aarch64-* ]]; then
        AWS_LC_SYS_CFLAGS="-clang:-fmacro-prefix-map=${long//\\//}=/cargo -clang:-fmacro-prefix-map=${short//\\//}=/cargo"
    else
        AWS_LC_SYS_CFLAGS="-d1trimfile:$long -d1trimfile:$short"
    fi
    # Git Bash would otherwise rewrite the paths in the values.
    export AWS_LC_SYS_CFLAGS MSYS2_ENV_CONV_EXCL='AWS_LC_SYS_CFLAGS;CARGO_ENCODED_RUSTFLAGS'
}
# The program may name none of them, with either kind of slash.
check_build_folders() { # <program>
    local folder form
    for folder in "${folders[@]}"; do
        for form in "$folder" "${folder//\\//}"; do
            if LC_ALL=C grep -aqF -- "$form" "$1"; then
                echo "ck-mc-build: $1 still names the build folder $form" >&2
                exit 1
            fi
        done
    done
}
output=${CARGO_TARGET_DIR:-target}

case "$#:${1:-build}" in
    1:test)
        # Building everything at once compiles the crate and its tests side by
        # side, which takes more memory than a hosted 16 GB machine has. So build
        # the tests of the library alone first.
        test_args=("${args[@]}" -p mc-base -p mc-db -p mc-ports -p mc-search -p mc-share -p mc-view -p mc-summary -p mc-dreamer --profile ci-test)
        cargo test "${test_args[@]}" --lib --no-run
        cargo test "${test_args[@]}" --no-fail-fast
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
                hide_build_folders "$host"
                cargo build "${args[@]}" --release --bin ck-mc --target "$host"
                check_build_folders "$output/$host/release/ck-mc.exe"
                ;;
            *)
                hide_build_folders "$host"
                cargo build "${args[@]}" --release --bin ck-mc
                check_build_folders "$output/release/ck-mc"
                ;;
        esac
        ;;
    2:build)
        case "$(uname -s):$2:$(rustc --print host-tuple)" in
            Linux:x86_64-unknown-linux-gnu:x86_64-unknown-linux-gnu|Linux:aarch64-unknown-linux-gnu:aarch64-unknown-linux-gnu)
                hide_build_folders "$2"
                cargo zigbuild "${args[@]}" --release --bin ck-mc --target "$2.2.28"
                ;;
            Darwin:x86_64-apple-darwin:aarch64-apple-darwin)
                export CARGO_PROFILE_RELEASE_STRIP=debuginfo
                hide_build_folders "$2"
                cargo build "${args[@]}" --release --bin ck-mc --target "$2"
                ;;
            *) echo "ck-mc-build: $2 must be a native Linux target or an Intel macOS target on Apple silicon" >&2; exit 1 ;;
        esac
        check_build_folders "$output/$2/release/ck-mc"
        ;;
    *) echo "usage: $0 [build [linux-rust-target|x86_64-apple-darwin] | test]" >&2; exit 2 ;;
esac
