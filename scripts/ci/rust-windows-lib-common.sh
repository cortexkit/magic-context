#!/usr/bin/env bash
# Shared by the Windows archive producer and the jobs that use the archive.
archive=ci-windows-rust-lib
nextest=$archive/cargo-nextest.exe
python=python3
if [[ ${RUNNER_OS:-} == Windows ]]; then python=python; fi

windows_lib_inventory() {
    "$python" scripts/ci/rust-windows-lib-inventory.py "$@" | tr -d '\r'
}

windows_lib_path() {
    local checkout workspace
    checkout=$(cygpath -am "${GITHUB_WORKSPACE:?missing checkout path}") || return
    workspace=$(cygpath -am "$PWD") || return
    if [[ $workspace != "$checkout" ]]; then
        printf 'Run from the checkout root %s, not %s.\n' "$checkout" "$workspace" >&2
        return 1
    fi
    printf '%s\n' "$workspace"
}

windows_lib_identity() {
    printf '%s\n' "${GITHUB_SHA:?missing checkout commit}" "$MC_WINDOWS_TARGET" "$mode" "$workspace"
}

windows_lib_extract_path() {
    # Nextest canonicalizes --extract-to before unpacking. Fresh consumers
    # have no build to create that directory or give it a native path.
    local destination=target/windows-rust-extracted
    mkdir -p -- "$destination" || return
    cygpath -am "$destination"
}

windows_lib_remove_compilers() {
    local directory tool
    local -a entries kept=()
    # Git Bash represents PATH as a colon-separated list of Unix-style paths.
    IFS=: read -r -a entries <<< "$PATH"
    for directory in "${entries[@]}"; do
        if [[ -z $directory ]]; then continue; fi
        for tool in "$directory"/{cargo,rustc,rustup}{,.exe,.cmd,.bat}; do
            if [[ -f $tool ]]; then continue 2; fi
        done
        kept+=("$directory")
    done
    PATH=$(IFS=:; printf '%s' "${kept[*]}")
    export PATH
    unset CARGO RUSTC RUSTUP_TOOLCHAIN
    for tool in cargo rustc rustup; do
        if command -v "$tool" >/dev/null; then
            printf 'Unexpected compiler tool on the archived-test PATH: %s\n' "$tool" >&2
            return 1
        fi
    done
}

verify_windows_lib_archive() {
    local native producer_rustc
    case ${RUNNER_ARCH:-} in
        X64) native=x86_64-pc-windows-msvc ;;
        ARM64) native=aarch64-pc-windows-msvc ;;
        *) printf 'Unsupported Windows runner architecture: %s\n' "${RUNNER_ARCH:-missing}" >&2; return 1 ;;
    esac
    if [[ $MC_WINDOWS_TARGET != "$native" ]]; then
        printf 'Windows library archive target %s is not the native runner target %s.\n' "$MC_WINDOWS_TARGET" "$native" >&2
        return 1
    fi
    if [[ ! -s $archive/archive.tar.zst || ! -s $archive/archive.sha256 ||
          ! -s $nextest || ! -s $archive/cargo-nextest.sha256 ||
          ! -s $archive/identity.txt || ! -s $archive/rustc.txt ]]; then
        printf 'artifact not downloaded: missing Windows library archive or Nextest files.\n' >&2
        return 1
    fi
    # Nextest can remap the runtime cwd, but not a path compiled into a test
    # with env!("CARGO_MANIFEST_DIR"). Do not run even one test at a new path.
    if ! windows_lib_identity | diff -u "$archive/identity.txt" -; then
        printf 'Windows library archive commit, target, features, or checkout path do not match.\n' >&2
        return 1
    fi
    (cd "$archive" && sha256sum --check archive.sha256 cargo-nextest.sha256) || return
    # Prebuilt tests need the producer's target, not its compiler on the runner.
    producer_rustc=$(< "$archive/rustc.txt")
    printf 'Producer rustc -vV:\n%s\n' "$producer_rustc"
    if ! grep -Fxq "host: $native" <<< "${producer_rustc//$'\r'/}"; then
        printf 'Windows library archive was not built by a native %s compiler.\n' "$native" >&2
        return 1
    fi
    chmod +x -- "$nextest" || return
    bounded 30s "$nextest" nextest --version
}
