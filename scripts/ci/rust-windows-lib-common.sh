#!/usr/bin/env bash
# Shared by the Windows archive producer and the jobs that use the archive.
archive=ci-windows-rust-lib
nextest=$archive/cargo-nextest.exe
python=python3
if [[ ${RUNNER_OS:-} == Windows ]]; then python=python; fi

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

verify_windows_lib_archive() {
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
    # rustup run only uses installed toolchains, unlike the rustc proxy.
    local version
    if ! version=$(bounded 2m rustup run "${RUSTUP_TOOLCHAIN:?missing native toolchain name}" rustc -vV); then
        printf 'Required toolchain %s is absent or unusable on the runner; no download attempted.\n' "$RUSTUP_TOOLCHAIN" >&2
        return 1
    fi
    printf '%s\n' "$version"
    printf '%s\n' "$version" | diff -u "$archive/rustc.txt" - || return
    chmod +x -- "$nextest"
}
